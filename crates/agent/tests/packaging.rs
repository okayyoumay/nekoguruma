//! The shipped packaging files (`packaging/`) agree with each other, with the agent's built-in
//! device state root (design 6.2, ADR-460) and with the command each mode runs (design 6.5): the
//! Linux units and sysusers file, and the Windows installer script (design 6.7, ADR-543,
//! ADR-544), whose worker layout agrees with the agent's lookup (design 7.3, ADR-552). Static: no systemd or service manager is needed, and the tests run on every
//! platform, except that a Windows build also runs the agent with the installer's command lines,
//! outside the service manager, to see that they parse.

use std::path::{Path, PathBuf};

fn packaging(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The `key=value` lines of the unit's `section`, in order (comments and blank lines dropped).
fn section(unit: &str, section: &str) -> Vec<(String, String)> {
    let mut current = String::new();
    let mut found = Vec::new();
    for line in unit.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = name.to_owned();
        } else if current == section
            && let Some((key, value)) = line.split_once('=')
        {
            found.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    found
}

/// The users the sysusers file creates (`u` lines, second field).
fn sysusers_users(conf: &str) -> Vec<String> {
    conf.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("u")).then(|| fields.next().unwrap_or_default().to_owned())
        })
        .collect()
}

#[test]
fn the_unit_and_the_sysusers_file_match_the_agents_device_root() {
    let unit = packaging("systemd/ngr-agent.service");
    let service = section(&unit, "Service");
    let values = |key: &str| -> Vec<&str> {
        service
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let single = |key: &str| -> Option<&str> {
        match values(key).as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    };
    let mut problems = Vec::new();

    let user = single("User");
    match user {
        None => problems.push("User= is not set exactly once".to_owned()),
        Some("root" | "0") => problems.push("User= is root".to_owned()),
        Some(_) => {}
    }
    if let Some(user) = user {
        let users = sysusers_users(&packaging("sysusers.d/ngr-agent.conf"));
        if users != [user] {
            problems.push(format!("sysusers creates {users:?}, but User= is {user:?}"));
        }
    }
    if !values("DynamicUser").is_empty() {
        problems.push("DynamicUser= is set; the account must be the static one".to_owned());
    }

    match single("StateDirectory") {
        None => problems.push("StateDirectory= is not set exactly once".to_owned()),
        Some(dir) => {
            let root = PathBuf::from("/var/lib").join(dir);
            if root != Path::new(agent::state::DEVICE_ROOT) {
                problems.push(format!(
                    "/var/lib/{dir} is not the agent's device root {}",
                    agent::state::DEVICE_ROOT
                ));
            }
        }
    }
    if single("StateDirectoryMode") != Some("0700") {
        problems.push(format!(
            "StateDirectoryMode= is {:?}, not 0700",
            values("StateDirectoryMode")
        ));
    }

    problems.extend(exec_start_problems(&service, "device"));

    // The agent key (ADR-498): one encrypted credential, named and placed as the agent's
    // constants say, and no other way to hand a credential to the unit.
    let expected = format!(
        "{}:{}",
        agent::identity::DEVICE_CREDENTIAL_NAME,
        agent::identity::DEVICE_CREDENTIAL_PATH
    );
    match values("LoadCredentialEncrypted").as_slice() {
        [one] if *one == expected => {}
        other => problems.push(format!(
            "LoadCredentialEncrypted= is {other:?}, not exactly [{expected:?}]"
        )),
    }
    for key in ["LoadCredential", "SetCredential", "SetCredentialEncrypted"] {
        if !values(key).is_empty() {
            problems.push(format!(
                "{key}= is set; only LoadCredentialEncrypted= may be"
            ));
        }
    }

    assert!(problems.is_empty(), "packaging mismatches: {problems:#?}");
}

#[test]
fn the_credential_path_is_the_store_directory_and_the_name() {
    assert_eq!(
        agent::identity::DEVICE_CREDENTIAL_PATH,
        format!(
            "{}/{}",
            agent::identity::DEVICE_CREDSTORE_DIR,
            agent::identity::DEVICE_CREDENTIAL_NAME
        )
    );
    assert_eq!(
        agent::identity::DEVICE_CREDENTIAL_NAME,
        agent::identity::store::SecretName::agent_key(worker_host::service::OperatingMode::Device)
            .as_str()
    );
}

/// The values of `key` in a parsed section.
fn values_of<'a>(section: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    section
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Problems with an `ExecStart=` that must run `ngr-agent connect --mode <mode>`.
fn exec_start_problems(service: &[(String, String)], mode: &str) -> Vec<String> {
    match values_of(service, "ExecStart").as_slice() {
        [command] => {
            let words: Vec<&str> = command.split_whitespace().collect();
            let program = words.first().copied().unwrap_or_default();
            let mut problems = Vec::new();
            if Path::new(program).file_name().and_then(|n| n.to_str()) != Some("ngr-agent") {
                problems.push(format!("ExecStart= runs {program:?}, not ngr-agent"));
            }
            if words.get(1..) != Some(&["connect", "--mode", mode][..]) {
                problems.push(format!(
                    "ExecStart= arguments are {:?}, not connect --mode {mode}",
                    words.get(1..).unwrap_or_default()
                ));
            }
            problems
        }
        other => vec![format!("ExecStart= is {other:?}, not set exactly once")],
    }
}

#[test]
fn the_user_unit_starts_the_user_mode_agent_at_login() {
    let unit = packaging("systemd/user/ngr-agent.service");
    let service = section(&unit, "Service");
    let mut problems = exec_start_problems(&service, "user");

    // A user unit runs as the user who logged in, and the agent makes its own user state root
    // and reads its key from that user's Secret Service: no account, state directory or
    // credential of the device unit belongs here.
    for key in [
        "User",
        "Group",
        "DynamicUser",
        "StateDirectory",
        "LoadCredential",
        "LoadCredentialEncrypted",
        "SetCredential",
        "SetCredentialEncrypted",
    ] {
        if !values_of(&service, key).is_empty() {
            problems.push(format!("{key}= is set in the user unit"));
        }
    }

    // Started with the user's service manager at login, which is what default.target is.
    if values_of(&section(&unit, "Install"), "WantedBy") != ["default.target"] {
        problems.push("WantedBy= is not exactly default.target".to_owned());
    }

    assert!(problems.is_empty(), "user unit mismatches: {problems:#?}");
}

#[test]
fn both_units_restart_on_the_same_exit_statuses() {
    // The exit statuses of `connect` do not depend on the mode, so neither does the policy built
    // on them (crates/agent/docs/ngr-agent.md).
    let device = section(&packaging("systemd/ngr-agent.service"), "Service");
    let user = section(&packaging("systemd/user/ngr-agent.service"), "Service");
    for key in [
        "Restart",
        "RestartSec",
        "RestartPreventExitStatus",
        "TimeoutStopSec",
    ] {
        let (d, u) = (values_of(&device, key), values_of(&user, key));
        assert!(
            d.len() == 1,
            "the device unit sets {key}= {} times",
            d.len()
        );
        assert_eq!(d, u, "{key}= differs between the device and the user unit");
    }
}

/// One element of a PowerShell array literal in the installer: a quoted word or a variable.
#[derive(Debug, PartialEq)]
enum Word {
    Text(String),
    Var(String),
}

/// The elements of the array literal that starts with `@('<first>'` in `script`, which may span
/// lines; `None` when there is none or more than one.
fn script_array(script: &str, first: &str) -> Option<Vec<Word>> {
    array_after(script, &format!("@('{first}'"), 2)
}

/// The elements of the array literal assigned by the script's `$<name> = @(...)`; `None` when
/// there is none or more than one.
fn script_variable_array(script: &str, name: &str) -> Option<Vec<Word>> {
    let start = format!("${name} = @(");
    array_after(script, &start, start.len())
}

/// The elements of the one array literal whose text starts with `start`, `skip` bytes after the
/// start of which its first element begins.
fn array_after(script: &str, start: &str, skip: usize) -> Option<Vec<Word>> {
    let mut found = script.match_indices(start);
    let (at, _) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let body = &script[at + skip..];
    let body = &body[..body.find(')')?];
    body.split(',')
        .map(str::trim)
        .map(|item| {
            if let Some(text) = item.strip_prefix('\'').and_then(|i| i.strip_suffix('\'')) {
                Some(Word::Text(text.to_owned()))
            } else {
                item.strip_prefix('$')
                    .map(|name| Word::Var(name.to_owned()))
            }
        })
        .collect()
}

/// The value of the script's `$<name> = <value>` line, without quotes.
fn script_value<'a>(script: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("${name} = ");
    let mut values = script
        .lines()
        .filter_map(|line| line.trim().strip_prefix(prefix.as_str()));
    let value = values.next()?;
    values.next().is_none().then(|| value.trim_matches('\''))
}

