//! `ngr-agent` failures that end the run before a worker starts, and which worker build the agent
//! starts (a stand-in that records how it was started). A run against a worker is
//! tested end to end in `crates/j2534-0404-service/tests/ngr_agent_end_to_end.rs`, which also
//! relies on this file: cargo builds the `ngr-agent` binary for a package's integration tests.
//!
//! `run` and `identify` read the installation file first (design 6.7, ADR-494). A debug agent
//! reads the one these tests plant where `NGR_AGENT_INSTALLATION_FILE` points; a release agent
//! ignores the variable and finds none at the fixed system location, so the tests that go on past
//! the file run in debug builds only (`crates/agent/tests/installation.rs` has the release one).

#![cfg_attr(
    not(debug_assertions),
    expect(
        dead_code,
        reason = "the helpers belong to the tests that go on past the installation file, which run in debug builds only"
    )
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use diag_ir::{IR_SCHEMA_VERSION, Op, Program};

#[path = "support/installation_file.rs"]
mod installation_file;

/// The installation file of every test in this file: a user-mode device, planted once per
/// process in a temporary directory of its own, named afresh so that no other process or
/// account shares it. The directory lives as long as the process: a static is never dropped, so it is
/// left behind, as small as one file.
fn installation() -> &'static Path {
    static FILE: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    let (_, path) = FILE.get_or_init(|| {
        let dir = tempfile::Builder::new()
            .prefix("ngr-agent-cli-installation-")
            .tempdir()
            .expect("the installation directory should be created");
        let path = installation_file::write(
            dir.path(),
            &installation_file::text("user", "http://127.0.0.1:1"),
        );
        (dir, path)
    });
    path
}

/// `ngr-agent` for a device installed in user mode.
fn ngr_agent() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ngr-agent"));
    installation_file::point(&mut command, installation());
    command
}

/// A fresh temporary directory, removed however the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("ngr-agent-cli-{name}-{pid}-{nanos}"));
        std::fs::create_dir_all(&path).expect("temporary directory should be writable");
        // The agent refuses an installation file below a directory others may write (design 7.2),
        // which a umask of 0002 makes of a new one.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("temporary directory should be restricted");
        }
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The program a document's procedure is: `code` over one constant, the VIN's DID.
fn program(code: Vec<Op>) -> Program {
    Program {
        schema_version: IR_SCHEMA_VERSION,
        code,
        constants: vec![vec![0xF1, 0x90]],
        sections: Vec::new(),
        source_map: Vec::new(),
        identity: Default::default(),
        preconditions: Default::default(),
        flash: Vec::new(),
        targets: Vec::new(),
        actuator_test: false,
    }
}

/// A variant's document whose procedure is `code`.
fn write_program(dir: &Path, code: Vec<Op>) -> PathBuf {
    let procedure = postcard::to_allocvec(&program(code)).expect("program should serialize");
    write_document(dir, Some(procedure))
}

// Only the debug-only tests read the VIN through a worker.
#[cfg(debug_assertions)]
fn read_vin(dir: &Path) -> PathBuf {
    write_program(
        dir,
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }],
    )
}

/// Asserts a failure with exit status 1, nothing on stdout and `message` on stderr.
fn assert_fails_with(output: &Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(message), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn usage_error_exits_with_2() {
    let output = ngr_agent().output().expect("ngr-agent should run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: ngr-agent run"));
    assert!(output.stdout.is_empty());
}

#[test]
fn the_retired_program_and_link_options_are_usage_errors() {
    for extra in [
        &["--program", "p.json"][..],
        &["--document", "d.dir", "--tx-id", "7E0"],
        &["--document", "d.dir", "--rx-id", "7E8"],
    ] {
        let output = ngr_agent()
            .args(["run", "--vci", "x", "--mode", "user"])
            .args(extra)
            .output()
            .expect("ngr-agent should run");
        assert_eq!(output.status.code(), Some(2), "{extra:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unknown option"), "{stderr}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn a_run_without_a_document_is_a_usage_error() {
    let output = ngr_agent()
        .args(["run", "--vci", "x", "--mode", "user"])
        .output()
        .expect("ngr-agent should run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--document is required"));
    assert!(output.stdout.is_empty());
}

