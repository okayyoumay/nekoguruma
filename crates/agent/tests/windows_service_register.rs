//! `ngr-agent identity --service` and `register --service` under the Windows service control
//! manager (design 6.5, 6.7): the installer's one-shot runs of the device-mode service, which make
//! and register the key of the service's own account `NT SERVICE\<name>` in its DPAPI store
//! (ADR-507).
//!
//! The test runs only when `NGR_TEST_WINDOWS_SERVICE_ACCOUNT=1` (the gate of
//! `windows_service_account.rs`), and then a failure to create or start the service fails it
//! rather than skipping it. It needs an elevated account. It creates one service that runs the
//! debug agent as `NT SERVICE\<name>`, with the installation file, the state directory (so the
//! key file and the registration record) and the profile directory (so the operational log) in a
//! directory of its own that only that account and the administrators may use, and changes the
//! service's command line between the runs, as the installer does: the account, and so the key,
//! belongs to the service's name. It prints what the runs left, always.
//!
//! - R1: `identity --service` ends with no error and writes the key's line to its `--output`
//!   file; the key is a DPAPI file in the state directory.
//! - R2: `register --service` whose code file is missing ends with the service-specific code 1,
//!   leaves event 1, writes no `--output` file, connects to nothing, and writes the reason to the
//!   operational log in the profile directory.
//! - R4: `identity --service` again, with R1's `--output` file still there, ends with the
//!   service-specific code 1 and leaves that file as it was.
//! - R3: `register --service` with a code ends with no error, its `--output` file names the stub
//!   server's agent and the key R1 printed, and the stub saw that key.

