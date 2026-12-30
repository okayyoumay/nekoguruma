// Relies on the debug-only runtime overrides of the agent's state directory and key store
// (ADR-460) and of the service's configuration (ADR-073, ADR-282).
#![cfg(all(debug_assertions, unix))]
//! The agent's control-channel session on a worker client a harness supplies (ADR-514 item 4,
//! design 13.5 "Guarded VCI access"): the `ngr-server` binary over a throwaway PostgreSQL and the
//! pinned RustFS, started by `ngr-server-harness`; a local user and an agent registered through
//! the binary's commands; and the agent's session run in this process by
//! `agent::connect::run_with`, whose supply hands every job the hardware harness's
//! `GuardedClient` over this package's service and `sim-vci`. A T3 profile allows reads only, so
//! an acquisition created through the Web API completes with its result stored, and a write job
//! is stopped by the guard before its security access reaches the simulated ECU; the agent ends
//! it as needing on-site recovery, since a refused request is one it cannot confirm unsent.
//!
//! This file holds a single test, so the process-wide variables it sets for the agent and the
//! service cannot race with another test.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent::comm_log::VciFacts;
use agent::launch::Api;
use agent::vci_shell::{Supplied, VciLookup, VciRoute, VciShellError, WorkerSupply};
use ngr_hw_checks::guard::{GuardedClient, HandleOptions};
use ngr_hw_checks::profile::{Setup, parse};
use ngr_hw_checks::report::RunGuard;
use ngr_server_harness::http::{login, post_job, put_document};
use ngr_server_harness::postgres::{TestPostgres, random_password};
use ngr_server_harness::process::KillOnDrop;
use ngr_server_harness::server::{ServerBinary, rustfs_bin};
use vci_service_interface::{GetModuleIdsRequest, ModuleConnectRequest};
use worker_host::client::ConnectOptions;
use worker_host::service::{LaunchOptions, OperatingMode, ServiceKind, WorkerProcess};

#[path = "../../agent/tests/support/cargo_artifact.rs"]
mod cargo_artifact;
#[path = "common/fictional_ecm.rs"]
#[allow(
    dead_code,
    reason = "shared helpers; only the coding document is used here"
)]
mod fictional_ecm;
#[path = "../../agent/tests/support/installation_file.rs"]
mod installation_file;
#[path = "common/sim_worker.rs"]
#[allow(
    dead_code,
    reason = "shared helpers; only the acquisition document is used here"
)]
mod sim_worker;

const LIBRARY_NAME: &str = "sim-vci";
/// The VIN of the fictional vehicle's ECM (`sim/ecm.json`).
const VIN: &str = "NGRMKSA10VK000123";
/// The longest the test waits for one step.
const LIMIT: Duration = Duration::from_secs(60);

/// Width of J2534 `unsigned long` in `sim-vci` on this platform.
fn long_size() -> u8 {
    u8::try_from(std::mem::size_of::<std::os::raw::c_ulong>()).expect("a C integer is a few bytes")
}

/// A T3 profile on `sim-vci` with the fictional ECM's link (`ecm/protocols.csv`), the link the
/// acquisition document opens too: reads only.
const PROFILE: &str = r#"
class = "T3"

[vci]
api = "j2534-0404"
library = "sim-vci"
module = "sim-vci"
label = "sim"
pname = "sim-vci"
firmware_version = "unchecked here"
library_version = "unchecked here"

[link]
protocol = "ISO_14229_3_on_ISO_15765_2"
baud_rate = 500000
pins = [6, 14]
request_id = 0x7E0
response_id = 0x7E8
functional_id = 0x7DF
id_bits = 11
addressing = "normal"
"#;

/// The harness's supply: every job runs on the guarded client, which the harness keeps and
/// ends (the shell stops nothing).
struct Guarded {
    client: GuardedClient,
}

impl WorkerSupply for Guarded {
    type Source = GuardedClient;