#[cfg(debug_assertions)]
#[test]
fn refused_program_exits_with_1_before_resolving_the_vci() {
    let temp = TempDir::new("refused");
    // SecurityAccess is refused in every build: a standalone agent has no key source (ADR-259).
    let program = write_program(
        &temp.0,
        vec![Op::PushBytes(0), Op::SecurityAccess { level: 1 }],
    );
    let output = ngr_agent()
        .args(["run", "--vci", "none", "--mode", "user", "--document"])
        .arg(program)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(&output, "refused");
}

/// A variant's document with no services, carrying `procedure`. Its protocol is UDS over
/// ISO 15765 at 500 kbit/s on 7E0 / 7E8, so a job that gets as far as the link can open one.
fn write_document(dir: &Path, procedure: Option<Vec<u8>>) -> PathBuf {
    use diag_ir::declaration::{EcuDocumentT, EcuVariantT, ProtocolT, encode_ecu_document};
    let mut variant = EcuVariantT::default();
    variant.id = 1;
    variant.short_name = Some("v".into());
    let mut protocol = ProtocolT::default();
    protocol.short_name = Some("ISO15765".into());
    protocol.application_layer = Some("UDS".into());
    protocol.baud_rate = 500_000;
    protocol.tx_id = 0x7E0;
    protocol.rx_id = 0x7E8;
    variant.protocols = Some(vec![protocol]);
    let mut document = EcuDocumentT::default();
    document.schema_version = IR_SCHEMA_VERSION;
    document.source_format = Some("csv-starlark".into());
    document.source_digest = Some("00".into());
    document.variant = Some(Box::new(variant));
    document.procedure = procedure;
    let path = dir.join("variant.dir");
    std::fs::write(&path, encode_ecu_document(&document)).expect("document should be writable");
    path
}

#[cfg(debug_assertions)]
#[test]
fn a_document_that_cannot_run_exits_with_1_before_resolving_the_vci() {
    let temp = TempDir::new("document");
    let not_a_document = temp.0.join("not.dir");
    std::fs::write(&not_a_document, b"not a document").expect("file should be writable");
    // A field the document does not declare.
    let decodes = Program {
        constants: vec![vec![0x62]],
        ..program(vec![
            Op::PushBytes(0),
            Op::DecodeField {
                service: 1,
                field: 1,
            },
        ])
    };
    let undeclared = write_document(
        &temp.0,
        Some(postcard::to_allocvec(&decodes).expect("program should serialize")),
    );
    let cases = [
        (temp.0.join("missing.dir"), "cannot read"),
        (not_a_document, "not a variant document"),
        (undeclared, "does not declare"),
    ];
    for (path, message) in cases {
        let output = ngr_agent()
            .args(["run", "--vci", "none", "--mode", "user", "--document"])
            .arg(&path)
            .output()
            .expect("ngr-agent should run");
        assert_fails_with(&output, message);
    }
    let without_procedure = TempDir::new("no-procedure");
    let output = ngr_agent()
        .args(["run", "--vci", "none", "--mode", "user", "--document"])
        .arg(write_document(&without_procedure.0, None))
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(&output, "carries no procedure");
}

