// Relies on the debug-only runtime overrides of the agent's state directory and key store
// (ADR-460) and of the service's configuration (ADR-073, ADR-282).
#![cfg(all(debug_assertions, unix))]
//! The part of `hw_web_api_acquisition` that needs no hardware (design 13.5, ADR-514, ADR-515): the
//! check's body (`ngr_hw_checks::checks::web_api_acquisition`) on the harness's guarded client for
//! a T1 and a T2 profile, against the simulated ECU `iso22900-mock` answers from (ADR-299) in this
//! package's service. The profile's definition is the example ECU's tables with the end-to-end read
//! procedure beside them (`crates/diag-frontend/examples`). The check identifies the variant,
//! starts the server binary and registers the agent through the binaries' commands, and the
//! acquisition it creates through the Web API completes with its result stored. Every request the
//! jobs make goes through the guard, and none is refused.
//!
//! `crates/j2534-0404-service/tests/web_api_acquisition_check.rs` runs the same body on `sim-vci`
//! behind the J2534 worker.
//!
//! This file holds a single test, so the process-wide variables it sets for the agent and the
//! service cannot race with another test.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent::comm_log::VciFacts;
use agent::launch::Api;
use ngr_hw_checks::checks::t2_t3_read::convert;
use ngr_hw_checks::checks::web_api_acquisition::{Binaries, agent_environment, run};
use ngr_hw_checks::guard::{GuardedClient, HandleOptions};
use ngr_hw_checks::profile::{ReadDefinition, Setup, parse};
use ngr_hw_checks::report::RunGuard;
use ngr_server_harness::server::rustfs_bin;
use vci_service_interface::{GetModuleIdsRequest, ModuleConnectRequest};
use worker_host::client::ConnectOptions;
use worker_host::service::{LaunchOptions, OperatingMode, ServiceKind, WorkerProcess};

#[path = "../../agent/tests/support/cargo_artifact.rs"]
mod cargo_artifact;

const LIBRARY_NAME: &str = "NGR Mock D-PDU API";

fn examples() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../diag-frontend/examples")
}

/// Width of C `unsigned long` in the host's ABI, the VCI's ABI default the agent records for a
/// D-PDU API worker built for the host.
fn long_size() -> u8 {
    u8::try_from(std::mem::size_of::<std::os::raw::c_ulong>()).expect("a C integer is a few bytes")
}

/// A profile of `class` on `iso22900-mock` with the example ECU's link, reading the definition in
/// `definition`.
fn profile_text(definition: &Path, class: &str) -> String {
    format!(
        r#"
class = "{class}"

[vci]
api = "iso22900"
library = "{LIBRARY_NAME}"
module = "iso22900-mock"
firmware_version = "0.0.0"
library_version = "0.0.0"

[link]
protocol = "ISO_14229_3_on_ISO_15765_2"
baud_rate = 500000
pins = [6, 14]
request_id = 0x7E0
response_id = 0x7E8
functional_id = 0x7DF
id_bits = 11
addressing = "normal"

[read]
definition = {definition:?}
procedure = "read.star"
"#
    )
}

/// The example ECU's tables and the end-to-end read procedure, copied into `dir`.
fn definition_dir(dir: &Path) {
    std::fs::create_dir_all(dir).expect("definition directory");
    for entry in std::fs::read_dir(examples().join("example-ecu")).expect("the example") {
        let path = entry.expect("an entry").path();
        std::fs::copy(&path, dir.join(path.file_name().expect("a file name")))
            .expect("the table should copy");
    }
    std::fs::copy(
        examples().join("end-to-end/read.star"),
        dir.join("read.star"),
    )
    .expect("the procedure should copy");
}

