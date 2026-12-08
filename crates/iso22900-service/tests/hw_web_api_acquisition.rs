// The agent's session reads its state directory and key store from the debug-only overrides
// (ADR-460), so the check runs in debug builds.
#![cfg(debug_assertions)]
//! `hw_web_api_acquisition` (design 13.5, ADR-514, ADR-515): on the T1 or T2 profile
//! `NGR_HW_PROFILE` names, the stand-in ECU or a bench ECU on a D-PDU API VCI (on T1 the operator
//! has started `ngr-stand-in-ecu` on the VCI's bus first), an acquisition created through the Web
//! API of a local-profile server runs through the agent's session on the harness's guarded client,
//! through `iso22900-service` and the vendor's library, and its result is stored. The profile's
//! definition (`[read]`) gives the variants and the read procedure; the check refuses a read
//! procedure that writes before it sends anything, and the guard refuses any state-changing request
//! on T2.
//!
//! The test is ignored: it needs the attached hardware, a hardware profile, the vendor's
//! installation (the root description file, design 7.1) and the check host's server binaries
//! (design 13.5 "Device requirements"), and CI never runs it. It does not use the debug-only
//! `NGR_PDU_API_ROOT_FILE` override, which would replace the OS lookup of the vendor's library
//! (ADR-282): it fails if that variable is set.
//!
//! What it runs:
//! - the worker under `NGR_HW_WORKERS` (design 7.3), or else this workspace's host-ABI build;
//! - `ngr-server` from `NGR_HW_SERVER_BIN` and `ngr-agent` from `NGR_HW_AGENT_BIN`, or else this
//!   workspace's builds, which Cargo is asked for;
//! - PostgreSQL from `NGR_TEST_PG_BIN` (or `PATH`, ADR-458) and the pinned RustFS from
//!   `NGR_TEST_RUSTFS_BIN`.
//!
//! The part of the check that needs no hardware runs in CI (`tests/web_api_acquisition_check.rs`).
//! `crates/j2534-0404-service/tests/hw_web_api_acquisition.rs` is the same check on a J2534 VCI.

use std::path::{Path, PathBuf};

use agent::comm_log::VciFacts;
use agent::launch::Api as AgentApi;
use ngr_hw_checks::checks::t2_t3_read::{CheckError, convert};
use ngr_hw_checks::checks::web_api_acquisition::{Binaries, agent_environment, run};
use ngr_hw_checks::guard::{GuardedClient, HandleOptions};
use ngr_hw_checks::open::open_device;
use ngr_hw_checks::profile::{Api, Setup};
use ngr_hw_checks::report::{Masker, Outcome, RunGuard};
use ngr_hw_checks::{WEB_API_ACQUISITION_CHECK, begin};
use ngr_server_harness::server::rustfs_bin;
use worker_host::abi::detect_file;
use worker_host::service::{LaunchOptions, OperatingMode, WorkerLayout};

#[path = "../../agent/tests/support/cargo_artifact.rs"]
mod cargo_artifact;

/// The worker directory: `NGR_HW_WORKERS`, else this workspace's host-ABI worker installed under
/// `temp`.
fn workers(temp: &Path) -> WorkerLayout {
    if let Some(root) = std::env::var_os("NGR_HW_WORKERS") {
        return WorkerLayout {
            root: PathBuf::from(root),
        };
    }
    let service = Path::new(env!("CARGO_BIN_EXE_iso22900-service"));
    let abi = detect_file(&std::env::current_exe().expect("test executable"))
        .expect("the test executable has a known ABI");
    let dir = temp.join("workers").join(abi.name());
    std::fs::create_dir_all(&dir).expect("workers directory should be writable");
    let target = dir.join(service.file_name().expect("service binary has a file name"));
    if std::fs::hard_link(service, &target).is_err() {
        std::fs::copy(service, &target).expect("service binary should be copyable");
    }
    WorkerLayout {
        root: temp.join("workers"),
    }
}

/// The program `var` names, or else `fallback`'s.
fn binary(var: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    std::env::var_os(var).map_or_else(fallback, PathBuf::from)
}

/// Records `outcome` with `why` and fails the test.
fn stop(guard: &mut RunGuard, outcome: Outcome, why: &str) -> ! {
    guard.finish(outcome, why);
    panic!("{why}");
}

/// A check that refused to start is recorded as refused, one that ran and failed as failed.
fn error_outcome(error: &CheckError) -> Outcome {
    match error {
        CheckError::Refused(_) => Outcome::Refused,
        _ => Outcome::Failed,
    }
}