/// The flash artifact is read and compared with the hash the command line names before a worker
/// starts (ADR-336 item 1); the options come together.
#[cfg(debug_assertions)]
#[test]
fn a_bad_artifact_exits_before_resolving_the_vci() {
    let temp = TempDir::new("artifact");
    let document = write_program(&temp.0, vec![Op::PushBytes(0), Op::Pop]);
    let artifact = temp.0.join("flash.bin");
    std::fs::write(&artifact, b"abc").expect("artifact should be writable");
    let run = |artifact: &Path, sha256: &str| {
        ngr_agent()
            .args(["run", "--vci", "none", "--mode", "user", "--document"])
            .arg(&document)
            .arg("--artifact")
            .arg(artifact)
            .args(["--artifact-sha256", sha256])
            .output()
            .expect("ngr-agent should run")
    };
    // The SHA-256 of "abc" with its first digit changed.
    let wrong = "aa7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_fails_with(&run(&artifact, wrong), "the job names");
    assert_fails_with(&run(&temp.0.join("missing.bin"), wrong), "cannot read");
    // Only one of the two options is a usage error.
    let output = ngr_agent()
        .args(["run", "--vci", "none", "--mode", "user", "--document"])
        .arg(&document)
        .arg("--artifact")
        .arg(&artifact)
        .output()
        .expect("ngr-agent should run");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be given together"));
}

/// `--mode` must be the installed mode (ADR-494): `run` and `identify` for a device installed in
/// user mode refuse `--mode device` with exit 1, before their inputs are read.
#[cfg(debug_assertions)]
#[test]
fn run_and_identify_refuse_a_mode_other_than_the_installed_one() {
    for args in [
        &[
            "run",
            "--vci",
            "none",
            "--mode",
            "device",
            "--document",
            "none.dir",
        ][..],
        &[
            "identify", "--vci", "none", "--mode", "device", "--plan", "none.bin",
        ],
    ] {
        let output = ngr_agent()
            .args(args)
            .output()
            .expect("ngr-agent should run");
        assert_fails_with(
            &output,
            &format!(
                "ngr-agent: {}: --mode device is not the installed mode (user)",
                args[0]
            ),
        );
    }
}

/// `ngr-agent identify`'s usage errors exit with 2 and print nothing on stdout (design 8.8.2).
#[test]
fn identify_usage_errors_exit_with_2() {
    let base = [
        "identify", "--vci", "x", "--mode", "user", "--plan", "p.bin",
    ];
    for args in [
        // The plan, the VCI and the mode are required.
        &["identify", "--vci", "x", "--mode", "user"][..],
        &["identify", "--mode", "user", "--plan", "p.bin"],
        &["identify", "--vci", "x", "--plan", "p.bin"],
    ] {
        let output = ngr_agent()
            .args(args)
            .output()
            .expect("ngr-agent should run");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
    }
    for extra in [
        // One plan; the artifact options are a run's; an unknown option.
        &["--plan", "q.bin"][..],
        &["--artifact", "a.bin"],
        &["--artifact-sha256", "00"],
        &["--bogus", "1"],
    ] {
        let output = ngr_agent()
            .args(base)
            .args(extra)
            .output()
            .expect("ngr-agent should run");
        assert_eq!(output.status.code(), Some(2), "{extra:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("usage: ngr-agent"), "{stderr}");
        assert!(output.stdout.is_empty());
    }
}

/// A plan or a document that cannot be read or is refused ends the run with 1 before the VCI:
/// no log directory, no lock directory and no worker (design 8.8.2). The VCI is not resolvable
/// here, so reaching it would fail with another message.
#[cfg(debug_assertions)]
#[test]
fn identify_refuses_a_bad_plan_before_the_vci() {
    use diag_ir::plan::{IdentificationPlan, PLAN_SCHEMA_VERSION, PlanDefinition, Selection};
    let temp = TempDir::new("identify-refused");
    let logs = temp.0.join("logs");
    let locks = temp.0.join("locks");
    let identify = |plan: &Path, documents: &[&Path]| {
        let mut agent = ngr_agent();
        agent
            .args(["identify", "--vci", "none", "--mode", "user", "--plan"])
            .arg(plan)
            .arg("--comm-log")
            .arg(&logs)
            .arg("--locks")
            .arg(&locks);
        for document in documents {
            agent.arg("--document").arg(document);
        }
        agent.output().expect("ngr-agent should run")
    };

    // A plan that is not there.
    assert_fails_with(&identify(&temp.0.join("missing.bin"), &[]), "cannot read");

    // A file that is not a plan.
    let garbage = temp.0.join("garbage.bin");
    std::fs::write(&garbage, b"not a plan").expect("file should be writable");
    assert_fails_with(&identify(&garbage, &[]), "plan refused");

    // A plan that names a document nobody supplied.
    let plan = IdentificationPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        selection: Selection::EveryEcu,
        candidates: Vec::new(),
        definitions: vec![PlanDefinition {
            id: "ecu".to_owned(),
            documents: vec![[7; 32]],
        }],
    };
    let named = temp.0.join("plan.bin");
    std::fs::write(&named, plan.encode().expect("the plan encodes")).expect("plan file");
    assert_fails_with(&identify(&named, &[]), "was not supplied");

    // A document that is not there.
    assert_fails_with(
        &identify(&named, &[&temp.0.join("missing.dir")]),
        "cannot read",
    );

    assert!(!logs.exists(), "a refused plan creates no log directory");
    assert!(!locks.exists(), "a refused plan takes no lock");
}