#[test]
#[expect(
    unsafe_code,
    reason = "`std::env::set_var`/`remove_var` are unsafe (edition 2024) and have no safe form (ADR-502)"
)]
fn the_check_runs_an_acquisition_created_through_the_web_api_through_the_guard() {
    // Built before the variables below change `HOME`, which Cargo reads.
    let binaries = Binaries {
        server: cargo_artifact::build_artifact_isolated(
            "server",
            cargo_artifact::Artifact::Bin("ngr-server"),
        ),
        object_server: rustfs_bin(),
        agent: cargo_artifact::build_artifact("agent", cargo_artifact::Artifact::Bin("ngr-agent")),
    };

    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();
    let config_path = root.join("config.toml");
    std::fs::write(&config_path, "").expect("test config file should be writable");
    let library = iso22900_mock::mock_library_path().expect("the mock cdylib should be built");
    let root_file = iso22900_mock::write_root_file(root, LIBRARY_NAME, &library)
        .expect("root description file should be writable");
    let definition = root.join("ecu-definition");
    definition_dir(&definition);

    for class in ["T1", "T2"] {
        let work = root.join(format!("work-{class}"));
        std::fs::create_dir_all(&work).expect("the check's directory");
        // SAFETY: this test binary runs only this test, and no other thread runs now: the
        // previous class's runtime has been dropped and the next is built below.
        unsafe {
            std::env::set_var("VCI_CONFIG_PATH", &config_path);
            std::env::set_var("NGR_PDU_API_ROOT_FILE", &root_file);
            std::env::set_var(
                iso22900_mock::ECU_CONFIG_ENV,
                examples().join("end-to-end/ecu.json"),
            );
            std::env::remove_var("VCI_SERVICE_INSECURE_NO_AUTH");
            std::env::remove_var(iso22900_mock::ECU_COMMANDS_ENV);
            for (name, value) in agent_environment(&work) {
                std::env::set_var(name, value);
            }
        }
        let profile = parse(&profile_text(&definition, class)).expect("the profile is valid");
        let read: ReadDefinition = profile
            .read
            .clone()
            .expect("the profile names its definition");
        let documents = convert(&read).expect("the definition converts");

        // The jobs' VMs run on blocking threads that block on the runtime for every primitive.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let worker = WorkerProcess::launch(
                Path::new(env!("CARGO_BIN_EXE_iso22900-service")),
                ServiceKind::Iso22900,
                LIBRARY_NAME,
                OperatingMode::User,
                &LaunchOptions {
                    startup_timeout: Duration::from_secs(20),
                    request_timeout: Duration::from_secs(5),
                    ..LaunchOptions::default()
                },
            )
            .await
            .expect("worker should launch");
            let mut client = worker
                .connect(&ConnectOptions::default())
                .await
                .expect("client should connect");
            // The harness holds the module, as `open_device` leaves it for a hardware run.
            let module = client
                .get_module_ids(GetModuleIdsRequest {})
                .await
                .expect("the worker lists its module")
                .into_inner()
                .module_id_list
                .and_then(|list| list.module_data.into_iter().next())
                .and_then(|module| module.module_handle)
                .expect("one module");
            client
                .module_connect(ModuleConnectRequest {
                    module_handle: Some(module),
                })
                .await
                .expect("the module connects");
            let Setup::Link { vci, .. } = &profile.setup else {
                unreachable!("a T1 or T2 profile has one link")
            };
            let mut guard =
                RunGuard::start_in(&profile, "hw_web_api_acquisition", root.join("reports"));
            let guarded = GuardedClient::attach(
                &profile,
                vci,
                client,
                module,
                HandleOptions::default(),
                &guard,
            )
            .await
            .expect("the guarded client holds the module");
            let facts = VciFacts {
                api: Api::Dpdu,
                long_size: long_size(),
            };
            let outcome =
                match run(&guarded, facts, &documents, LIBRARY_NAME, &binaries, &work).await {
                    Ok(outcome) => outcome,
                    Err(error) => panic!(
                        "the check passes on {class}: {error}; the guard decided {:#?}",
                        guarded.trace().lock().unwrap()
                    ),
                };
            // The simulated ECU reports software version 1.0.0, the first generation's.
            assert_eq!(outcome.variant, "exampleEcuV1");
            let refused: Vec<_> = guarded
                .trace()
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, decision)| decision.is_err())
                .map(|(rpc, decision)| format!("{rpc}: {decision:?}"))
                .collect();
            assert!(refused.is_empty(), "{refused:#?}");
            drop(guarded);
            guard.pass();
            assert!(guard.run_teardown().is_empty(), "the module disconnects");
            drop(guard);
            worker
                .stop(Duration::from_secs(5))
                .await
                .expect("the worker stops");
        });
    }
}