#![cfg(windows)]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shared_crypto::registration::RegistrationCode;
use windows_service::service::{
    Service, ServiceAccess, ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType,
    ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

#[path = "support/installation_file.rs"]
mod installation_file;
#[path = "support/registration_stub.rs"]
mod registration_stub;
#[path = "support/windows_service.rs"]
mod windows_service_support;

use registration_stub::{AGENT_ID, honest, key_id, new_server};
use windows_service_support::{Cleanup, enabled, print_tree, run, secure_dir};

const RUN_WAIT: Duration = Duration::from_secs(60);

/// The service, its directory and its manager handle.
struct Fixture {
    name: String,
    dir: PathBuf,
    executable: PathBuf,
    service: Service,
    _cleanup: Cleanup,
}

impl Fixture {
    /// Creates the directory, the installation file for a server at `port` and the service,
    /// whose command line is set by [`Fixture::run`].
    fn new(port: u16) -> Fixture {
        let name = format!("ngr-register-{}", std::process::id());
        let account = format!("NT SERVICE\\{name}");
        // A directory with no space in its path, so the command line needs no quoting.
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        let dir = PathBuf::from(format!("{drive}\\{name}"));
        fs::create_dir_all(&dir).unwrap();
        let cleanup = Cleanup {
            service: name.clone(),
            dirs: vec![dir.clone()],
        };
        let executable = dir.join(windows_service_support::AGENT_COPY);
        fs::copy(env!("CARGO_BIN_EXE_ngr-agent"), &executable).unwrap();
        fs::create_dir(dir.join("state")).unwrap();
        fs::create_dir(dir.join("local")).unwrap();
        fs::write(
            dir.join("agent.toml"),
            installation_file::text("device", &format!("http://127.0.0.1:{port}")),
        )
        .unwrap();

        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .expect("the service manager cannot be opened");
        let service = manager
            .create_service(
                &info(&name, &executable, &["identity"]),
                ServiceAccess::START
                    | ServiceAccess::STOP
                    | ServiceAccess::QUERY_STATUS
                    | ServiceAccess::CHANGE_CONFIG
                    | ServiceAccess::DELETE,
            )
            .expect("the service cannot be created");
        // The account exists once the service does: only now can the directory be handed to it.
        secure_dir(&dir, &account);
        let fixture = Fixture {
            name,
            dir,
            executable,
            service,
            _cleanup: cleanup,
        };
        fixture.set_environment();
        fixture
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// The service's variables, as its `Environment` registry value: the DPAPI store, with the
    /// state and profile directories in the service's directory.
    fn set_environment(&self) {
        let data = [
            format!(
                "{}={}",
                installation_file::VAR,
                self.dir.join("agent.toml").display()
            ),
            "NGR_AGENT_KEY_STORE=dpapi".to_owned(),
            format!("NGR_AGENT_STATE_DIR={}", self.state().display()),
            format!("LOCALAPPDATA={}", self.dir.join("local").display()),
        ];
        let key = format!("HKLM\\SYSTEM\\CurrentControlSet\\Services\\{}", self.name);
        let (code, text) = run(
            "reg.exe",
            &[
                "add",
                &key,
                "/v",
                "Environment",
                "/t",
                "REG_MULTI_SZ",
                "/s",
                "|",
                "/d",
                &data.join("|"),
                "/f",
            ],
        );
        assert_eq!(code, Some(0), "reg add: {text}");
    }

    /// Points the service's command line at `arguments`, as the installer does for a one-shot
    /// run, runs it and gives the exit code the stopped service reports.
    fn run(&self, arguments: &[&str]) -> ServiceExitCode {
        self.service
            .change_config(&info(&self.name, &self.executable, arguments))
            .expect("the service's command line cannot be changed");
        self.service
            .start::<&str>(&[])
            .unwrap_or_else(|error| panic!("the service did not start: {error}"));
        let deadline = Instant::now() + RUN_WAIT;
        let exit = loop {
            let status = self.service.query_status().expect("the status");
            if status.current_state == ServiceState::Stopped {
                break status.exit_code;
            }
            assert!(
                Instant::now() < deadline,
                "the run did not end within {RUN_WAIT:?}: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        };
        println!("--- {arguments:?}: {exit:?}");
        print_tree(&self.dir, false);
        exit
    }

    /// Every file of the operational log in the profile directory, as one text.
    fn log(&self) -> String {
        let dir = self.dir.join("local").join("nekoguruma").join("logs");
        let mut text = String::new();
        for entry in fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("{} cannot be listed: {error}", dir.display()))
            .flatten()
        {
            text.push_str(&String::from_utf8_lossy(&fs::read(entry.path()).unwrap()));
        }
        text
    }

    /// The Application event of this service with `id`, as XML; empty when there is none. XML,
    /// since the source is not registered: the text rendering looks the event ID up as a message
    /// and shows the system's text for that number, while the XML holds the event's own string.
    fn event(&self, id: u32) -> String {
        let query = format!(
            "/q:*[System[Provider[@Name='{}'] and (EventID={id})]]",
            self.name
        );
        for _ in 0..25 {
            let (_, text) = run(
                "wevtutil.exe",
                &["qe", "Application", &query, "/c:1", "/f:xml"],
            );
            if text.contains(&self.name) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        String::new()
    }
}

/// The service's definition, running `executable` with `arguments`, demand-started and as its
/// own virtual account.
fn info(name: &str, executable: &Path, arguments: &[&str]) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from(name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::OnDemand,
        error_control: ServiceErrorControl::Normal,
        executable_path: executable.to_owned(),
        launch_arguments: arguments.iter().map(OsString::from).collect(),
        dependencies: vec![],
        account_name: Some(OsString::from(format!("NT SERVICE\\{name}"))),
        account_password: None,
    }
}

fn read_json(path: &Path) -> serde_json::Value {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{} cannot be read: {error}", path.display()));
    assert_eq!(text.lines().count(), 1, "one JSON line: {text:?}");
    serde_json::from_str(&text).unwrap()
}

/// R1 to R4: the installer's flow, identity then register, as the service's own account.
#[test]
fn identity_and_register_run_once_as_the_service_account() {
    if !enabled() {
        return;
    }
    let server = new_server();
    let stub = honest(&server, |_| {});
    let fixture = Fixture::new(stub.port);
    let dir = fixture.dir.to_str().unwrap().to_owned();
    let identity_out = format!("{dir}\\identity.json");
    let register_out = format!("{dir}\\register.json");
    let code_file = format!("{dir}\\code.txt");
    let server_key = key_id(&server);

    // R1.
    let exit = fixture.run(&[
        "identity",
        "--mode",
        "device",
        "--service",
        "--output",
        &identity_out,
    ]);
    assert_eq!(exit, ServiceExitCode::Win32(0));
    let identity = read_json(Path::new(&identity_out));
    let fingerprint = identity["fingerprint"].as_str().unwrap().to_owned();
    let pem = identity["public_key_pem"].as_str().unwrap().to_owned();
    let key_files: Vec<_> = fs::read_dir(fixture.state().join("identity"))
        .expect("the identity directory")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".dpapi"))
        .collect();
    assert_eq!(key_files.len(), 1, "one DPAPI key file");

    let register = |output: &str| {
        fixture.run(&[
            "register",
            "--mode",
            "device",
            "--server-key",
            &server_key,
            "--code-file",
            &code_file,
            "--service",
            "--output",
            output,
        ])
    };

    // R2: no code file yet.
    assert_eq!(register(&register_out), ServiceExitCode::ServiceSpecific(1));
    let event = fixture.event(1);
    assert!(
        event.contains("ngr-agent register"),
        "no event 1 from {}: {event}",
        fixture.name
    );
    assert!(fs::symlink_metadata(&register_out).is_err());
    let log = fixture.log();
    assert!(
        log.contains("cannot read the file given with --code-file"),
        "the reason is not in the operational log: {log}"
    );

    // R4: the installer deletes the file first; a file left at the path refuses the run.
    let before = fs::read(&identity_out).unwrap();
    let exit = fixture.run(&[
        "identity",
        "--mode",
        "device",
        "--service",
        "--output",
        &identity_out,
    ]);
    assert_eq!(exit, ServiceExitCode::ServiceSpecific(1));
    assert_eq!(fs::read(&identity_out).unwrap(), before);

    // R3.
    let code = RegistrationCode::generate().unwrap();
    fs::write(&code_file, code.as_str()).unwrap();
    assert_eq!(register(&register_out), ServiceExitCode::Win32(0));
    let registered = read_json(Path::new(&register_out));
    assert_eq!(registered["agent_id"], AGENT_ID);
    assert_eq!(registered["agent_key_fingerprint"], fingerprint.as_str());
    let seen = stub.finish().expect("the register run reached the stub");
    assert_eq!(seen.json()["publicKey"], pem.as_str());
}