// The tests below point the agent at a test registration-definition directory through the
// debug-only NGR_J2534_DEFINITION_DIR override (ADR-282), which replaces the Linux definition
// directory and the Windows registry alike.

/// A definition directory that names `library` as the VCI `test-vci`, or names nothing.
#[cfg(debug_assertions)]
fn write_definitions(dir: &Path, library: Option<&Path>) -> PathBuf {
    let definitions = dir.join("definitions");
    std::fs::create_dir_all(&definitions).expect("definition directory should be writable");
    if let Some(library) = library {
        let library = std::path::absolute(library).expect("library path should be absolute");
        let text = format!(
            "Name = \"test-vci\"\nFunctionLibrary = {:?}\n",
            library.display().to_string()
        );
        std::fs::write(definitions.join("test-vci.toml"), text)
            .expect("definition file should be writable");
    }
    definitions
}

#[cfg(debug_assertions)]
#[test]
fn unknown_vci_exits_with_1() {
    let temp = TempDir::new("unknown-vci");
    let definitions = write_definitions(&temp.0, None);
    let output = ngr_agent()
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--workers")
        .arg(&temp.0)
        .arg("--locks")
        .arg(temp.0.join("locks"))
        .env("NGR_J2534_DEFINITION_DIR", &definitions)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(&output, "cannot resolve the library of VCI \"test-vci\"");
}

#[cfg(debug_assertions)]
#[test]
fn missing_worker_build_exits_with_1() {
    let temp = TempDir::new("no-worker");
    // Any library header does: the agent's own executable stands in for the VCI library.
    let definitions = write_definitions(&temp.0, Some(Path::new(env!("CARGO_BIN_EXE_ngr-agent"))));
    let output = ngr_agent()
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--workers")
        .arg(temp.0.join("empty"))
        .arg("--locks")
        .arg(temp.0.join("locks"))
        .env("NGR_J2534_DEFINITION_DIR", &definitions)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(&output, "no worker bundled for ABI");
}