fn text(words: &[&str]) -> Vec<Word> {
    words.iter().map(|w| Word::Text((*w).to_owned())).collect()
}

const INSTALLER: &str = "windows/ngr-agent.ps1";

#[test]
fn the_windows_installer_runs_the_agents_service_command_lines() {
    let script = packaging(INSTALLER);
    // The service's name decides its virtual account and so the device key (ADR-507).
    assert_eq!(script_value(&script, "ServiceName"), Some("ngr-agent"));
    assert_eq!(
        script_value(&script, "Account"),
        Some("\"NT SERVICE\\$ServiceName\"")
    );
    // ADR-543: the device-mode service.
    assert_eq!(
        script_variable_array(&script, "ConnectArguments"),
        Some(text(&["connect", "--mode", "device", "--service"]))
    );
    // ADR-544: the one-shot runs, each with an absolute --output in the run directory.
    let mut identity = text(&["identity", "--mode", "device", "--service", "--output"]);
    identity.push(Word::Var("output".to_owned()));
    assert_eq!(script_array(&script, "identity"), Some(identity));
    let mut register = text(&["register", "--mode", "device", "--server-key"]);
    register.extend([
        Word::Var("ServerKey".to_owned()),
        Word::Text("--code-file".to_owned()),
        Word::Var("code".to_owned()),
        Word::Text("--service".to_owned()),
        Word::Text("--output".to_owned()),
        Word::Var("output".to_owned()),
    ]);
    assert_eq!(script_array(&script, "register"), Some(register));
    assert!(
        script.contains("if ($Replace) { $arguments += '--replace' }"),
        "-Replace does not add --replace to the register run"
    );
}

