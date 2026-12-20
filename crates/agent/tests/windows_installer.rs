//! The Windows installer script, `packaging/windows/ngr-agent.ps1` (design 6.7, ADR-543,
//! ADR-544), run on the Windows runner with the debug agent: install with the one-shot
//! `identity`, register against a stub server with the one-shot `register`, uninstall, install
//! again and purge.
//!
//! The test runs only when `NGR_TEST_WINDOWS_SERVICE_ACCOUNT=1` (the gate of
//! `windows_service_account.rs`), needs an elevated account and, unlike the other gated tests,
//! installs at the fixed places a release agent uses: the `ngr-agent` service,
//! `%ProgramFiles%\nekoguruma` and `%ProgramData%\nekoguruma\agent.toml`. It refuses to start
//! when any of them exists, so it never replaces an installation, and it purges what it
//! installed when it ends, also after a failure. Run it only on a machine you can afford that on.
//!
//! - I1: `-Install` ends with 0 and prints the key's JSON line; the worker builds are where the
//!   agent finds them, `workers` beside the installed binary, for every ABI the agent runs and
//!   both services (ADR-552); the service runs `connect
//!   --mode device --service` as `NT SERVICE\ngr-agent`, starts on demand, has the pre-shutdown
//!   timeout and no recovery action. The one-shot `identity` read the installed `agent.toml`, so
//!   the installer's ACLs pass the agent's writability check. The installation file names a
//!   `lock_dir` (a basic string with escapes, after the multi-line PEM) under a directory that
//!   does not exist: both are made, and the agent's own check of the lock directory
//!   (`vci_shell::resolve_lock_dir`) passes it (ADR-547).
//! - I2: a second `-Install` is refused.
//! - L: the service's account, running a batch file in place of `connect`, can read a lock file
//!   the administrators own, add one of its own and write it through the handle that created it,
//!   and list the directory; it can neither write or delete the administrators' file, nor delete
//!   its own, nor add a subdirectory.
//! - I3: `-Register` with an empty code file fails, and the service runs `connect` again, on
//!   demand and stopped.
//! - I4: `-Register` ends with 0 and prints the registration's JSON line for the stub's agent and
//!   I1's key; the service then runs `connect`, starts automatically and restarts 10 seconds
//!   after a failure, a non-crash failure included. While it runs, `-Uninstall` is refused,
//!   removing nothing and keeping the service, while a process the service did not start runs
//!   from an installed worker build (a copy of `ping.exe` put in the worker's place, since only
//!   the path is checked), naming the process (ADR-553).
//! - I5: `-Uninstall` removes the service, the binary and the worker builds (one copied from a
//!   read-only file) and keeps `agent.toml` and the lock
//!   directory; a new `-Install` prints the same key, since the account and its profile are the
//!   same, keeps L's lock files, and the agent's check still passes the directory.
//! - I6: `-Uninstall -Purge` also removes `agent.toml`, the lock directory and the account's
//!   state, and keeps the directory above the lock directory.
//! - I7: `-Install` is refused before it installs anything for a `lock_dir` that holds a file
//!   other than a lock file, a directory owned by the account running the test (not SYSTEM or
//!   the administrators), an administrators' directory the Users group may change, and a
//!   `lock_dir` written in a form the installer does not read: twice,
//!   with a `..` component, as a UNC path, with an escape other than `\\` and `\"`, or as a
//!   multi-line string. A `-Workers` directory that lacks one ABI's build of one service is
//!   refused too, naming the missing file, for a device-mode file and for a user-mode one whose
//!   `lock_dir` is not created.
//! - U1: `-Install` of a user-mode file with `startup = "auto"` installs the binary and the file,
//!   no service, and the login entry: the `Run` value `ngr-agent` under HKLM holds the installed
//!   binary's `connect --mode user`; its output tells each user to register (ADR-549).
//! - U2: a second `-Install`, of either mode, is refused while the login entry exists.
//! - U3: `-Register` is refused, naming the user's own `register --mode user`.
//! - U4: `-Uninstall` is refused, removing nothing, while a process runs from the installed
//!   binary (a copy of `ping.exe` put in its place, since only the path is checked), and while
//!   one runs from an installed worker build that no service started (a copy of `ping.exe` put in
//!   the worker's place: a worker that outlived its agent), naming the process (ADR-553). The
//!   service's own workers, which `-Uninstall` lets through and waits for after the service
//!   stops, are not exercised: the installed service would have to run a job on a VCI.
//! - U5: `-Uninstall` removes the login entry and the binary and keeps the file; `-Purge` removes
//!   the file.
//! - U6: with `startup = "explicit"` no login entry is written, and a device-mode `-Install` is
//!   still refused while the installed binary exists.
//! - U7: a device-mode file with `startup = "explicit"`, and a file whose `lock_owners` is not a
//!   SID or is a multi-line array, are refused before anything is installed.
//! - U8: a user-mode file that names a missing `lock_dir` in the data directory, whose ACL the
//!   installation's copy resets beneath it, and lists two accounts in `lock_owners` installs, and the agent's own check passes the directory (ADR-550). Two services' virtual
//!   accounts stand in for two users, members of the Users group as a user is: the first adds a
//!   lock file; the second reads it but can neither write nor delete it, adds one of its own and
//!   cannot add a subdirectory.
//! - U9: after `-Uninstall`, which keeps the lock directory, an `-Install` whose `lock_owners`
//!   leaves out the second account is refused before anything is installed, since its lock file
//!   stays; `-Uninstall -Purge` then removes the directory, whose files the installed file's
//!   `lock_owners` trusts.

