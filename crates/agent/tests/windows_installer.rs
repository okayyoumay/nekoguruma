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
//! - I1: `-Install` ends with 0 and prints the key's JSON line; the service runs `connect
//!   --mode device --service` as `NT SERVICE\ngr-agent`, starts on demand, has the pre-shutdown
//!   timeout and no recovery action. The one-shot `identity` read the installed `agent.toml`, so
//!   the installer's ACLs pass the agent's writability check.
//! - I2: a second `-Install` is refused.
//! - I3: `-Register` with an empty code file fails, and the service runs `connect` again, on
//!   demand and stopped.
//! - I4: `-Register` ends with 0 and prints the registration's JSON line for the stub's agent and
//!   I1's key; the service then runs `connect`, starts automatically and restarts 10 seconds
//!   after a failure, a non-crash failure included.
//! - I5: `-Uninstall` removes the service and the binary and keeps `agent.toml`; a new
//!   `-Install` prints the same key, since the account and its profile are the same.
//! - I6: `-Uninstall -Purge` also removes `agent.toml` and the account's state.

#![cfg(windows)]

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use shared_crypto::registration::RegistrationCode;

#[path = "support/installation_file.rs"]
mod installation_file;
#[path = "support/registration_stub.rs"]
mod registration_stub;
#[path = "support/windows_service.rs"]
mod windows_service_support;

use registration_stub::{AGENT_ID, honest, key_id, new_server};
use windows_service_support::{enabled, run};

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

fn service_exists() -> bool {
    run("sc.exe", &["query", SERVICE]).0 == Some(0)
}

fn query(arguments: &[&str]) -> String {
    let (code, text) = run(arguments[0], &arguments[1..]);
    assert_eq!(code, Some(0), "{arguments:?}: {text}");
    text
}

/// Purges whatever the test installed when it ends, also after a failed assertion.
struct Purge;

impl Drop for Purge {
    fn drop(&mut self) {
        installer(&["-Uninstall", "-Purge"]);
    }
}

#[test]
fn the_installer_installs_registers_and_uninstalls_the_device_service() {
    if !enabled() {
        return;
    }
    assert!(
        !service_exists()
            && !program_dir().exists()
            && !installed_file().exists()
            && !state_dir().exists(),
        "an ngr-agent installation exists on this machine; the test does not replace it"
    );
    let _purge = Purge;
    let server = new_server();
    let stub = honest(&server, |_| {});
    let work = tempfile::tempdir().unwrap();
    let toml = work.path().join("agent.toml");
    fs::write(
        &toml,
        installation_file::text("device", &format!("http://127.0.0.1:{}", stub.port)),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_ngr-agent");
    let install = || {
        installer(&[
            "-Install",
            "-AgentBinary",
            binary,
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

    // I2.
    let (code, _) = install();
    assert_ne!(code, Some(0));
    assert!(service_exists());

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

    // I5.
    let (code, _) = installer(&["-Uninstall"]);
    assert_eq!(code, Some(0));
    assert!(!service_exists());
    assert!(!program_dir().exists());
    assert!(installed_file().exists());
    let (code, text) = install();
    assert_eq!(code, Some(0));
    assert_eq!(last_json(&text)["fingerprint"], fingerprint.as_str());

    // I6.
    let (code, _) = installer(&["-Uninstall", "-Purge"]);
    assert_eq!(code, Some(0));
    assert!(!service_exists());
    assert!(!installed_file().exists());
    assert!(!state_dir().exists());
}