/// The user-mode login entry on Windows (design 6.5, ADR-549) runs the command the Linux user unit
/// runs at login, from a `Run` value under HKLM, so it starts in every user's session.
#[test]
fn the_windows_login_entry_starts_the_user_mode_agent_as_the_linux_user_unit_does() {
    let script = packaging(INSTALLER);
    let words =
        script_variable_array(&script, "UserConnectArguments").expect("the user-mode command line");
    let arguments: Vec<String> = words
        .iter()
        .map(|word| match word {
            Word::Text(text) => text.clone(),
            Word::Var(name) => panic!("the user-mode command line names ${name}"),
        })
        .collect();
    let unit = section(&packaging("systemd/user/ngr-agent.service"), "Service");
    let exec_start = values_of(&unit, "ExecStart");
    let unit_arguments: Vec<&str> = exec_start
        .first()
        .expect("the user unit's ExecStart=")
        .split_whitespace()
        .skip(1)
        .collect();
    assert_eq!(arguments, unit_arguments);
    assert_eq!(
        script_value(&script, "RunKey"),
        Some(r"HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run")
    );
    assert_eq!(script_value(&script, "RunValueName"), Some("ngr-agent"));
    assert!(
        script.contains("-Value (Get-CommandLine $UserConnectArguments)"),
        "the Run value is not the installed binary with the user-mode command line"
    );
}

#[test]
fn the_windows_service_stops_and_restarts_as_the_linux_unit_does() {
    let script = packaging(INSTALLER);
    let number = |name: &str| -> u64 {
        script_value(&script, name)
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("${name} is not set once to a number"))
    };
    // The manager waits this long at shutdown; the agent asks for its stop-pending hint.
    let hint = u64::try_from(agent::service::STOP_WAIT_HINT.as_millis()).unwrap();
    assert!(
        number("PreshutdownTimeoutMs") > hint,
        "the pre-shutdown timeout is not above the agent's stop-pending hint of {hint} ms"
    );
    // The delay before a restart is the Linux unit's RestartSec=.
    let unit = section(&packaging("systemd/ngr-agent.service"), "Service");
    let restart_sec: u64 = values_of(&unit, "RestartSec")
        .first()
        .and_then(|value| value.parse().ok())
        .expect("the unit's RestartSec=");
    assert_eq!(number("RestartDelayMs"), restart_sec * 1000);
}

/// The installer's command lines, with the values a run fills in, parse: outside the service
/// manager the agent then exits 1 (not started by the manager), where a usage error is exit 2.
#[cfg(windows)]
#[test]
fn the_windows_installers_command_lines_parse() {
    let script = packaging(INSTALLER);
    let dir = tempfile::tempdir().unwrap();
    let value = |name: &str| -> String {
        match name {
            "output" => dir.path().join("result.json").display().to_string(),
            "code" => dir.path().join("code.txt").display().to_string(),
            "ServerKey" => "0".repeat(64),
            other => panic!("no test value for ${other}"),
        }
    };
    for first in ["connect", "identity", "register"] {
        let words = if first == "connect" {
            script_variable_array(&script, "ConnectArguments")
        } else {
            script_array(&script, first)
        }
        .expect("the command's array");
        let arguments: Vec<String> = words
            .iter()
            .map(|word| match word {
                Word::Text(text) => text.clone(),
                Word::Var(name) => value(name),
            })
            .collect();
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_ngr-agent"))
            .args(&arguments)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            status.status.code(),
            Some(1),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }
}