#[test]
#[ignore = "real-hardware check, design 13.5: run with `cargo nextest run --profile hardware --run-ignored=only`"]
#[expect(
    unsafe_code,
    reason = "`std::env::set_var` is unsafe (edition 2024) and has no safe form (ADR-502)"
)]
fn hw_web_api_acquisition() {
    // Declared before the run guard, so it is dropped after the guard's teardown: the worker
    // (installed in it) is stopped by then. It is created after `begin`, which comes first.
    let temp: tempfile::TempDir;
    let (profile, mut guard) = begin(&WEB_API_ACQUISITION_CHECK);
    temp = match tempfile::tempdir() {
        Ok(temp) => temp,
        Err(error) => stop(
            &mut guard,
            Outcome::Failed,
            &format!("the temporary directory: {error}"),
        ),
    };
    if std::env::var_os("NGR_PDU_API_ROOT_FILE").is_some() {
        stop(
            &mut guard,
            Outcome::Refused,
            "NGR_PDU_API_ROOT_FILE replaces the OS lookup of the vendor's library (design \
             7.1, ADR-282); unset it for a hardware run",
        );
    }
    let Setup::Link { vci, .. } = &profile.setup else {
        stop(&mut guard, Outcome::Refused, "the profile has no link");
    };
    if vci.api != Api::Iso22900 {
        stop(
            &mut guard,
            Outcome::Refused,
            "the profile's VCI is a J2534 one; this test drives a D-PDU API VCI",
        );
    }
    let Some(read) = profile.read.clone() else {
        stop(
            &mut guard,
            Outcome::Refused,
            "the profile names no definition to read (`[read]`)",
        );
    };
    // Converted before any device opens, so a definition that does not convert sends nothing.
    let documents = match convert(&read) {
        Ok(documents) => documents,
        Err(error) => stop(&mut guard, error_outcome(&error), &error.to_string()),
    };
    // Found or built before the agent's variables change `HOME`, which Cargo reads.
    let binaries = Binaries {
        server: binary("NGR_HW_SERVER_BIN", || {
            cargo_artifact::build_artifact_isolated(
                "server",
                cargo_artifact::Artifact::Bin("ngr-server"),
            )
        }),
        object_server: rustfs_bin(),
        agent: binary("NGR_HW_AGENT_BIN", || {
            cargo_artifact::build_artifact("agent", cargo_artifact::Artifact::Bin("ngr-agent"))
        }),
    };
    let work = temp.path().join("work");
    if let Err(error) = std::fs::create_dir_all(&work) {
        stop(
            &mut guard,
            Outcome::Failed,
            &format!("the check's directory: {error}"),
        );
    }
    // SAFETY: this test binary runs this test alone, and no thread of it has started yet (the
    // runtime is built below), so nothing reads the environment concurrently.
    unsafe {
        for (name, value) in agent_environment(&work) {
            std::env::set_var(name, value);
        }
    }
    let masker = Masker::for_profile(&profile);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => stop(
            &mut guard,
            Outcome::Failed,
            &format!("the runtime: {error}"),
        ),
    };
    let result = runtime.block_on(async {
        let device = match open_device(
            vci,
            &workers(temp.path()),
            OperatingMode::User,
            &LaunchOptions::default(),
        )
        .await
        {
            Ok(device) => device,
            Err(error) => {
                // Without NGR_HW_WORKERS only the build for the host's ABI is installed, and a
                // library of another ABI (a 32-bit DLL on Windows) needs its own worker.
                let why = format!(
                    "the profile's device {:?} did not open: {error}. If no worker is installed \
                     for the library's ABI, set NGR_HW_WORKERS to a worker directory that holds \
                     every ABI's build (design 7.3)",
                    vci.library
                );
                stop(&mut guard, Outcome::Failed, &masker.text(&why));
            }
        };
        // The client takes the device, so it goes into the report first (design 13.5 "Reports").
        guard
            .report()
            .add_device(vci, device.abi(), device.module(), device.version());
        let facts = VciFacts {
            api: AgentApi::Dpdu,
            long_size: device.long_size(),
        };
        let client = match GuardedClient::open(
            &profile,
            vci,
            device,
            HandleOptions::default(),
            &guard,
        )
        .await
        {
            Ok(client) => client,
            Err(error) => {
                let why = masker.text(&format!(
                    "the profile's device {:?} could not be held: {error}",
                    vci.library
                ));
                stop(&mut guard, Outcome::Failed, &why);
            }
        };
        let result = run(&client, facts, &documents, &vci.library, &binaries, &work).await;
        drop(client);
        result
    });
    drop(runtime);
    match result {
        Ok(outcome) => guard.finish(
            Outcome::Passed,
            &format!(
                "the ECU is variant {}; the acquisition {} the Web API created completed with \
                 its result stored",
                outcome.variant, outcome.job_id
            ),
        ),
        Err(error) => {
            // The report keeps the outcome; the test still fails, so the run command does too.
            let why = masker.text(&error.to_string());
            stop(&mut guard, error_outcome(&error), &why);
        }
    }
}
