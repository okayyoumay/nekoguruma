//! `ngr-agent connect --service` under the Windows service control manager (design 6.5): the
//! status the service ends with, the event log record of a non-zero exit status, and the stop.
//!
//! The tests run only when `NGR_TEST_WINDOWS_SERVICE_ACCOUNT=1` (the gate of
//! `windows_service_account.rs`), and then a failure to create or start the service fails the
//! test rather than skipping it. They need an elevated account: each creates and deletes a
//! service that runs the debug agent as `NT SERVICE\<name>`, with the installation file, the key
//! store, the state directory and the profile directory (so the operational log) in a directory
//! of its own that only that account and the administrators may use. Each prints what it found,
//! the service's status, its operational log and its event, always.
//!
//! - S1: `connect --service --mode bogus` starts (the manager does not give up on it), stops with
//!   no error and leaves event 2.
//! - S2: no registration record: stops with no error and leaves event 1.
//! - S3: the connection lock is held: stops with the service-specific code 3 and leaves event 3.
//! - S4: a registered agent whose server does not answer runs; a second `connect` finds the lock
//!   held (exit 3); the manager's stop ends the service with no error within 30 seconds, after
//!   which a second `connect` no longer finds it held.

#![cfg(windows)]

use std::ffi::OsString;
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent::registration::record::{RECORD_FILE, Record};
use shared_crypto::{Signer, SigningKey};
use windows_service::service::{
    Service, ServiceAccess, ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType,
    ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

#[path = "support/installation_file.rs"]
mod installation_file;
#[path = "support/windows_service.rs"]
mod windows_service_support;

use windows_service_support::{Cleanup, admin_only_dir, enabled, print_tree, run, secure_dir};

const AGENT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
const STOP_WAIT: Duration = Duration::from_secs(30);
const START_WAIT: Duration = Duration::from_secs(60);

/// One service, its directory and its manager handle.
struct Fixture {
    name: String,
    dir: PathBuf,
    state: PathBuf,
    local: PathBuf,
    installation: PathBuf,
    service: Service,
    _cleanup: Cleanup,
}

impl Fixture {
    /// Creates the directory, the installation file for a server at `port`, the service with the
    /// command line `arguments` after the program, and its environment.
    fn new(tag: &str, port: u16, arguments: &[&str]) -> Fixture {
        let name = format!("ngr-connect-{tag}-{}", std::process::id());
        let account = format!("NT SERVICE\\{name}");
        // A directory with no space in its path, so the command line needs no quoting.
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        let dir = PathBuf::from(format!("{drive}\\{name}"));
        fs::create_dir_all(&dir).unwrap();
        let own = PathBuf::from(format!("{drive}\\{name}-test"));
        fs::create_dir_all(&own).unwrap();
        let cleanup = Cleanup {
            service: name.clone(),
            dirs: vec![dir.clone(), own.clone()],
        };
        let executable = dir.join(windows_service_support::AGENT_COPY);
        fs::copy(env!("CARGO_BIN_EXE_ngr-agent"), &executable).unwrap();
        // The worker directory the session looks for beside the executable.
        fs::create_dir(dir.join("workers")).unwrap();
        let (state, local) = (dir.join("state"), dir.join("local"));
        fs::create_dir(&state).unwrap();
        fs::create_dir(&local).unwrap();
        let installation = dir.join("agent.toml");
        fs::write(
            &installation,
            installation_file::text("device", &format!("http://127.0.0.1:{port}")),
        )
        .unwrap();

        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .expect("the service manager cannot be opened");
        let info = ServiceInfo {
            name: OsString::from(&name),
            display_name: OsString::from(&name),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::OnDemand,
            error_control: ServiceErrorControl::Normal,
            executable_path: executable,
            launch_arguments: arguments.iter().map(OsString::from).collect(),
            dependencies: vec![],
            account_name: Some(OsString::from(&account)),
            account_password: None,
        };
        let service = manager
            .create_service(
                &info,
                ServiceAccess::START
                    | ServiceAccess::STOP
                    | ServiceAccess::QUERY_STATUS
                    | ServiceAccess::DELETE,
            )
            .expect("the service cannot be created");
        // The account exists once the service does: only now can the directory be handed to it,
        // and files made before (the installation file included) take the administrators as owner.
        secure_dir(&dir, &account);
        // The test account's own commands read a copy of the installation file in a directory
        // beside the service's, which only SYSTEM and the administrators can change: the agent
        // refuses an installation file that another account can write, or any of whose
        // directories it can, and for the test account the service's account is one.
        admin_only_dir(&own);
        fs::copy(&installation, own.join("agent.toml")).unwrap();
        admin_only_dir(&own);
        let fixture = Fixture {
            name,
            dir,
            state,
            local,
            installation,
            service,
            _cleanup: cleanup,
        };
        fixture.set_environment();
        fixture
    }

    /// The variables of the service's process, as its `Environment` registry value.
    fn variables(&self) -> [(&'static str, PathBuf); 3] {
        [
            (installation_file::VAR, self.installation.clone()),
            ("NGR_AGENT_STATE_DIR", self.state.clone()),
            ("LOCALAPPDATA", self.local.clone()),
        ]
    }

    fn set_environment(&self) {
        let mut data = vec!["NGR_AGENT_KEY_STORE=file".to_owned()];
        data.extend(
            self.variables()
                .map(|(name, value)| format!("{name}={}", value.display())),
        );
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

    /// `ngr-agent` as the account running the test, with the service's environment except for the
    /// installation file and the profile directory, which are the test account's own, in the
    /// directory beside the service's (see [`Fixture::new`]): its log directory must not take the service's.
    fn agent(&self) -> Command {
        let mut command = Command::new(self.dir.join(windows_service_support::AGENT_COPY));
        command
            .env("NGR_AGENT_KEY_STORE", "file")
            .stdin(Stdio::null());
        for (name, value) in self.variables() {
            command.env(name, value);
        }
        let own = PathBuf::from(format!("{}-test", self.dir.display()));
        command
            .env(installation_file::VAR, own.join("agent.toml"))
            .env("LOCALAPPDATA", own.join("local"));
        command
    }

    /// Starts the service; a failure to start (1053, for one) fails the test.
    fn start(&self) {
        self.service
            .start::<&str>(&[])
            .unwrap_or_else(|error| panic!("the service did not start: {error}"));
    }

    fn status(&self) -> ServiceStatus {
        self.service.query_status().expect("the status")
    }

    /// Waits until the service is stopped and gives its exit code.
    fn wait_stopped(&self, limit: Duration) -> ServiceExitCode {
        let deadline = Instant::now() + limit;
        loop {
            let status = self.status();
            if status.current_state == ServiceState::Stopped {
                return status.exit_code;
            }
            assert!(
                Instant::now() < deadline,
                "the service did not stop within {limit:?}: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The service's operational log files, as one text.
    fn log_text(&self) -> String {
        let logs = self.local.join("nekoguruma").join("logs");
        let mut text = String::new();
        for entry in fs::read_dir(logs).into_iter().flatten().flatten() {
            if let Ok(bytes) = fs::read(entry.path()) {
                text.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        text
    }

    /// Waits for `word` in the operational log; false when it did not come in time.
    fn wait_for_log(&self, word: &str) -> bool {
        let deadline = Instant::now() + START_WAIT;
        while !self.log_text().contains(word) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        true
    }

    /// The Application event of this service with `id`, as text; empty when there is none.
    fn event(&self, id: u32) -> String {
        let query = format!(
            "*[System[Provider[@Name='{}'] and (EventID={id})]]",
            self.name
        );
        let query_arg = format!("/q:{query}");
        for _ in 0..25 {
            let (_, text) = run(
                "wevtutil.exe",
                &["qe", "Application", &query_arg, "/c:1", "/f:text"],
            );
            if text.contains(&self.name) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        String::new()
    }

    /// The Application events of this service with the IDs 1 to 4, as text, in one query.
    fn events(&self) -> String {
        let query = format!(
            "/q:*[System[Provider[@Name='{}'] and (EventID=1 or EventID=2 or EventID=3 or EventID=4)]]",
            self.name
        );
        run(
            "wevtutil.exe",
            &["qe", "Application", &query, "/c:10", "/f:text"],
        )
        .1
    }

    /// Waits until the service is running; a service that is still starting is not enough.
    fn wait_running(&self) {
        let deadline = Instant::now() + START_WAIT;
        loop {
            let status = self.status();
            if status.current_state == ServiceState::Running {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the service is not running after {START_WAIT:?}: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Prints what the run left: the status, the log, the directory and the events.
    fn print_facts(&self, label: &str) {
        println!("--- {label}: status {:?}", self.status());
        println!("--- {label}: {}", self.dir.display());
        print_tree(&self.dir, false);
        println!("--- {label}: events\n{}", self.events().trim());
    }
}

/// A service whose command ends by itself stops with `expected`, and leaves the event `event`.
fn ends_by_itself(fixture: &Fixture, expected: ServiceExitCode, event: u32) {
    fixture.start();
    let exit = fixture.wait_stopped(START_WAIT);
    fixture.print_facts("after the run");
    assert_eq!(exit, expected);
    let text = fixture.event(event);
    assert!(
        text.contains(&fixture.name),
        "no event {event} from {}",
        fixture.name
    );
}

/// S1, rows 1 and 11: a usage error found in the service's own thread.
#[test]
fn a_usage_error_ends_the_service_with_no_error_and_event_2() {
    if !enabled() {
        return;
    }
    let fixture = Fixture::new("usage", 1, &["connect", "--service", "--mode", "bogus"]);
    ends_by_itself(&fixture, ServiceExitCode::Win32(0), 2);
}

/// S2, row 12: an agent that is not registered.
#[test]
fn an_unregistered_agent_ends_the_service_with_no_error_and_event_1() {
    if !enabled() {
        return;
    }
    let fixture = Fixture::new("noreg", 1, &["connect", "--service", "--mode", "device"]);
    ends_by_itself(&fixture, ServiceExitCode::Win32(0), 1);
}

/// S3, row 13: another session holds the connection lock, which the recovery actions restart on.
#[test]
fn a_held_lock_ends_the_service_with_the_restart_code_and_event_3() {
    if !enabled() {
        return;
    }
    let fixture = Fixture::new("lock", 1, &["connect", "--service", "--mode", "device"]);
    let control = fixture.state.join("control");
    fs::create_dir(&control).unwrap();
    let holder = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(control.join(agent::control::LOCK_FILE))
        .unwrap();
    holder.try_lock().expect("the test takes the lock");
    ends_by_itself(&fixture, ServiceExitCode::ServiceSpecific(3), 3);
    drop(holder);
}

/// The agent's key fingerprint, creating the key with `ngr-agent identity`.
fn fingerprint(fixture: &Fixture) -> String {
    let output = fixture
        .agent()
        .args(["identity", "--mode", "device"])
        .output()
        .expect("ngr-agent identity");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["fingerprint"].as_str().unwrap().to_owned()
}

/// Plants the registration record of the key `fingerprint` for a server at `port`.
fn plant_record(fixture: &Fixture, fingerprint: &str, port: u16) {
    let instruction = SigningKey::generate().unwrap().public_key();
    let record = Record {
        agent_id: AGENT_ID.to_owned(),
        owner_id: "7b1d0c2e-4a5f-4c6d-9e8f-0a1b2c3d4e5f".to_owned(),
        preset: "personal".to_owned(),
        allow_remote: false,
        server_origin: format!("http://127.0.0.1:{port}"),
        instruction_key_pem: instruction.to_spki_pem(),
        instruction_key_id: instruction.fingerprint_hex(),
        agent_key_fingerprint: fingerprint.to_owned(),
        approval_port: None,
    };
    let dir = fixture.state.join("registration");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
}

/// What a second `connect` of the account running the test did within `wait`: its exit code, or
/// none when it was still running (and is then killed).
fn second_connect(fixture: &Fixture, wait: Duration) -> Option<i32> {
    let mut child = fixture
        .agent()
        .args(["connect", "--mode", "device"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a second connect");
    let deadline = Instant::now() + wait;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                use std::io::Read;
                let _ = pipe.read_to_string(&mut stderr);
            }
            println!("--- second connect: {status:?}\n{}", stderr.trim());
            return status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            println!("--- second connect: still running after {wait:?}");
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// S4, rows 6 and 14: a running service holds the session's lock, and the manager's stop ends it
/// with no error and releases the lock.
#[test]
fn the_managers_stop_ends_a_running_session_and_frees_the_lock() {
    if !enabled() {
        return;
    }
    // A server that never answers: the session starts and keeps trying.
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = silent.local_addr().unwrap().port();
    let fixture = Fixture::new("run", port, &["connect", "--service", "--mode", "device"]);
    let fingerprint = fingerprint(&fixture);
    plant_record(&fixture, &fingerprint, port);

    fixture.start();
    fixture.wait_running();
    let started = fixture.wait_for_log("session started");
    let held = started.then(|| second_connect(&fixture, Duration::from_secs(30)));
    fixture.print_facts("while running");
    println!("--- log\n{}", fixture.log_text());
    assert!(started, "the service's session did not start");
    assert_eq!(held, Some(Some(3)), "a second connect finds the lock held");

    let requested = Instant::now();
    fixture.service.stop().expect("the stop request");
    let exit = fixture.wait_stopped(STOP_WAIT);
    println!("--- stopped after {:?}", requested.elapsed());
    fixture.print_facts("after the stop");
    assert_eq!(exit, ServiceExitCode::Win32(0));
    assert_ne!(
        second_connect(&fixture, Duration::from_secs(5)),
        Some(3),
        "the lock is released"
    );
    drop(silent);
}