/// The installer's reader of the installation file (`Get-Installation`, `Get-LockDir` and
/// `Get-LockOwners` with the readers they use, ADR-547, ADR-549, ADR-550), run in Windows
/// PowerShell on files the agent reads the same way: the functions are loaded from the script's
/// syntax tree, so nothing else of the script runs. Each case gives the mode, the startup, the
/// lock directory and the lock owners, or the refusal.
#[cfg(windows)]
#[test]
fn the_windows_installer_reads_mode_startup_lock_dir_and_lock_owners_as_the_agent_does() {
    let dir = tempfile::tempdir().unwrap();
    let pem = "distribution_root_pem = \"\"\"\n-----BEGIN PUBLIC KEY-----\nmode = \"user\"\n[x]\n\"\"\"\n";
    let cases: &[(&str, String, &str)] = &[
        (
            "device",
            format!("mode = \"device\"\n{pem}"),
            "device auto - -",
        ),
        ("user", format!("mode = 'user'\n{pem}"), "user explicit - -"),
        (
            "user-auto",
            format!("{pem}mode = \"user\"\nstartup = \"auto\"\n"),
            "user auto - -",
        ),
        (
            "literal-block",
            "mode = \"device\"\nnote = '''\nmode = \"user\"\n[y]\n'''\nstartup = 'auto'\n"
                .to_owned(),
            "device auto - -",
        ),
        (
            "lock-literal",
            "mode = \"device\"\nlock_dir = 'C:\\locks\\vci'\n".to_owned(),
            r"device auto C:\locks\vci -",
        ),
        (
            "lock-basic",
            "mode = \"device\"\nlock_dir = \"C:\\\\locks\"\n".to_owned(),
            r"device auto C:\locks -",
        ),
        (
            "lock-dotdot",
            "mode = \"device\"\nlock_dir = 'C:/a\\..\\b'\n".to_owned(),
            "refused",
        ),
        (
            "lock-unc",
            "mode = \"device\"\nlock_dir = '\\\\server\\share'\n".to_owned(),
            "refused",
        ),
        (
            "device-explicit",
            "mode = \"device\"\nstartup = \"explicit\"\n".to_owned(),
            "refused",
        ),
        (
            "mode-twice",
            "mode = \"device\"\nmode = \"user\"\n".to_owned(),
            "refused",
        ),
        ("no-mode", pem.to_owned(), "refused"),
        (
            "startup-other",
            "mode = \"user\"\nstartup = \"login\"\n".to_owned(),
            "refused",
        ),
        (
            "owners-two",
            "mode = 'user'\nlock_owners = ['S-1-5-21-1-1001', \"s-1-5-21-1-1002\",] # two\n"
                .to_owned(),
            "user explicit - S-1-5-21-1-1001,S-1-5-21-1-1002",
        ),
        (
            "owners-empty",
            "mode = 'user'\nlock_owners = [ ]\n".to_owned(),
            "user explicit - -",
        ),
        (
            "owners-16-parts",
            format!(
                "mode = 'user'\nlock_owners = ['S-1-{}']\n",
                ["0"; 16].join("-")
            ),
            "user explicit - S-1-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0",
        ),
        (
            "owners-17-parts",
            format!(
                "mode = 'user'\nlock_owners = ['S-1-{}']\n",
                ["0"; 17].join("-")
            ),
            "refused",
        ),
        (
            "owners-leading-zero",
            "mode = 'user'\nlock_owners = ['S-1-5-021']\n".to_owned(),
            "refused",
        ),
        (
            "owners-too-big",
            "mode = 'user'\nlock_owners = ['S-1-5-4294967296']\n".to_owned(),
            "refused",
        ),
        (
            "owners-uid",
            "mode = 'user'\nlock_owners = ['1000']\n".to_owned(),
            "refused",
        ),
        (
            "owners-empty-item",
            "mode = 'user'\nlock_owners = [,]\n".to_owned(),
            "refused",
        ),
        (
            "owners-two-commas",
            "mode = 'user'\nlock_owners = ['S-1-5-18',,]\n".to_owned(),
            "refused",
        ),
        (
            "owners-multi-line",
            "mode = 'user'\nlock_owners = [\n  'S-1-5-18',\n]\n".to_owned(),
            "refused",
        ),
        (
            "quoted-key-escape",
            "mode = 'user'\n\"lock\\u005Fdir\" = 'C:\\locks'\n".to_owned(),
            "refused",
        ),
    ];
    for (name, text, _) in cases {
        std::fs::write(dir.path().join(format!("{name}.toml")), text).unwrap();
    }
    let harness = dir.path().join("harness.ps1");
    std::fs::write(
        &harness,
        "param($Script, $Dir)\n\
         $ErrorActionPreference = 'Stop'\n\
         $ast = [System.Management.Automation.Language.Parser]::ParseFile($Script, [ref]$null, [ref]$null)\n\
         $wanted = 'Get-TomlValue', 'Split-TomlString', 'Get-TomlString', 'Get-TomlStringArray', 'Get-LockOwners', 'Get-LockDir', 'Get-Installation'\n\
         foreach ($f in $ast.FindAll({ $args[0] -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $false)) {\n\
             if ($wanted -contains $f.Name) { . ([scriptblock]::Create($f.Extent.Text)) }\n\
         }\n\
         foreach ($file in Get-ChildItem -LiteralPath $Dir -Filter '*.toml') {\n\
             try {\n\
                 $i = Get-Installation $file.FullName\n\
                 $lock = Get-LockDir $file.FullName\n\
                 if ($null -eq $lock) { $lock = '-' }\n\
                 $owners = (Get-LockOwners $file.FullName) -join ','\n\
                 if (-not $owners) { $owners = '-' }\n\
                 \"$($file.BaseName)|$($i.Mode) $($i.Startup) $lock $owners\"\n\
             } catch { \"$($file.BaseName)|refused\" }\n\
         }\n",
    )
    .unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging")
        .join(INSTALLER);
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&harness)
        .arg("-Script")
        .arg(&script)
        .arg("-Dir")
        .arg(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (name, _, expected) in cases {
        let line = stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(&format!("{name}|")))
            .unwrap_or_else(|| panic!("no result for {name}: {stdout}"));
        assert_eq!(line, *expected, "{name}");
    }
}