#![cfg(windows)]

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shared_crypto::registration::RegistrationCode;
use worker_host::service::{OperatingMode, ServiceKind, WorkerLayout};

#[path = "support/installation_file.rs"]
mod installation_file;
#[path = "support/registration_stub.rs"]
mod registration_stub;
#[path = "support/windows_service.rs"]
mod windows_service_support;

use registration_stub::{AGENT_ID, honest, key_id, new_server};
use windows_service_support::{admin_only_dir, enabled, run, secure_dir};

const SERVICE: &str = "ngr-agent";

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/windows/ngr-agent.ps1")
}

fn under(variable: &str, path: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).unwrap_or_else(|| panic!("{variable} is unset")))
        .join(path)
}

fn program_dir() -> PathBuf {
    under("ProgramFiles", "nekoguruma")
}

fn installed_file() -> PathBuf {
    under("ProgramData", r"nekoguruma\agent.toml")
}

fn state_dir() -> PathBuf {
    under(
        "SystemRoot",
        r"ServiceProfiles\ngr-agent\AppData\Local\nekoguruma",
    )
}

/// Stand-ins for the worker builds in the layout `-Workers` takes: both services for both
/// Windows ABIs. The installer only copies them. One is read-only, as a file on read-only media
/// is, which the installed copy must not stay, or `-Uninstall` could not delete it (I5).
fn worker_builds(root: &Path) {
    for abi in ["win-x64", "win-x86"] {
        let dir = root.join(abi);
        fs::create_dir_all(&dir).unwrap();
        for file in ["j2534-0404-service.exe", "iso22900-service.exe"] {
            fs::write(dir.join(file), "").unwrap();
        }
    }
    let read_only = root.join(r"win-x64\j2534-0404-service.exe");
    let mut permissions = fs::metadata(&read_only).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&read_only, permissions).unwrap();
}

/// Runs the installer in Windows PowerShell 5.1 and returns its exit code and output.
fn installer(arguments: &[&str]) -> (Option<i32>, String) {
    let script = script();
    let mut all = vec![
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        script.to_str().unwrap(),
    ];
    all.extend_from_slice(arguments);
    let (code, text) = run("powershell.exe", &all);
    println!("--- ngr-agent.ps1 {arguments:?}: {code:?}\n{text}");
    (code, text)
}

/// The JSON object on the last non-empty line of the installer's output.
fn last_json(text: &str) -> serde_json::Value {
    let line = text
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or_default();
    serde_json::from_str(line).unwrap_or_else(|error| panic!("not JSON ({error}): {line:?}"))
}

/// The login entry's command line: the `ngr-agent` value under HKLM's `Run` key, if any.
fn run_value() -> Option<String> {
    let (code, text) = run(
        "reg.exe",
        &[
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "ngr-agent",
        ],
    );
    if code != Some(0) {
        return None;
    }
    text.lines()
        .find_map(|line| line.split_once("REG_SZ"))
        .map(|(_, value)| value.trim().to_owned())
}