/// Installs, for the agent's own ABI, a stand-in worker that records the `NGR_J2534_LONG_SIZE`
/// it was started with in `<workers>/long_size` and exits, and runs the agent against a VCI whose
/// definition carries `extra` (the agent's executable stands in for the library). Returns what
/// the stand-in recorded.
#[cfg(all(debug_assertions, unix))]
fn long_size_passed_to_the_worker(name: &str, extra: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new(name);
    let agent = Path::new(env!("CARGO_BIN_EXE_ngr-agent"));
    let definitions = write_definitions(&temp.0, Some(agent));
    let file = definitions.join("test-vci.toml");
    let text = std::fs::read_to_string(&file).expect("definition file should be readable");
    std::fs::write(&file, format!("{text}{extra}")).expect("definition file should be writable");
    let abi = worker_host::abi::detect_file(agent).expect("the agent's header should be readable");
    let workers = temp.0.join("workers");
    let dir = workers.join(abi.name());
    std::fs::create_dir_all(&dir).expect("workers directory should be writable");
    let record = workers.join("long_size");
    let worker = dir.join("j2534-0404-service");
    std::fs::write(
        &worker,
        format!(
            "#!/bin/sh\nprintf '%s' \"${{NGR_J2534_LONG_SIZE-unset}}\" > '{}'\nexit 1\n",
            record.display()
        ),
    )
    .expect("stand-in worker should be writable");
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755))
        .expect("stand-in worker should be executable");
    let output = ngr_agent()
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--workers")
        .arg(&workers)
        .arg("--locks")
        .arg(temp.0.join("locks"))
        .env("NGR_J2534_DEFINITION_DIR", &definitions)
        .output()
        .expect("ngr-agent should run");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    std::fs::read_to_string(&record)
        .unwrap_or_else(|error| panic!("the stand-in worker should have run ({error}): {output:?}"))
}

/// The Linux installation (design 7.3, ADR-552) puts the agent at `<lib>/ngr-agent`, starts it
/// through a symbolic link `<bin>/ngr-agent`, and its workers at `<lib>/workers`: an agent
/// started through the link and given no `--workers` runs the worker beside the binary the link
/// names, not one beside the link.
#[cfg(all(debug_assertions, target_os = "linux"))]
#[test]
fn an_agent_started_through_a_symbolic_link_runs_the_workers_beside_its_binary() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("symlink-workers");
    let built = Path::new(env!("CARGO_BIN_EXE_ngr-agent"));
    let lib = temp.0.join("lib");
    let bin = temp.0.join("bin");
    for dir in [&lib, &bin] {
        std::fs::create_dir(dir).expect("directory should be writable");
    }
    // A hard link where the file system allows one, since the debug agent is large.
    let agent = lib.join("ngr-agent");
    if std::fs::hard_link(built, &agent).is_err() {
        std::fs::copy(built, &agent).expect("the agent should be copied");
    }
    let link = bin.join("ngr-agent");
    std::os::unix::fs::symlink(&agent, &link).expect("the link should be made");

    // A stand-in worker for the agent's own ABI beside each, recording where it ran from.
    let abi = worker_host::abi::detect_file(built).expect("the agent's header should be readable");
    let record = temp.0.join("ran");
    for dir in [&lib, &bin] {
        let workers = dir.join("workers").join(abi.name());
        std::fs::create_dir_all(&workers).expect("workers directory should be writable");
        let worker = workers.join("j2534-0404-service");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\nprintf '%s' \"$0\" > '{}'\nexit 1\n",
                record.display()
            ),
        )
        .expect("stand-in worker should be writable");
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755))
            .expect("stand-in worker should be executable");
    }

    let definitions = write_definitions(&temp.0, Some(built));
    let mut command = Command::new(&link);
    installation_file::point(&mut command, installation());
    let output = command
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--locks")
        .arg(temp.0.join("locks"))
        .arg("--comm-log")
        .arg(temp.0.join("commlog"))
        .env("NGR_J2534_DEFINITION_DIR", &definitions)
        .output()
        .expect("ngr-agent should run through the link");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let ran = std::fs::read_to_string(&record)
        .unwrap_or_else(|error| panic!("no stand-in worker ran ({error}): {output:?}"));
    // The kernel gives the agent its path with every link resolved, the temporary directory's
    // own included.
    let beside_binary = lib
        .join("workers")
        .join(abi.name())
        .join("j2534-0404-service");
    assert_eq!(
        std::fs::canonicalize(&ran).expect("the recorded worker should exist"),
        std::fs::canonicalize(&beside_binary).expect("the stand-in should exist"),
        "the agent ran {ran}, not the worker beside its binary"
    );
}