    async fn supply(
        &self,
        _vci: &str,
        route: &VciRoute,
        _mode: OperatingMode,
    ) -> Result<Supplied<GuardedClient>, VciShellError> {
        Ok(Supplied::not_owned(
            self.client.clone(),
            VciFacts {
                api: route.api,
                long_size: long_size(),
            },
        ))
    }
}

/// Every VCI the jobs name is the harness's, with its locks in the test's directory.
struct OneVci {
    locks: PathBuf,
}

impl VciLookup for OneVci {
    fn find(&self, _vci: &str) -> Result<VciRoute, VciShellError> {
        Ok(VciRoute {
            api: Api::J2534,
            workers: PathBuf::from("no-workers-the-supply-gives-the-worker"),
            locks: self.locks.clone().into(),
        })
    }
}

/// Runs `ngr-agent <args>` with `input` on its standard input; the agent's variables are this
/// process's.
fn agent(exe: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ngr-agent starts");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped");
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = ngr_server_harness::process::wait_output(child, LIMIT);
    assert!(
        output.status.success(),
        "ngr-agent {args:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// The body of a job request of `kind` on the harness's VCI for the fictional vehicle.
fn request(kind: &str, agent_id: &str, document: &[u8]) -> String {
    serde_json::json!({
        "kind": kind,
        "agentId": agent_id,
        "vciId": LIBRARY_NAME,
        "vin": VIN,
        "irDigests": [ngr_server_harness::http::document_name(document)],
    })
    .to_string()
}

/// Polls the job's row until its state is one of `ends`, and returns the state and its failure
/// code and detail (`-` when the row has none).
async fn until_ended(pg: &TestPostgres, job: &str, ends: &[&str]) -> (String, String, String) {
    let deadline = Instant::now() + LIMIT;
    loop {
        let row = pg
            .scalar(&format!(
                "SELECT state || '|' || COALESCE(failure_code, '-') || '|' || \
                 COALESCE(failure_detail, '-') FROM jobs WHERE id = '{job}'::uuid"
            ))
            .await;
        let mut parts = row.splitn(3, '|');
        let (state, code, detail) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        if ends.contains(&state) {
            return (state.to_owned(), code.to_owned(), detail.to_owned());
        }
        assert!(
            Instant::now() < deadline,
            "job {job} is still {state} ({code})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
#[expect(
    unsafe_code,
    reason = "`std::env::set_var`/`remove_var` are unsafe (edition 2024) and have no safe form (ADR-502)"
)]
fn a_session_run_with_a_harness_supply_runs_jobs_from_the_web_api_through_the_guard() {
    // Built before the variables below change `HOME`, which Cargo reads.
    let server_exe = cargo_artifact::build_artifact_isolated(
        "server",
        cargo_artifact::Artifact::Bin("ngr-server"),
    );
    let agent_exe =
        cargo_artifact::build_artifact("agent", cargo_artifact::Artifact::Bin("ngr-agent"));
    let sim_vci = cargo_artifact::build_artifact("sim-vci", cargo_artifact::Artifact::Cdylib);
    let rustfs = rustfs_bin();

    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();
    let (home, state) = (root.join("home"), root.join("state"));
    for dir in [&home, &state] {
        std::fs::create_dir_all(dir).expect("agent directory");
    }
    let definitions = root.join("definitions");
    std::fs::create_dir_all(&definitions).expect("definition directory");
    j2534_0404_mock::write_definition(&definitions, LIBRARY_NAME, &sim_vci)
        .expect("definition file should be writable");
    let config_path = root.join("sim-vci.toml");
    std::fs::write(&config_path, "").expect("test config file should be writable");
    let trace = root.join("trace.txt");
    // SAFETY: this test binary runs only this test, and no thread of it has started yet (the
    // runtime is built below), so nothing reads the environment concurrently.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_STATE_HOME", home.join("xdg"));
        std::env::set_var("LOCALAPPDATA", home.join("local"));
        std::env::set_var(installation_file::VAR, home.join("agent.toml"));
        std::env::set_var("NGR_AGENT_KEY_STORE", "file");
        std::env::set_var("NGR_AGENT_STATE_DIR", &state);
        std::env::set_var("VCI_CONFIG_PATH", &config_path);
        std::env::set_var("NGR_J2534_DEFINITION_DIR", &definitions);
        std::env::set_var(
            "NGR_SIM_ECU_CONFIG",
            fictional_ecm::vehicle().join("sim/ecm.json"),
        );
        std::env::set_var("NGR_SIM_ECU_STATE", root.join("ecu-state"));
        std::env::set_var("NGR_SIM_VCI_CONTROL_DIR", root.join("control"));
        std::env::set_var("NGR_SIM_VCI_TRACE", &trace);
        std::env::remove_var("VCI_SERVICE_INSECURE_NO_AUTH");
    }
    std::fs::create_dir_all(root.join("control")).expect("control directory");

    // The jobs' VMs run on blocking threads that block on the runtime for every primitive.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        // The server, a user and the agent's registration, through the binaries' commands.
        let pg = TestPostgres::start();
        let server_dir = root.join("server");
        std::fs::create_dir_all(&server_dir).expect("server directory");
        let server = ServerBinary::new(&server_exe, &rustfs);
        let (child, port, _) = server.start_with(&server_dir, &pg, LIMIT, |_| {});
        let _server = KillOnDrop::new(child);
        let config = server_dir.join("ngr-server.toml");
        let password = random_password();
        server.add_user(&config, "alice", "Alice", &["worker"], &password);
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let cookie = login(addr, "alice", &password).await;
        installation_file::write(
            &home,
            &installation_file::text("user", &format!("http://127.0.0.1:{port}")),
        );
        let identity = agent(&agent_exe, &["identity", "--mode", "user"], "");
        let identity: serde_json::Value =
            serde_json::from_slice(&identity.stdout).expect("the identity is JSON");
        let fingerprint = identity["fingerprint"].as_str().expect("a fingerprint");
        let issued = server.registration_code(&config, "alice", "Bench PC", fingerprint);
        agent(
            &agent_exe,
            &[
                "register",
                "--mode",
                "user",
                "--server-key",
                &issued.server_key_id,
            ],
            &format!("{}\n", issued.code),
        );
        let agent_id = pg.scalar("SELECT id FROM agents").await;

        let acquisition = sim_worker::document(&sim_worker::program());
        let coding = fictional_ecm::coding_document();
        for bytes in [&acquisition, &coding] {
            let reply = put_document(addr, &cookie, bytes).await;
            assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
        }

        // The device the harness holds, and its guarded client.
        let worker = WorkerProcess::launch(
            Path::new(env!("CARGO_BIN_EXE_j2534-0404-service")),
            ServiceKind::J2534V0404,
            LIBRARY_NAME,
            OperatingMode::User,
            &LaunchOptions {
                startup_timeout: Duration::from_secs(20),
                request_timeout: Duration::from_secs(5),
                long_size: Some(long_size()),
                ..LaunchOptions::default()
            },
        )
        .await
        .expect("worker should launch");
        let mut client = worker
            .connect(&ConnectOptions::default())
            .await
            .expect("client should connect");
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
        let profile = parse(PROFILE).expect("the profile is valid");
        let Setup::Link { vci, .. } = &profile.setup else {
            unreachable!("a T3 profile has one link")
        };
        let mut guard = RunGuard::start_in(&profile, "hw_run_with", root.join("reports"));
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
        let trace_of = guarded.trace();

        // The agent's session, in this process, on the harness's supply.
        let installed = agent::installation::read_installed().expect("the installation file");
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let session = tokio::spawn({
            let supply = Arc::new(Guarded {
                client: guarded.clone(),
            });
            let lookup: Arc<dyn VciLookup + Send + Sync> = Arc::new(OneVci {
                locks: root.join("locks"),
            });
            let origin = installed.server().clone();
            async move {
                agent::connect::run_with(
                    OperatingMode::User,
                    &origin,
                    async {
                        let _ = stop_rx.await;
                    },
                    supply,
                    lookup,
                    agent::capabilities::supplied(
                        OperatingMode::User,
                        &[(LIBRARY_NAME.to_owned(), Api::J2534)],
                    ),
                )
                .await
            }
        });

        // A read-only acquisition completes, and its result is stored.
        let reply = post_job(
            addr,
            &cookie,
            "acquire",
            &request("acquire", &agent_id, &acquisition),
        )
        .await;
        assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);
        let first = reply.json_field("jobId");
        let ended = until_ended(
            &pg,
            &first,
            &[
                "completed",
                "failed",
                "preconditionFailed",
                "needsOnSiteRecovery",
            ],
        )
        .await;
        assert_eq!(
            ended.0,
            "completed",
            "{ended:?}; the guard decided {:#?}",
            trace_of.lock().unwrap()
        );
        let deadline = Instant::now() + LIMIT;
        while pg
            .scalar(&format!(
                "SELECT state FROM job_objects WHERE job_id = '{first}'::uuid \
                 AND kind = 'result' AND state <> 'failed'"
            ))
            .await
            != "finished"
        {
            assert!(Instant::now() < deadline, "the result is not stored");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let refused_before: Vec<_> = trace_of
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, decision)| decision.is_err())
            .map(|(rpc, decision)| format!("{rpc}: {decision:?}"))
            .collect();
        assert!(refused_before.is_empty(), "{refused_before:#?}");

        // A write job ends at the guard: the T3 profile allows no security access, so the ECU
        // sees the coding read and the session change but never the seed request or the write.
        // The agent cannot tell a request whose call failed from one the worker may have sent,
        // so the refused request is unconfirmed and the write job needs on-site recovery.
        let reply = post_job(
            addr,
            &cookie,
            "write",
            &request("writeSettings", &agent_id, &coding),
        )
        .await;
        assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);
        let second = reply.json_field("jobId");
        // The server holds a configuration write for its grace period (ADR-603).
        pg.end_grace_period(&second).await;
        let ended = until_ended(
            &pg,
            &second,
            &[
                "completed",
                "failed",
                "preconditionFailed",
                "needsOnSiteRecovery",
            ],
        )
        .await;
        assert_eq!(
            (ended.0.as_str(), ended.2.starts_with("UnconfirmedRequest")),
            ("needsOnSiteRecovery", true),
            "{ended:?}"
        );
        assert!(
            trace_of
                .lock()
                .unwrap()
                .iter()
                .any(|(rpc, decision)| *rpc == "StartComPrimitive" && decision.is_err()),
            "the guard refused a request: {:#?}",
            trace_of.lock().unwrap()
        );
        let sent = std::fs::read_to_string(&trace).unwrap_or_default();
        assert!(
            !sent
                .lines()
                .any(|line| line.starts_with("uds 27") || line.starts_with("uds 2E")),
            "{sent}"
        );

        let _ = stop_tx.send(());
        tokio::time::timeout(LIMIT, session)
            .await
            .expect("the session stops")
            .expect("the session's task does not panic")
            .expect("the session ends on the stop");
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

/// The text field `name` of a JSON reply's body.
trait JsonField {
    fn json_field(&self, name: &str) -> String;
}

impl JsonField for ngr_server_harness::http::Reply {
    fn json_field(&self, name: &str) -> String {
        let body: serde_json::Value = serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("the body is no JSON ({e}): {}", self.body));
        body[name]
            .as_str()
            .unwrap_or_else(|| panic!("no text field {name}: {}", self.body))
            .to_owned()
    }
}