/// The Windows installer puts the worker builds where the agent looks for them (design 7.3,
/// ADR-552): `workers` beside the installed binary, which is where `--workers` defaults to, and
/// in it each ABI an x86_64 Windows host bundles (x64 and x86) with both services, named as
/// `WorkerLayout` finds them.
#[test]
fn the_windows_installer_puts_the_workers_where_the_agent_finds_them() {
    use worker_host::abi::Abi;
    use worker_host::service::{ServiceKind, WorkerLayout};

    let script = packaging(INSTALLER);
    // `script_value` drops the closing quote with the quotes around the whole value.
    let in_program_dir = |name: &str| {
        script_value(&script, name).and_then(|value| value.strip_prefix("Join-Path $ProgramDir '"))
    };
    assert_eq!(in_program_dir("Binary"), Some("ngr-agent.exe"));
    assert_eq!(
        in_program_dir("WorkersDir"),
        Some("workers"),
        "the workers are not beside the installed binary"
    );
    let words = |name: &str| -> Vec<String> {
        script_variable_array(&script, name)
            .unwrap_or_else(|| panic!("no ${name} array"))
            .into_iter()
            .map(|word| match word {
                Word::Text(text) => text,
                Word::Var(var) => panic!("${name} holds the variable ${var}"),
            })
            .collect()
    };
    let abis = words("WorkerAbis");
    let files = words("WorkerFiles");

    // The tree the installer copies: workers\<abi>\<file> for each pair.
    let root = tempfile::tempdir().unwrap();
    for abi in &abis {
        let dir = root.path().join(abi);
        std::fs::create_dir_all(&dir).unwrap();
        for file in &files {
            std::fs::write(dir.join(file), b"").unwrap();
        }
    }
    let layout = WorkerLayout {
        root: root.path().to_path_buf(),
    };
    for abi in [Abi::WinX64, Abi::WinX86] {
        for kind in [ServiceKind::J2534V0404, ServiceKind::Iso22900] {
            layout.find(kind, abi).unwrap_or_else(|error| {
                panic!("the installer's {abis:?} x {files:?} lack {kind:?} for {abi:?}: {error}")
            });
        }
    }
    // Nothing else: every installed file is one the agent may launch.
    assert_eq!(abis.len() * files.len(), 4, "{abis:?} x {files:?}");
}