/// A definition's `LongSize` reaches the worker even where it differs from the ABI's default
/// (7.1.1, 7.1.2). The host's default is 8, so 4 is the non-default width.
#[cfg(all(debug_assertions, unix, target_pointer_width = "64"))]
#[test]
fn the_definition_long_size_reaches_the_worker() {
    assert_eq!(
        long_size_passed_to_the_worker("long-size-4", "LongSize = 4\n"),
        "4"
    );
}

/// Without a `LongSize`, the worker gets the ABI's default.
#[cfg(all(debug_assertions, unix, target_pointer_width = "64"))]
#[test]
fn without_long_size_the_worker_gets_the_abi_default() {
    assert_eq!(long_size_passed_to_the_worker("long-size-default", ""), "8");
}

/// An installation file for a user-mode device in `dir` (made if missing) whose `lock_dir` is
/// `lock_dir`; returns the file's path.
#[cfg(debug_assertions)]
fn installation_with_lock_dir(dir: &Path, lock_dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).expect("installation directory should be writable");
    installation_file::write(
        dir,
        &installation_file::text_with_lock_dir("user", "http://127.0.0.1:1", lock_dir),
    )
}

/// `ngr-agent run` takes the per-VCI lock before it resolves the VCI, and waits while another
/// job holds it (ADR-257).
#[cfg(debug_assertions)]
#[test]
fn a_run_waits_for_the_vci_lock() {
    run_waits_for_the_vci_lock("vci-lock", false);
}

/// Without `--locks`, the run takes the VCI lock in the installation file's `lock_dir`, where
/// another job holds it (ADR-532).
#[cfg(debug_assertions)]
#[test]
fn a_run_waits_for_the_vci_lock_in_the_installed_lock_dir() {
    run_waits_for_the_vci_lock("vci-lock-installed", true);
}

/// A run whose installation file names a `lock_dir` that is not there ends with 1 before any
/// lock is taken, and the agent does not make the directory (ADR-532).
#[cfg(debug_assertions)]
#[test]
fn a_run_refuses_an_installed_lock_dir_that_is_missing() {
    let temp = TempDir::new("lock-dir-missing");
    let missing = temp.0.join("locks");
    let file = installation_with_lock_dir(&temp.0.join("install"), &missing);
    let mut agent = ngr_agent();
    installation_file::point(&mut agent, &file);
    let output = agent
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--workers")
        .arg(&temp.0)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(
        &output,
        "the installation file's lock_dir is not an existing directory; the installer creates it",
    );
    assert!(!missing.exists(), "the agent must not make the directory");
}

/// A run whose installation file names a `lock_dir` under a directory every user can write ends
/// with 1 before any lock is taken (ADR-535). The message is fixed: it names no path from the
/// installation file, which goes only to the operational log's `external` field.
#[cfg(all(debug_assertions, unix))]
#[test]
fn a_run_refuses_an_installed_lock_dir_a_regular_user_can_replace() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("lock-dir-untrusted");
    let outer = temp.0.join("open-to-everyone");
    let locks = outer.join("locks");
    std::fs::create_dir_all(&locks).expect("lock directory");
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o777)).expect("chmod");
    let file = installation_with_lock_dir(&temp.0.join("install"), &locks);
    let mut agent = ngr_agent();
    installation_file::point(&mut agent, &file);
    let output = agent
        .args(["run", "--vci", "test-vci", "--mode", "user", "--document"])
        .arg(read_vin(&temp.0))
        .arg("--workers")
        .arg(&temp.0)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(
        &output,
        "the installation file's lock_dir is not owned by the system, or it or a directory above it \
         can be changed by a regular user",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("open-to-everyone"), "{stderr}");
}