/// Kills a process the test started when the test ends, also after a failed assertion.
struct Kill(std::process::Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn service_exists() -> bool {
    run("sc.exe", &["query", SERVICE]).0 == Some(0)
}

fn query(arguments: &[&str]) -> String {
    let (code, text) = run(arguments[0], &arguments[1..]);
    assert_eq!(code, Some(0), "{arguments:?}: {text}");
    text
}

/// The directory the test's lock directory and probe go in, which the installer makes.
fn test_root() -> PathBuf {
    under(
        "ProgramData",
        &format!("ngr-installer-test-{}", std::process::id()),
    )
}

/// Purges whatever the test installed when it ends, also after a failed assertion, and removes
/// the test's directory, which the purge keeps.
struct Purge;

impl Drop for Purge {
    fn drop(&mut self) {
        installer(&["-Uninstall", "-Purge"]);
        let _ = fs::remove_dir_all(test_root());
    }
}

/// How long the probe's batch file may take to leave its marker file.
const PROBE_WAIT: Duration = Duration::from_secs(90);

/// Waits until `probe` holds `done.txt`, then until `service` has stopped.
fn wait_for_probe(probe: &Path, service: &str, started: &str) {
    let deadline = Instant::now() + PROBE_WAIT;
    while !probe.join("done.txt").exists() {
        assert!(
            Instant::now() < deadline,
            "the probe did not finish within {PROBE_WAIT:?}: {started}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // cmd.exe never reports to the service manager, which marks the start failed once it ends.
    let deadline = Instant::now() + PROBE_WAIT;
    while !query(&["sc.exe", "query", service]).contains("STOPPED") {
        assert!(
            Instant::now() < deadline,
            "the probe's service did not stop"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A service of the test's own whose virtual account, `NT SERVICE\<name>`, stands in for a user
/// (U8): a member of the Users group, as a user is, with an account of its own. It runs a batch
/// file in a directory of its own under `root`, and is deleted when dropped.
struct ProbeAccount {
    service: String,
    probe: PathBuf,
    sid: String,
    _cleanup: windows_service_support::Cleanup,
}

impl ProbeAccount {
    fn new(root: &Path, name: &str) -> ProbeAccount {
        let service = format!("ngr-installer-test-{name}");
        let probe = root.join(format!("probe-{name}"));
        let cleanup = windows_service_support::Cleanup {
            service: service.clone(),
            dirs: vec![probe.clone()],
        };
        let account = format!(r"NT SERVICE\{service}");
        let file = probe.join("probe.cmd");
        let command = format!("cmd.exe /c \"{}\"", file.display());
        query(&[
            "sc.exe", "create", &service, "binPath=", &command, "obj=", &account, "start=",
            "demand",
        ]);
        fs::create_dir(&probe).unwrap();
        secure_dir(&probe, &account);
        let shown = query(&["sc.exe", "showsid", &service]);
        let sid = shown
            .lines()
            .find_map(|line| line.trim().strip_prefix("SERVICE SID:"))
            .map(|sid| sid.trim().to_owned())
            .unwrap_or_else(|| panic!("no SID in {shown}"));
        ProbeAccount {
            service,
            probe,
            sid,
            _cleanup: cleanup,
        }
    }

    /// Runs `batch` as the account, which also writes what `whoami /groups` prints, or its error,
    /// to `groups.txt` for a failure's message, and returns once it has ended.
    fn run(&self, batch: &str) {
        for leftover in ["done.txt", "groups.txt"] {
            let _ = fs::remove_file(self.probe.join(leftover));
        }
        fs::write(
            self.probe.join("probe.cmd"),
            format!(
                "@echo off\r\ncd /d \"%~dp0\"\r\nwhoami /groups >groups.txt 2>&1\r\n\
                 {batch}>done.txt echo done\r\n"
            ),
        )
        .unwrap();
        let (_, started) = run("sc.exe", &["start", &self.service]);
        wait_for_probe(&self.probe, &self.service, &started);
    }

    fn read(&self, name: &str) -> String {
        read_trimmed(&self.probe.join(name))
    }
}

/// Runs `batch` as the service's account (L): the service runs it in place of `connect` and the
/// installed command line is put back afterwards. Returns once `done.txt` is in `probe`.
fn run_as_service(probe: &Path, batch: &str) {
    let file = probe.join("probe.cmd");
    fs::write(&file, batch).unwrap();
    let command = format!("cmd.exe /c \"{}\"", file.display());
    query(&["sc.exe", "config", SERVICE, "binPath=", &command]);
    let (_, started) = run("sc.exe", &["start", SERVICE]);
    wait_for_probe(probe, SERVICE, &started);
    let connect = format!(
        "\"{}\" connect --mode device --service",
        program_dir().join("ngr-agent.exe").display()
    );
    query(&["sc.exe", "config", SERVICE, "binPath=", &connect]);
}

/// The file's text, trimmed, or `None` when it cannot be read (for an assertion whose message
/// should still be shown).
fn read_if_any(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .trim()
        .to_owned()
}

#[test]
fn the_installer_installs_registers_and_uninstalls_the_device_service() {
    if !enabled() {
        return;
    }
    assert!(
        !service_exists()
            && run_value().is_none()
            && !program_dir().exists()
            && !installed_file().exists()
            && !state_dir().exists(),
        "an ngr-agent installation exists on this machine; the test does not replace it"
    );
    let root = test_root();
    assert!(!root.exists(), "{} exists", root.display());
    let lock_dir = root.join("locks");
    let _purge = Purge;
    let server = new_server();
    let stub = honest(&server, |_| {});
    let work = tempfile::tempdir().unwrap();
    let toml = work.path().join("agent.toml");
    fs::write(
        &toml,
        installation_file::text_with_lock_dir(
            "device",
            &format!("http://127.0.0.1:{}", stub.port),
            &lock_dir,
        ),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_ngr-agent");
    let workers = work.path().join("workers");
    worker_builds(&workers);
    let install = || {
        installer(&[
            "-Install",
            "-AgentBinary",
            binary,
            "-Workers",
            workers.to_str().unwrap(),
            "-InstallationFile",
            toml.to_str().unwrap(),
            // The debug agent selects the DPAPI store only when asked.
            "-ServiceEnvironment",
            "NGR_AGENT_KEY_STORE=dpapi",
        ])
    };

    // I1.
    let (code, text) = install();
    assert_eq!(code, Some(0));
    let identity = last_json(&text);
    let layout = WorkerLayout {
        root: program_dir().join("workers"),
    };
    for abi in agent::launch::runnable_abis() {
        for kind in [ServiceKind::J2534V0404, ServiceKind::Iso22900] {
            layout
                .find(kind, abi)
                .unwrap_or_else(|error| panic!("no installed {kind:?} for {abi:?}: {error}"));
        }
    }
    let fingerprint = identity["fingerprint"].as_str().unwrap().to_owned();
    let pem = identity["public_key_pem"].as_str().unwrap().to_owned();
    let config = query(&["sc.exe", "qc", SERVICE]);
    for expected in [
        "DEMAND_START",
        r"NT SERVICE\ngr-agent",
        "ngr-agent.exe\" connect --mode device --service",
    ] {
        assert!(config.contains(expected), "no {expected:?} in {config}");
    }
    let preshutdown = query(&[
        "reg.exe",
        "query",
        r"HKLM\SYSTEM\CurrentControlSet\Services\ngr-agent",
        "/v",
        "PreshutdownTimeout",
    ]);
    assert!(preshutdown.contains("0x2bf20"), "{preshutdown}");
    let failure = query(&["sc.exe", "qfailure", SERVICE]);
    assert!(
        !failure.contains("RESTART"),
        "recovery actions before registering: {failure}"
    );
    assert!(lock_dir.is_dir(), "no lock directory");
    agent::vci_shell::resolve_lock_dir(
        OperatingMode::Device,
        Some(&lock_dir),
        &agent::installation::trusted_owners(),
        &[],
    )
    .expect("the agent takes the installer's lock directory");

    // I2.
    let (code, _) = install();
    assert_ne!(code, Some(0));
    assert!(service_exists());

    // L. The administrators' file, made by this elevated test and given to the administrators.
    let theirs = lock_dir.join("vci-41.lock");
    fs::write(&theirs, "").unwrap();
    query(&[
        "icacls.exe",
        theirs.to_str().unwrap(),
        "/setowner",
        "*S-1-5-32-544",
    ]);
    let probe = root.join("probe");
    fs::create_dir(&probe).unwrap();
    secure_dir(&probe, r"NT SERVICE\ngr-agent");
    let locks = lock_dir.display();
    run_as_service(
        &probe,
        &format!(
            "@echo off\r\n\
             cd /d \"%~dp0\"\r\n\
             type \"{locks}\\vci-41.lock\" >nul 2>nul && (>read.txt echo ok) || (>read.txt echo failed)\r\n\
             (>\"{locks}\\vci-42.lock\" echo x) 2>nul\r\n\
             (>>\"{locks}\\vci-41.lock\" echo y) 2>nul\r\n\
             dir /b \"{locks}\" >list.txt 2>nul\r\n\
             del /f /q \"{locks}\\vci-41.lock\" 2>nul\r\n\
             del /f /q \"{locks}\\vci-42.lock\" 2>nul\r\n\
             mkdir \"{locks}\\sub\" 2>nul\r\n\
             >done.txt echo done\r\n"
        ),
    );
    assert_eq!(read_trimmed(&probe.join("read.txt")), "ok");
    assert_eq!(
        read_trimmed(&lock_dir.join("vci-42.lock")),
        "x",
        "the account's own file"
    );
    assert_eq!(
        fs::read(&theirs).unwrap(),
        b"",
        "the account wrote the administrators' file"
    );
    let listed = read_trimmed(&probe.join("list.txt"));
    assert!(
        listed.contains("vci-41.lock") && listed.contains("vci-42.lock"),
        "the account's listing: {listed:?}"
    );
    assert!(
        lock_dir.join("vci-41.lock").is_file(),
        "the account deleted the administrators' file"
    );
    assert!(
        !lock_dir.join("sub").exists(),
        "the account added a subdirectory"
    );

    // I3: the code is read before any connection, so the run fails without the stub.
    let code_file = work.path().join("code.txt");
    fs::write(&code_file, "").unwrap();
    let server_key = key_id(&server);
    let register = || {
        installer(&[
            "-Register",
            "-ServerKey",
            &server_key,
            "-CodeFile",
            code_file.to_str().unwrap(),
        ])
    };
    let (code, _) = register();
    assert_ne!(code, Some(0));
    let config = query(&["sc.exe", "qc", SERVICE]);
    assert!(
        config.contains("DEMAND_START") && config.contains("connect --mode device --service"),
        "{config}"
    );
    let state = query(&["sc.exe", "query", SERVICE]);
    assert!(state.contains("STOPPED"), "{state}");

    // I4.
    let registration_code = RegistrationCode::generate().unwrap();
    fs::write(&code_file, registration_code.as_str()).unwrap();
    let (code, text) = register();
    assert_eq!(code, Some(0));
    let registered = last_json(&text);
    assert_eq!(registered["agent_id"], AGENT_ID);
    assert_eq!(registered["agent_key_fingerprint"], fingerprint.as_str());
    let port = stub.port;
    let seen = stub.finish().expect("the register run reached the stub");
    assert_eq!(seen.json()["publicKey"], pem.as_str());
    // The started `connect` dials the stub's port until the uninstall: hold it, so that no other
    // test's stub, running beside this one, gets it.
    let _held = TcpListener::bind(("127.0.0.1", port));
    let config = query(&["sc.exe", "qc", SERVICE]);
    assert!(
        config.contains("AUTO_START") && config.contains("connect --mode device --service"),
        "{config}"
    );
    let failure = query(&["sc.exe", "qfailure", SERVICE]);
    assert!(
        failure.contains("RESTART -- Delay = 10000"),
        "no recovery actions after registering: {failure}"
    );
    let flag = query(&["sc.exe", "qfailureflag", SERVICE]);
    assert!(flag.contains("TRUE"), "no non-crash failure flag: {flag}");
    // A worker build the running service did not start runs from the installation: one that
    // outlived its agent. `ping.exe` stands in for it, since only the path is checked; the
    // read-only build I5 checks is left alone.
    let worker = program_dir().join(r"workers\win-x86\iso22900-service.exe");
    fs::copy(under("SystemRoot", r"System32\PING.EXE"), &worker).unwrap();
    let mut running = Kill(
        std::process::Command::new(&worker)
            .args(["-n", "120", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(
        running.0.try_wait().unwrap().is_none(),
        "the stand-in for a worker ended at once"
    );
    let (code, output) = installer(&["-Uninstall"]);
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(
        words.contains(&format!("process{}", running.0.id())) && words.contains("aworkerruns"),
        "{words}"
    );
    assert!(service_exists());
    assert!(worker.is_file() && program_dir().join("ngr-agent.exe").is_file());
    assert!(installed_file().is_file());
    drop(running);

    // I5.
    let (code, _) = installer(&["-Uninstall"]);
    assert_eq!(code, Some(0));
    assert!(!service_exists());
    assert!(!program_dir().exists());
    assert!(installed_file().exists());
    assert!(lock_dir.join("vci-42.lock").is_file());
    let (code, text) = install();
    assert_eq!(code, Some(0));
    assert_eq!(last_json(&text)["fingerprint"], fingerprint.as_str());
    assert!(lock_dir.join("vci-41.lock").is_file() && lock_dir.join("vci-42.lock").is_file());
    agent::vci_shell::resolve_lock_dir(
        OperatingMode::Device,
        Some(&lock_dir),
        &agent::installation::trusted_owners(),
        &[],
    )
    .expect("the agent takes the reinstalled lock directory");

    // I6.
    let (code, _) = installer(&["-Uninstall", "-Purge"]);
    assert_eq!(code, Some(0));
    assert!(!service_exists());
    assert!(!installed_file().exists());
    assert!(!state_dir().exists());
    assert!(!lock_dir.exists() && root.is_dir());

    // I7. Each file is refused before anything is installed.
    let refused = |text: &str, reason: &str| {
        fs::write(&toml, text).unwrap();
        let (code, output) = install();
        assert_ne!(code, Some(0), "{reason}");
        assert!(
            !service_exists() && !program_dir().exists() && !installed_file().exists(),
            "{reason}: something was installed"
        );
        // PowerShell wraps a long error message at the console's width.
        output.split_whitespace().collect::<String>()
    };
    let base = installation_file::text("device", "http://127.0.0.1:1");
    // A directory only the system and the administrators may change, holding another file.
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("notes.txt"), "").unwrap();
    admin_only_dir(&other);
    let words = refused(
        &installation_file::text_with_lock_dir("device", "http://127.0.0.1:1", &other),
        "a directory holding another file",
    );
    assert!(words.contains("notalockfile"), "{words}");
    let foreign = root.join("foreign");
    fs::create_dir(&foreign).unwrap();
    let me = format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap(),
        std::env::var("USERNAME").unwrap()
    );
    query(&["icacls.exe", foreign.to_str().unwrap(), "/setowner", &me]);
    let words = refused(
        &installation_file::text_with_lock_dir("device", "http://127.0.0.1:1", &foreign),
        "a directory the test's account owns",
    );
    assert!(words.contains("isnotownedbySYSTEM"), "{words}");
    let open = root.join("open");
    fs::create_dir(&open).unwrap();
    query(&[
        "icacls.exe",
        open.to_str().unwrap(),
        "/grant",
        "*S-1-5-32-545:(OI)(CI)F",
    ]);
    query(&[
        "icacls.exe",
        open.to_str().unwrap(),
        "/setowner",
        "*S-1-5-32-544",
    ]);
    let words = refused(
        &installation_file::text_with_lock_dir("device", "http://127.0.0.1:1", &open),
        "an administrators' directory the Users group may change",
    );
    assert!(words.contains("canbechangedbyaregularuser"), "{words}");
    let literal = |path: &str| format!("lock_dir = '{path}'\n");
    let fresh = root.join("fresh");
    let fresh = fresh.to_str().unwrap();
    for (line, reason) in [
        (
            format!("{}{}", literal(fresh), literal(fresh)),
            "the key twice",
        ),
        (literal(&format!(r"{fresh}\..\fresh")), "a .. component"),
        (literal(r"\\server\share\locks"), "a UNC path"),
        (
            format!("lock_dir = \"{}\\t\"\n", fresh.replace('\\', "\\\\")),
            "another escape",
        ),
        (
            format!("lock_dir = '''\n{fresh}'''\n"),
            "a multi-line string",
        ),
    ] {
        refused(&format!("{base}{line}"), reason);
    }
    assert!(!root.join("fresh").exists());
    fs::write(&toml, &base).unwrap();
    let partial = work.path().join("partial");
    worker_builds(&partial);
    fs::remove_file(partial.join(r"win-x86\iso22900-service.exe")).unwrap();
    let (code, output) = installer(&[
        "-Install",
        "-AgentBinary",
        binary,
        "-Workers",
        partial.to_str().unwrap(),
        "-InstallationFile",
        toml.to_str().unwrap(),
    ]);
    assert_ne!(code, Some(0));
    assert!(
        !service_exists() && !program_dir().exists() && !installed_file().exists(),
        "an incomplete -Workers installed something"
    );
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains(r"win-x86\iso22900-service.exe"), "{words}");
    // In user mode the lock directory is made before anything is copied; the workers are
    // checked before that.
    let user_lock_dir = root.join("user-locks");
    fs::write(
        &toml,
        installation_file::text_with_lock_dir("user", "http://127.0.0.1:1", &user_lock_dir),
    )
    .unwrap();
    let (code, output) = installer(&[
        "-Install",
        "-AgentBinary",
        binary,
        "-Workers",
        partial.to_str().unwrap(),
        "-InstallationFile",
        toml.to_str().unwrap(),
    ]);
    assert_ne!(code, Some(0));
    assert!(
        !user_lock_dir.exists() && !program_dir().exists() && !installed_file().exists(),
        "an incomplete -Workers installed something for a user-mode file"
    );
    assert!(run_value().is_none());
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains(r"win-x86\iso22900-service.exe"), "{words}");

    // U1.
    let user_file = |startup: &str| {
        format!(
            "{}startup = \"{startup}\"\n",
            installation_file::text("user", "http://127.0.0.1:1")
        )
    };
    fs::write(&toml, user_file("auto")).unwrap();
    let install_user = || {
        installer(&[
            "-Install",
            "-AgentBinary",
            binary,
            "-Workers",
            workers.to_str().unwrap(),
            "-InstallationFile",
            toml.to_str().unwrap(),
        ])
    };
    let (code, text) = install_user();
    assert_eq!(code, Some(0));
    let installed = program_dir().join("ngr-agent.exe");
    assert!(
        !service_exists(),
        "a user-mode installation made the service"
    );
    assert!(installed.is_file() && installed_file().is_file());
    let expected = format!("\"{}\" connect --mode user", installed.display());
    assert_eq!(run_value().as_deref(), Some(expected.as_str()));
    assert!(text.contains("register --mode user"), "{text}");

    // U2.
    let (code, _) = install_user();
    assert_ne!(code, Some(0));
    fs::write(
        &toml,
        installation_file::text("device", "http://127.0.0.1:1"),
    )
    .unwrap();
    let (code, output) = install();
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains("loginentry"), "{words}");
    assert!(!service_exists());
    assert_eq!(run_value().as_deref(), Some(expected.as_str()));

    // U3.
    let (code, output) = register();
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains("register--modeuser"), "{words}");

    // U4.
    // One process with no children, so that killing it ends everything that holds the test's
    // inherited handles.
    let ping = under("SystemRoot", r"System32\PING.EXE");
    fs::copy(&ping, &installed).unwrap();
    let mut running = Kill(
        std::process::Command::new(&installed)
            .args(["-n", "120", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(
        running.0.try_wait().unwrap().is_none(),
        "the stand-in for a user's agent ended at once"
    );
    let (code, output) = installer(&["-Uninstall"]);
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(
        words.contains(&format!("process{}", running.0.id())),
        "{words}"
    );
    assert!(installed.is_file() && installed_file().is_file());
    assert_eq!(run_value().as_deref(), Some(expected.as_str()));
    drop(running);
    let worker = program_dir().join(r"workers\win-x64\j2534-0404-service.exe");
    fs::copy(&ping, &worker).unwrap();
    let mut running = Kill(
        std::process::Command::new(&worker)
            .args(["-n", "120", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(
        running.0.try_wait().unwrap().is_none(),
        "the stand-in for a worker ended at once"
    );
    let (code, output) = installer(&["-Uninstall"]);
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(
        words.contains(&format!("process{}", running.0.id())) && words.contains("aworkerruns"),
        "{words}"
    );
    assert!(worker.is_file() && installed.is_file() && installed_file().is_file());
    assert_eq!(run_value().as_deref(), Some(expected.as_str()));
    drop(running);

    // U5.
    let (code, _) = installer(&["-Uninstall"]);
    assert_eq!(code, Some(0));
    assert!(run_value().is_none());
    assert!(!program_dir().exists());
    assert!(installed_file().exists());
    let (code, _) = installer(&["-Uninstall", "-Purge"]);
    assert_eq!(code, Some(0));
    assert!(!installed_file().exists());

    // U6.
    fs::write(&toml, user_file("explicit")).unwrap();
    let (code, _) = install_user();
    assert_eq!(code, Some(0));
    assert!(installed.is_file() && installed_file().is_file());
    assert!(
        run_value().is_none(),
        "a login entry for startup = \"explicit\""
    );
    // The installed binary alone keeps the other mode out.
    fs::write(
        &toml,
        installation_file::text("device", "http://127.0.0.1:1"),
    )
    .unwrap();
    let (code, output) = install();
    assert_ne!(code, Some(0));
    assert!(!service_exists(), "a device install over a user-mode one");
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains("uninstallitfirst"), "{words}");
    let (code, _) = installer(&["-Uninstall", "-Purge"]);
    assert_eq!(code, Some(0));

    // U7.
    refused(
        &format!(
            "{}startup = \"explicit\"\n",
            installation_file::text("device", "http://127.0.0.1:1")
        ),
        "a device-mode file with startup = \"explicit\"",
    );
    for (line, reason) in [
        (
            "lock_owners = ['S-1-5-21-01']\n",
            "a SID part with a leading zero",
        ),
        ("lock_owners = ['1000']\n", "a uid"),
        ("lock_owners = [\n  'S-1-5-18',\n]\n", "a multi-line array"),
    ] {
        fs::write(&toml, format!("{}{line}", user_file("explicit"))).unwrap();
        let (code, output) = install_user();
        assert_ne!(code, Some(0), "{reason}");
        assert!(
            !program_dir().exists() && !installed_file().exists() && run_value().is_none(),
            "{reason}: something was installed"
        );
        let words = output.split_whitespace().collect::<String>();
        assert!(words.contains("lock_owners"), "{reason}: {words}");
    }

    // U8.
    let first = ProbeAccount::new(&root, "a");
    let second = ProbeAccount::new(&root, "b");
    // In the data directory, whose ACL the installation's copy resets beneath it.
    let user_locks = installed_file().with_file_name("user-locks");
    let shared = |owners: &[&str]| {
        let listed = owners
            .iter()
            .map(|sid| format!("'{sid}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{}lock_dir = {}\nlock_owners = [{listed}]\n",
            user_file("explicit"),
            installation_file::toml_string(user_locks.to_str().unwrap())
        )
    };
    fs::write(&toml, shared(&[&first.sid, &second.sid])).unwrap();
    let (code, _) = install_user();
    assert_eq!(code, Some(0));
    assert!(user_locks.is_dir(), "no user-mode lock directory");
    assert!(run_value().is_none());
    agent::vci_shell::resolve_lock_dir(
        OperatingMode::User,
        Some(&user_locks),
        &agent::installation::trusted_owners(),
        &[],
    )
    .expect("the agent takes the installer's user-mode lock directory");
    let locks = user_locks.display();
    first.run(&format!("(>\"{locks}\\vci-51.lock\" echo a) 2>nul\r\n"));
    // Only the Users group's entry lets an account that is neither the system nor an
    // administrator add a file, so the file shows that the stand-in is in the group.
    assert_eq!(
        read_if_any(&user_locks.join("vci-51.lock")).as_deref(),
        Some("a"),
        "the first account's own file, which only the Users group's entry lets it add; its \
         groups: {}",
        first.read("groups.txt")
    );
    second.run(&format!(
        "type \"{locks}\\vci-51.lock\" >read.txt 2>nul || (>read.txt echo failed)\r\n\
         (>>\"{locks}\\vci-51.lock\" echo b) 2>nul\r\n\
         del /f /q \"{locks}\\vci-51.lock\" 2>nul\r\n\
         (>\"{locks}\\vci-52.lock\" echo b) 2>nul\r\n\
         dir /b \"{locks}\" >list.txt 2>&1\r\n\
         mkdir \"{locks}\\sub\" 2>nul\r\n"
    ));
    assert_eq!(
        second.read("read.txt"),
        "a",
        "the second account read the first's file"
    );
    assert_eq!(
        read_trimmed(&user_locks.join("vci-51.lock")),
        "a",
        "the second account wrote or deleted the first's file"
    );
    let listed = second.read("list.txt");
    assert!(
        listed.contains("vci-52.lock"),
        "the second account did not add its own file, which only the Users group's entry lets it \
         add; it listed {listed:?}; its groups: {}",
        second.read("groups.txt")
    );
    // An account may delete its own file (ADR-550), so the probe leaves it, for U9.
    assert!(
        !user_locks.join("sub").exists(),
        "the second account added a subdirectory"
    );

    // U9.
    let (code, _) = installer(&["-Uninstall"]);
    assert_eq!(code, Some(0));
    assert!(user_locks.join("vci-52.lock").is_file());
    let kept = fs::read_to_string(installed_file()).unwrap();
    fs::write(&toml, shared(&[&first.sid])).unwrap();
    let (code, output) = install_user();
    assert_ne!(code, Some(0));
    let words = output.split_whitespace().collect::<String>();
    assert!(words.contains("vci-52.lock"), "{words}");
    assert!(!program_dir().exists(), "something was installed");
    assert_eq!(
        fs::read_to_string(installed_file()).unwrap(),
        kept,
        "the refused install replaced the installed file"
    );
    let (code, _) = installer(&["-Uninstall", "-Purge"]);
    assert_eq!(code, Some(0));
    assert!(!user_locks.exists());
    assert!(!installed_file().exists());
}