/// An identification whose installation file names a `lock_dir` that is not there ends with 1
/// before any lock is taken, and the agent does not make the directory (ADR-532).
#[cfg(debug_assertions)]
#[test]
fn identify_refuses_an_installed_lock_dir_that_is_missing() {
    use diag_ir::plan::{IdentificationPlan, PLAN_SCHEMA_VERSION, Selection};
    let temp = TempDir::new("identify-lock-dir-missing");
    let missing = temp.0.join("locks");
    let file = installation_with_lock_dir(&temp.0.join("install"), &missing);
    let plan = IdentificationPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        selection: Selection::EveryEcu,
        candidates: Vec::new(),
        definitions: Vec::new(),
    };
    let plan_file = temp.0.join("plan.bin");
    std::fs::write(&plan_file, plan.encode().expect("the plan encodes")).expect("plan file");
    let mut agent = ngr_agent();
    installation_file::point(&mut agent, &file);
    let output = agent
        .args(["identify", "--vci", "test-vci", "--mode", "user", "--plan"])
        .arg(&plan_file)
        .arg("--workers")
        .arg(&temp.0)
        .output()
        .expect("ngr-agent should run");
    assert_fails_with(
        &output,
        "the installation file's lock_dir is not an existing directory; the installer creates it",
    );
    assert!(!missing.exists(), "the agent must not make the directory");
}

/// Runs `ngr-agent run` against a lock another job holds, with its locks in the directory
/// `--locks` names, or in the installation file's `lock_dir` when `installed`, and checks that it
/// waits for the lock and goes on once it is free.
#[cfg(debug_assertions)]
fn run_waits_for_the_vci_lock(name: &str, installed: bool) {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use agent::guards::{GuardSetup, JobGuards};

    let temp = TempDir::new(name);
    let definitions = write_definitions(&temp.0, None);
    let program = read_vin(&temp.0);
    let locks = temp.0.join("locks");
    let installation = installed.then(|| {
        installation_file::make_installer_dir(&locks);
        installation_with_lock_dir(&temp.0.join("install"), &locks)
    });
    let spawn = |vci: &str| {
        let mut agent = ngr_agent();
        if let Some(file) = &installation {
            installation_file::point(&mut agent, file);
        }
        agent
            .args(["run", "--vci", vci, "--mode", "user", "--document"])
            .arg(&program)
            .arg("--workers")
            .arg(&temp.0);
        if !installed {
            agent.arg("--locks").arg(&locks);
        }
        agent
            .env("NGR_J2534_DEFINITION_DIR", &definitions)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("ngr-agent should start")
    };
    let held = JobGuards::take_vci_only(
        &GuardSetup {
            dir: locks.clone(),
            vci: "test-vci".to_owned(),
        },
        Duration::from_millis(1),
        &AtomicBool::new(false),
    )
    .expect("the test takes the VCI lock");
    // The one file in the directory so far is the lock the test holds.
    #[cfg(target_os = "linux")]
    let lock_file = only_entry(&locks);
    let mut child = spawn("test-vci");
    #[cfg(target_os = "linux")]
    wait_for_open_file(&mut child, &lock_file);
    // A run on another VCI, started later, goes through everything the first run would if it
    // did not wait: once it has ended, the first had the time to end too, however slow the
    // machine is.
    let other = output_within(spawn("other-vci"), "the run on another VCI");
    assert_fails_with(&other, "cannot resolve the library of VCI \"other-vci\"");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().expect("the run's status").is_none(),
        "the run waits for the VCI lock"
    );
    drop(held);
    // With the lock free, the run goes on and fails at the VCI, which no definition names.
    let output = output_within(child, "the run after the lock was released");
    assert_fails_with(&output, "cannot resolve the library of VCI \"test-vci\"");
}

/// The output of `child` once it has ended. A child that does not end in a minute is killed and
/// the test panics, naming it as `what`.
#[cfg(debug_assertions)]
fn output_within(mut child: std::process::Child, what: &str) -> Output {
    let started = std::time::Instant::now();
    while child.try_wait().expect("the run's status").is_none() {
        if started.elapsed() >= std::time::Duration::from_secs(60) {
            child.kill().expect("the run should be killed");
            let output = child.wait_with_output().expect("ngr-agent should end");
            panic!("{what} did not end within 60 s: {output:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child.wait_with_output().expect("ngr-agent should end")
}

/// The path, links resolved, of the one entry of `dir`.
#[cfg(all(debug_assertions, target_os = "linux"))]
fn only_entry(dir: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the directory should be readable")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    std::fs::canonicalize(&entries[0]).expect("the entry should resolve")
}

/// Waits until `child` has `file` open, which for a lock file means it has reached that lock.
/// Panics if the child ends first.
#[cfg(all(debug_assertions, target_os = "linux"))]
fn wait_for_open_file(child: &mut std::process::Child, file: &Path) {
    let descriptors = PathBuf::from(format!("/proc/{}/fd", child.id()));
    let started = std::time::Instant::now();
    loop {
        // A descriptor, or the whole directory, may go away while it is read.
        let open = std::fs::read_dir(&descriptors).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target == file))
        });
        if open {
            return;
        }
        let status = child.try_wait().expect("the run's status");
        assert!(
            status.is_none(),
            "the run ended without waiting at {file:?}: {status:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "the run did not open {file:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A writing `ngr-agent run` also takes the device's reprogramming slot before it resolves the
/// VCI, so it waits while a job on another VCI holds the slot (ADR-257).
#[cfg(debug_assertions)]
#[test]
fn a_writing_run_waits_for_the_reprogramming_slot() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use agent::guards::{GuardSetup, JobGuards};

    let temp = TempDir::new("slot");
    let definitions = write_definitions(&temp.0, None);
    let locks = temp.0.join("locks");
    let held = JobGuards::take(
        &GuardSetup {
            dir: locks.clone(),
            vci: "other-vci".to_owned(),
        },
        Duration::from_millis(1),
        &AtomicBool::new(false),
    )
    .expect("the test takes the slot on another VCI");
    // WriteDataByIdentifier is outside the read-only policy.
    let writing = write_program(
        &temp.0,
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x2E }],
    );
    // A directory of its own: both documents have the same file name.
    let read_dir = temp.0.join("read");
    std::fs::create_dir_all(&read_dir).expect("program directory should be writable");
    let reading = read_vin(&read_dir);
    let spawn = |vci: &str, program: &Path| {
        ngr_agent()
            .args(["run", "--vci", vci, "--mode", "user", "--document"])
            .arg(program)
            .arg("--workers")
            .arg(&temp.0)
            .arg("--locks")
            .arg(&locks)
            .env("NGR_J2534_DEFINITION_DIR", &definitions)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("ngr-agent should start")
    };
    #[cfg(target_os = "linux")]
    let slot_file = std::fs::canonicalize(locks.join("reprogramming.lock"))
        .expect("the held slot's lock file should resolve");
    let mut child = spawn("test-vci", &writing);
    #[cfg(target_os = "linux")]
    wait_for_open_file(&mut child, &slot_file);
    // A run that only reads takes no slot, so it goes on to its end. Started later, it goes
    // through everything the writing run would if that did not wait: once it has ended, the
    // writing run had the time to end too, however slow the machine is.
    let reader = output_within(
        spawn("third-vci", &reading),
        "the reading run on another VCI",
    );
    assert_fails_with(&reader, "cannot resolve the library of VCI \"third-vci\"");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().expect("the run's status").is_none(),
        "the run waits for the reprogramming slot"
    );
    drop(held);
    // With the slot free, the run goes on and fails at the VCI, which no definition names.
    let output = output_within(child, "the run after the slot was released");
    assert_fails_with(&output, "cannot resolve the library of VCI \"test-vci\"");
}
