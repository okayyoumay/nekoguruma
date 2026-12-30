//! Jobs created through `POST /api/v1/jobs` run on the real agent and the simulators (design 5.3,
//! 12, 13.4; ADR-477, ADR-480, ADR-481, ADR-511): the server runs in the test's process over a
//! throwaway PostgreSQL and the bundled RustFS, and `ngr-agent connect` runs as a process whose
//! worker is the real `j2534-0404-service` against `sim-vci`, with the fictional vehicle's ECM
//! behind it. An operator signs in, stores the two documents through the Web API and creates an
//! `acquire` job for the vehicle, which reads the VIN. Once its end is applied and the vehicle's
//! lock is freed, a `writeSettings` job for the same VIN runs `write-coding.star` and changes the
//! ECM's coding (README 11 of the fictional vehicle).
//!
//! Each job is checked from what the server stored: its row, its events in the agent's order, its
//! result object read back from the object store, and the one `jobCreated` row in `audit_log`.
//! The write job is checked on the simulator's side too: the request trace shows the session, the
//! seed, the key, the write and the read-back, and the ECU's state file holds the new coding.
//!
//! Some tests cancel a job through `POST /api/v1/jobs/{jobId}/cancel` (ADR-568): running jobs whose
//! programs declare safe sections or none, one inside an uninterruptible section, and one that waits
//! for on-site approval.
//!
//! Another test stops the server under the agent, as a restart does, and starts it again on the
//! same port (design 5.3; ADR-520): the agent's reconnection waits and an acquisition job and a
//! write job that end while the server is away. A TCP proxy cannot stand in for the cut: the local
//! profile serves only requests that name the listener's own `127.0.0.1` port (design 13.3), and
//! the server's answer proof rests on no other socket listening there (ADR-504).
//!
//! Another cuts and slows the agent's own connections while it runs the two jobs, with the
//! debug agent's fault file (design 13.4; ADR-522): the server and its listener stay as they are,
//! and the agent sees a reset link and a slow one, to the server and to the object server.
//!
//! The agent is a copy of the built binary with a `workers` directory beside it, which is where
//! `connect` looks for workers. A debug agent takes the simulator's registration definition and
//! the simulator's files from its environment, so this module is compiled in debug builds. The
//! agent runs in a process group of its own: a test stops it with SIGINT on Unix and with
//! Ctrl-Break to its group on Windows, as an operator's Ctrl-C would, and kills it with its worker
//! through the group on Unix and a job object on Windows (design 13.4).
//!
//! The ECU's state is kept in a file, since each job launches a worker of its own.

use std::net::Ipv4Addr;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use diag_ir::{Op, Value, VmState};
use ngr_server_harness::agent::{self, Layout};
use ngr_server_harness::http::{document_name, exchange, host_header, post_job, put_document};
use ngr_server_harness::sim_worker;
use server::Server;
use server::config::Http;
use server::job_queue::Settings;
use server::storage::{MultipartStore, ObjectKey, S3Store, S3Tuning};
use server::uploads::Backend;
use sim_ecu::SimResponse;
use sim_ecu::persist::load_ecu_state;

use crate::agent_connect::Agent;
use crate::agent_register::ngr_agent_binary::cargo_artifact::{Artifact, build_artifact_isolated};
use crate::agent_register::{AgentEnv, fingerprint, run, text};
use crate::comm_log_uploads::raw_get;
use crate::job_read;
use crate::jobs::{add_user, login, password};
use crate::redeem::{World, json};
use crate::serving::Running;
use crate::storage::{read_all, sha256};
use crate::uploads::hex;

#[path = "../../../j2534-0404-service/tests/common/fictional_ecm.rs"]
mod fictional_ecm;

/// The longest the test waits for one step.
const LIMIT: Duration = Duration::from_secs(60);
const LIBRARY_NAME: &str = "sim-vci";
/// The VIN of the fictional vehicle's ECM (`sim/ecm.json`).
const VIN: &str = "NGRMKSA10VK000123";
/// The answer to a read of the coding (DID 0x0120) before the write job and after it.
const CODING_BEFORE: [u8; 7] = [0x62, 0x01, 0x20, 0x00, 0x01, 0x03, 0x20];
const CODING_AFTER: [u8; 7] = [0x62, 0x01, 0x20, 0x00, 0x03, 0x03, 0x20];

/// The simulator's surroundings and the agent's executable, in a directory of their own.
struct Sim {
    root: tempfile::TempDir,
    layout: Layout,
}

impl Sim {
    /// Builds what the agent needs and lays it out. Cargo is asked for the agent as the other tests
    /// of the workspace do. The service and the simulator are built in a target directory of their
    /// own: the nested build resolves their features without the workspace's, so in the main one
    /// it could replace the service binary that the service's own tests are starting.
    async fn new() -> Sim {
        let (agent, service, sim_vci) = tokio::task::spawn_blocking(|| {
            (
                crate::agent_register::ngr_agent_binary::ngr_agent_path(),
                build_artifact_isolated("j2534-0404-service", Artifact::Bin("j2534-0404-service")),
                build_artifact_isolated("sim-vci", Artifact::Cdylib),
            )
        })
        .await
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::new(root.path(), &agent, &service, &sim_vci);
        j2534_0404_mock::write_definition(&layout.definitions, LIBRARY_NAME, &sim_vci).unwrap();
        Sim { root, layout }
    }

    fn control_dir(&self) -> PathBuf {
        self.layout.control_dir.clone()
    }

    /// Has the agent log when each control channel attempt begins and how long it waits after a
    /// failed one, which its default level leaves out.
    fn log_attempts(&self) {
        std::fs::write(
            &self.layout.config,
            "[config.agent.logging]\nlevel = \"info,agent::control=debug\"\n",
        )
        .unwrap();
    }

    /// The agent's fault file (ADR-522); until a test writes it, there is no fault.
    fn faults(&self) -> PathBuf {
        self.root.path().join("net-faults")
    }

    /// Replaces the fault file's text in one step, so the agent never reads half of it.
    fn set_faults(&self, text: &str) {
        let next = self.root.path().join("net-faults.next");
        std::fs::write(&next, text).unwrap();
        // On Windows another process (a virus scanner, for one) can hold the new file open for a
        // moment, and replacing the fault file then fails; try again a few times.
        let mut attempts = 0;
        loop {
            match std::fs::rename(&next, self.faults()) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied && attempts < 10 =>
                {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => break result.unwrap(),
            }
        }
    }

    fn trace(&self) -> PathBuf {
        self.root.path().join("trace.txt")
    }

    fn ecu_state(&self) -> PathBuf {
        self.root.path().join("ecu-state")
    }

    /// The requests the workers have sent so far, without the tester presents they send on their
    /// own.
    fn requests(&self) -> Vec<String> {
        std::fs::read_to_string(self.trace())
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.starts_with("uds 3E"))
            .map(str::to_owned)
            .collect()
    }

    /// Has the ECU answer the next request that starts with `request` only after `pending`
    /// response-pending answers, 300 ms apart. `name` is the control file's, which must be unused.
    fn delay_answer(&self, name: &str, request: &[u8], pending: u32) {
        let command = serde_json::json!({
            "command": "inject_fault",
            "request": request,
            "fault": {"response_pending": {"count": pending, "interval_ms": 300}},
        });
        fictional_ecm::send(&self.control_dir(), name, &command.to_string());
    }

    /// Whether a worker has sent the request the trace writes as `line`.
    fn sent(&self, line: &str) -> bool {
        self.requests()
            .iter()
            .any(|sent| sent.eq_ignore_ascii_case(line))
    }

    /// The coding the ECU in the state file reads out now.
    fn coding(&self) -> Vec<u8> {
        let mut ecu = load_ecu_state(&self.ecu_state())
            .expect("the state file reads")
            .expect("the ECU has a state file");
        match ecu.request(&[0x22, 0x01, 0x20]) {
            SimResponse::Positive(bytes) => bytes,
            other => panic!("the coding read answered {other:?}"),
        }
    }
}

/// A server over a throwaway database and the real object server, with its delivery queue on, a
/// registered agent and the local user `alice`.
struct Lab {
    world: World,
    server: Option<Running>,
    hub: server::Hub,
    real: Option<server::object_server::ObjectServer>,
    _object: crate::object_server_rustfs::Real,
    store: Arc<S3Store>,
    env: AgentEnv,
    agent_id: String,
}

impl Lab {
    async fn new() -> Lab {
        let world = World::new().await;
        let hash = server::local_user::Hasher::new()
            .hash(password().to_owned())
            .await
            .unwrap();
        add_user(&world.pool, "alice", &["worker"], &hash).await;
        let mut object = crate::object_server_rustfs::Real::new();
        let real = object.start().await;
        let store = Arc::new(
            tokio::time::timeout(
                LIMIT,
                S3Store::open(
                    real.port(),
                    real.credentials(),
                    real.certificate_pin(),
                    "nekoguruma",
                    S3Tuning::default(),
                ),
            )
            .await
            .expect("open must not hang")
            .unwrap(),
        );
        let (server, hub) = serve(&world, &store, 0).await;
        let env = AgentEnv::new();
        let fingerprint = fingerprint(&env).await;
        let request =
            server::registration::IssueRequest::new("alice", "Bench PC", &fingerprint, None)
                .unwrap();
        let issued = server::registration::issue(&world.pool, &request)
            .await
            .unwrap();
        env.install(server.addr.port());
        let args = agent::register_args(&issued.server_key_id);
        let output = run(env.command(&args), issued.code.as_str().to_owned()).await;
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let agent_id = world.sql("SELECT id::text FROM agents").await;
        Lab {
            world,
            server: Some(server),
            hub,
            real: Some(real),
            _object: object,
            store,
            env,
            agent_id,
        }
    }

    /// The object server's port, which the agent's uploads dial.
    fn object_port(&self) -> u16 {
        self.real.as_ref().unwrap().port()
    }

    fn addr(&self) -> std::net::SocketAddr {
        self.server.as_ref().unwrap().addr
    }

    /// Starts `ngr-agent connect` from the copy beside the workers, with the simulator's files in
    /// its environment (and so its worker's), its log going to a file for a failure's message.
    fn start_agent(&self, sim: &Sim) -> Agent {
        let log = self.env.home.path().join("connect.log");
        let stderr = std::fs::File::create(&log).unwrap();
        let mut command = self.env.command_with(
            &sim.layout.agent_exe,
            &agent::CONNECT_ARGS.map(str::to_owned),
        );
        // A group of its own, so that a test can stop the agent, or end it and its worker
        // together.
        agent::in_own_group(&mut command);
        #[cfg(windows)]
        command.creation_flags(crate::agent_connect::group::LEADING_GROUP);
        sim.layout.simulate(
            &mut command,
            &fictional_ecm::vehicle().join("sim/ecm.json"),
            &sim.ecu_state(),
        );
        command
            .env("NGR_SIM_VCI_TRACE", sim.trace())
            .env("NGR_AGENT_NET_FAULT_FILE", sim.faults())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        Agent::leading_group(command.spawn().unwrap(), log)
    }

    /// [`Lab::start_agent`], then waits until the server holds its connection.
    async fn connected_agent(&self, sim: &Sim) -> Agent {
        let mut agent = self.start_agent(sim);
        self.until("the agent to connect", &mut agent, || async {
            self.is_connected().await
        })
        .await;
        agent
    }

    /// Polls `ready` every 20 ms until it holds, panicking after [`LIMIT`] or when the agent
    /// exits first, with the agent's log.
    async fn until<F, Fut>(&self, what: &str, agent: &mut Agent, mut ready: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = Instant::now() + LIMIT;
        while !ready().await {
            if let Some(status) = agent.child.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "the agent exited ({status}) while waiting for {what}:\n{}",
                    agent.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; the agent says:\n{}",
                agent.log_text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the hub no longer holds the agent's connection.
    async fn until_disconnected(&self) {
        let deadline = Instant::now() + LIMIT;
        while self.is_connected().await {
            assert!(Instant::now() < deadline, "the server kept the connection");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn is_connected(&self) -> bool {
        self.hub
            .connected()
            .iter()
            .any(|(agent, _)| agent.0 == self.agent_id)
    }

    /// Waits until the job has ended as completed and its vehicle's lock is freed, which is when
    /// the server has applied the agent's end report (ADR-480, ADR-481); a job that ended in
    /// another state fails the test at once, with what the row and the agent say.
    async fn until_completed(&self, job: &str, agent: &mut Agent) {
        // `until` holds the agent mutably, so the message reads the log by its path.
        let log = agent.log.clone();
        self.until(&format!("job {job} to complete"), agent, || async {
            let (state, code, detail, procedure): (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = sqlx::query_as(
                "SELECT state, failure_code, failure_detail, procedure_code FROM jobs \
                 WHERE id = $1::uuid",
            )
            .bind(job)
            .fetch_one(&self.world.pool)
            .await
            .unwrap();
            assert!(
                !matches!(
                    state.as_str(),
                    "failed"
                        | "preconditionFailed"
                        | "needsOnSiteRecovery"
                        | "cancelled"
                        | "expired"
                ),
                "job {job} ended as {state}: failure code {code:?}, detail {detail:?}, procedure \
                 code {procedure:?}; the agent says:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            state == "completed" && self.locks(VIN).await == 0
        })
        .await;
    }

    /// Waits until the job has ended in a state other than `completed` and its vehicle's lock is
    /// freed, then answers its state, failure code and procedure code; a job that completes fails
    /// the test at once, with what the agent says.
    async fn until_failed(&self, job: &str, agent: &mut Agent) -> (String, String, String) {
        let log = agent.log.clone();
        let read = || async {
            let (state, code, procedure, finished): (String, Option<String>, Option<String>, bool) =
                sqlx::query_as(
                    "SELECT state, failure_code, procedure_code, finished_at IS NOT NULL FROM jobs \
                 WHERE id = $1::uuid",
                )
                .bind(job)
                .fetch_one(&self.world.pool)
                .await
                .unwrap();
            (
                (
                    state,
                    code.unwrap_or_default(),
                    procedure.unwrap_or_default(),
                ),
                finished,
            )
        };
        self.until(&format!("job {job} to fail"), agent, || async {
            let ((state, ..), finished) = read().await;
            assert_ne!(
                state,
                "completed",
                "job {job} completed; the agent says:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            finished && self.locks(VIN).await == 0
        })
        .await;
        read().await.0
    }

    /// Stops the server as a restart does: it stops listening and closes the agent's connection
    /// (1001), and a [`StandIn`] takes its port as soon as it is free. Answers when the stop
    /// began. The port is claimed by binding it, not by probing it with a connect, which on
    /// Windows takes about two seconds to be refused and would leave the agent's first redial
    /// unanswered.
    async fn stop_server(&mut self) -> (Instant, StandIn) {
        let mut running = self.server.take().unwrap();
        let port = running.addr.port();
        let began = Instant::now();
        running.signal_stop();
        let stand_in = loop {
            match StandIn::bind(port).await {
                Ok(stand_in) => break stand_in,
                Err(error) => {
                    assert!(
                        began.elapsed() < LIMIT,
                        "port {port} still taken {LIMIT:?} after the stop: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        running.joined().await;
        (began, stand_in)
    }

    /// Starts the server again on the port the stand-in held, with the same database and store.
    async fn start_server(&mut self, stand_in: StandIn) {
        let port = stand_in.port;
        stand_in.close().await;
        let (server, hub) = serve(&self.world, &self.store, port).await;
        self.server = Some(server);
        self.hub = hub;
    }

    /// How many times the delivery queue put the job's command on a connection.
    async fn delivery_attempts(&self, job: &str) -> i32 {
        sqlx::query_scalar("SELECT delivery_attempts FROM jobs WHERE id = $1::uuid")
            .bind(job)
            .fetch_one(&self.world.pool)
            .await
            .unwrap()
    }

    async fn locks(&self, vin: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM vehicle_locks WHERE vin = $1")
            .bind(vin)
            .fetch_one(&self.world.pool)
            .await
            .unwrap()
    }

    /// The states of the events the agent sent for the job, in the agent's order.
    async fn event_states(&self, job: &str) -> Vec<String> {
        let bodies: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM agent_events WHERE job_id = $1::uuid ORDER BY seq",
        )
        .bind(job)
        .fetch_all(&self.world.pool)
        .await
        .unwrap();
        bodies
            .iter()
            .map(|body| {
                let event: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(event["jobId"].as_str(), Some(job), "{body}");
                event["state"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    /// The job's finished `result` object as the object store holds it, once the agent has
    /// uploaded it; its row's size and digest are those of the stored bytes.
    async fn result(&self, job: &str, agent: &mut Agent) -> VmState {
        self.until(
            &format!("job {job}'s result to be stored"),
            agent,
            || async {
                let state: Option<String> = sqlx::query_scalar(
                    "SELECT state FROM job_objects WHERE job_id = $1::uuid AND kind = 'result'",
                )
                .bind(job)
                .fetch_optional(&self.world.pool)
                .await
                .unwrap();
                state.as_deref() == Some("finished")
            },
        )
        .await;
        let (key, size, digest): (String, i64, String) = sqlx::query_as(
            "SELECT storage_key, size_bytes, digest FROM job_objects \
             WHERE job_id = $1::uuid AND kind = 'result'",
        )
        .bind(job)
        .fetch_one(&self.world.pool)
        .await
        .unwrap();
        let stored = read_all(&self.store, &ObjectKey::parse(&key).unwrap())
            .await
            .unwrap();
        assert_eq!(
            (i64::try_from(stored.len()).unwrap(), hex(&sha256(&stored))),
            (size, digest)
        );
        serde_json::from_slice(&stored).expect("the result is the job's final state")
    }

    /// How many rows the job has for a `result` object, in any state of its upload.
    async fn result_rows(&self, job: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM job_objects WHERE job_id = $1::uuid AND kind = 'result'",
        )
        .bind(job)
        .fetch_one(&self.world.pool)
        .await
        .unwrap()
    }

    async fn created_rows(&self, job: &str) -> String {
        self.world
            .sql(&format!(
                "SELECT count(*) FROM audit_log WHERE job_id = '{job}'::uuid \
                   AND action = 'jobCreated'"
            ))
            .await
    }

    async fn finish(mut self) {
        self.server.take().unwrap().finish().await;
        self.real.take().unwrap().stop(std::future::pending()).await;
        self.world.finish().await;
    }
}

/// Starts the server on `port` (0 for one the system picks) over the lab's database and object
/// store, with its delivery queue on.
async fn serve(world: &World, store: &Arc<S3Store>, port: u16) -> (Running, server::Hub) {
    let backend = Backend::new(Some(Arc::clone(store) as Arc<dyn MultipartStore>));
    let http = Http {
        port,
        shutdown_grace_secs: 2,
    };
    let server = Server::bind_with_store(
        &http,
        world.pg.pool_connected().await,
        Arc::clone(&world.key),
        backend,
    )
    .await
    .unwrap();
    let hub = server.hub();
    let server = server
        .with_job_queue(Settings {
            period: Duration::from_millis(50),
            lease: LIMIT,
            passes: None,
            events: None,
        })
        .with_cancel_requests(server::cancel_requests::Settings::default());
    (Running::spawn(server), hub)
}

/// What listens on the server's port while the server is stopped: it closes each connection as it
/// arrives, which fails the agent's attempt, and records when it came.
struct StandIn {
    port: u16,
    /// When it began to listen: an attempt that came before it is refused unrecorded.
    bound_at: Clock,
    arrivals: Arc<Mutex<Vec<Instant>>>,
    task: tokio::task::JoinHandle<()>,
}

impl StandIn {
    /// Listens on `port`; fails while the server still listens there.
    async fn bind(port: u16) -> std::io::Result<StandIn> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let bound_at = Clock::now();
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&arrivals);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                recorded.lock().unwrap().push(Instant::now());
                drop(stream);
            }
        });
        Ok(StandIn {
            port,
            bound_at,
            arrivals,
            task,
        })
    }

    fn arrivals(&self) -> Vec<Instant> {
        self.arrivals.lock().unwrap().clone()
    }

    /// Stops listening, freeing the port.
    async fn close(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// One moment on both the test's clock and the clock the agent's log lines are stamped with, so
/// that the test's times can be set beside the agent's lines.
#[derive(Debug, Clone, Copy)]
struct Clock {
    at: Instant,
    wall: SystemTime,
}

impl Clock {
    /// Reads the wall clock on each side of the test's clock and takes their midpoint, so that a
    /// pause between the reads shifts the pair by at most half of it.
    fn now() -> Clock {
        let before = SystemTime::now();
        let at = Instant::now();
        let after = SystemTime::now();
        Clock {
            at,
            wall: before + after.duration_since(before).unwrap_or_default() / 2,
        }
    }

    /// Where `at` falls on the clock the agent's log lines are stamped with.
    fn on_the_wall(&self, at: Instant) -> jiff::Timestamp {
        let wall = if at >= self.at {
            self.wall + (at - self.at)
        } else {
            self.wall - (self.at - at)
        };
        jiff::Timestamp::try_from(wall).unwrap()
    }

    /// [`Clock::on_the_wall`] written as the agent writes its lines' times, to sort with them.
    fn stamp(&self, at: Instant) -> String {
        self.on_the_wall(at)
            .strftime("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string()
    }

    /// The stop, the attempts the stand-in saw and the moment the hub saw the agent connected
    /// again, on the agent's clock and sorted with the agent's own lines about its attempts and
    /// waits from `log`: whether a late attempt was late at the agent (its decision, its wait or
    /// the attempt's start) or only in the stand-in's record.
    fn timeline(
        &self,
        stopped: Instant,
        arrivals: &[Instant],
        connected: Instant,
        log: &str,
    ) -> String {
        let mut lines = vec![format!("{} [test] the stop began", self.stamp(stopped))];
        for (n, at) in arrivals.iter().enumerate() {
            lines.push(format!(
                "{} [test] the stand-in saw attempt {n}",
                self.stamp(*at)
            ));
        }
        lines.push(format!(
            "{} [test] the hub saw the agent connected again",
            self.stamp(connected)
        ));
        lines.extend(
            log.lines()
                .filter(|line| line.contains("control channel"))
                .map(str::to_owned),
        );
        // Both start with a timestamp of the same fixed width.
        lines.sort();
        lines.join("\n")
    }
}

/// The body of a job request for the vehicle of the test.
fn request(kind: &str, agent_id: &str, document: &[u8]) -> String {
    serde_json::json!({
        "kind": kind,
        "agentId": agent_id,
        "vciId": LIBRARY_NAME,
        "vin": VIN,
        "irDigests": [document_name(document)],
    })
    .to_string()
}

/// Ends the grace period of a `writeSettings` job (ADR-603) by moving the time the queue holds
/// it until to now, so that a test does not wait it out; the wait itself is tested in
/// `confirmation_grace`.
async fn end_grace_period(lab: &Lab, job: &str) {
    let ended = sqlx::query(
        "UPDATE jobs SET deliver_after = now() WHERE id = $1::uuid AND deliver_after IS NOT NULL",
    )
    .bind(job)
    .execute(&lab.world.pool)
    .await
    .unwrap();
    assert_eq!(
        ended.rows_affected(),
        1,
        "job {job} is held for a grace period"
    );
}

/// Creates a job through the route and returns its ID.
async fn create(lab: &Lab, cookie: &str, key: &str, body: &str) -> String {
    let reply = post_job(lab.addr(), cookie, key, body).await;
    assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);
    json(&reply)["jobId"].as_str().unwrap().to_owned()
}

/// An acquisition job and then a configuration write job for one VIN, each created through the Web
/// API, run on the agent and the simulators, and leave their events, their results and their one
/// audit row; the write job runs `write-coding.star` and changes the ECM's coding.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_job_and_a_write_job_created_through_the_web_api_run_on_the_simulators() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let acquisition = sim_worker::document(&sim_worker::program());
    let coding = fictional_ecm::coding_document();
    for bytes in [&acquisition, &coding] {
        let reply = put_document(addr, &cookie, bytes).await;
        assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    }
    let mut agent = lab.connected_agent(&sim).await;

    // The acquisition job reads the VIN and a DID the ECU does not know.
    let first = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    lab.until_completed(&first, &mut agent).await;
    assert_eq!(
        lab.event_states(&first).await,
        ["received", "running", "completed"]
    );
    let mut vin = vec![0x62, 0xF1, 0x90];
    vin.extend_from_slice(VIN.as_bytes());
    let acquired = lab.result(&first, &mut agent).await;
    assert_eq!(
        acquired.stack,
        [Value::Bytes(vin), Value::Bytes(vec![0x7F, 0x22, 0x31])]
    );
    assert_eq!(lab.created_rows(&first).await, "1");
    assert_eq!(
        sim.coding(),
        CODING_BEFORE,
        "the acquisition changed nothing"
    );
    let before_write = sim.requests().len();

    // The write needs the gateway's authentication, which the next worker reads from the control
    // directory at its first J2534 call and keeps in the ECU's state file.
    fictional_ecm::send(
        &sim.control_dir(),
        "001",
        r#"{"command": "set_gateway_authentication", "authenticated": true}"#,
    );
    // The first job's lock is freed, so the same VIN is accepted again.
    let second = create(
        &lab,
        &cookie,
        "write",
        &request("writeSettings", &lab.agent_id, &coding),
    )
    .await;
    end_grace_period(&lab, &second).await;
    assert_ne!(first, second);
    lab.until_completed(&second, &mut agent).await;
    assert_eq!(
        lab.event_states(&second).await,
        ["received", "running", "completed"]
    );
    // The result is the write procedure's own final state, not the acquisition's: it ran longer,
    // left nothing on the stack, and its first local holds the coding it saved before writing.
    let written = lab.result(&second, &mut agent).await;
    assert!(
        written.steps > acquired.steps,
        "{} steps, after the acquisition's {}",
        written.steps,
        acquired.steps
    );
    assert!(written.stack.is_empty(), "{:?}", written.stack);
    assert_eq!(
        written.locals.first(),
        Some(&Some(Value::Bytes(CODING_BEFORE.to_vec())))
    );
    assert_eq!(lab.created_rows(&second).await, "1");
    assert_eq!(lab.created_rows(&first).await, "1");

    // The worker that ran the write job, the only one that sent anything since the acquisition's
    // was reaped, read the coding, opened the extended session, took the seed, sent the key,
    // wrote the coding and read it back; the agent sent nothing else.
    assert_eq!(
        sim.requests().split_off(before_write),
        [
            "uds 22 0120",
            "uds 10 03",
            "uds 27",
            "uds 27",
            "uds 2E 0120",
            "uds 22 0120"
        ]
    );
    assert_eq!(sim.coding(), CODING_AFTER);

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// A configuration write job created through the Web API whose read-back of the new coding the
/// ECU refuses rolls back (design 8.2.5): `write-coding.star` writes the coding it saved before
/// the write back, reads it again, and ends the job failed with its procedure code
/// `CODING_ROLLED_BACK`; the ECU keeps its old coding, the job stores no result and keeps its one
/// audit row, and its vehicle's lock is freed.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_job_created_through_the_web_api_rolls_back_when_its_read_back_is_refused() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let coding = fictional_ecm::coding_document();
    let reply = put_document(addr, &cookie, &coding).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    // The write needs the gateway's authentication, and the second read of the coding from now
    // on, the read-back after the write (the job's first read is the first), is refused. The
    // worker reads both from the control directory at its first J2534 call.
    fictional_ecm::send(
        &sim.control_dir(),
        "001",
        r#"{"command": "set_gateway_authentication", "authenticated": true}"#,
    );
    fictional_ecm::send(
        &sim.control_dir(),
        "002",
        r#"{"command": "inject_fault", "fault": {"negative_response": {"nrc": "conditions_not_correct"}}, "request": [34, 1, 32], "occurrence": 2}"#,
    );
    let mut agent = lab.connected_agent(&sim).await;

    let job = create(
        &lab,
        &cookie,
        "write",
        &request("writeSettings", &lab.agent_id, &coding),
    )
    .await;
    end_grace_period(&lab, &job).await;
    assert_eq!(
        lab.until_failed(&job, &mut agent).await,
        (
            "failed".to_owned(),
            "procedure".to_owned(),
            "CODING_ROLLED_BACK".to_owned()
        )
    );
    assert_eq!(
        lab.event_states(&job).await,
        ["received", "running", "failed"]
    );
    // It read the coding, opened the extended session, took the seed, sent the key, wrote the
    // new coding, had its read-back refused, wrote the saved coding back and read it again.
    assert_eq!(
        sim.requests(),
        [
            "uds 22 0120",
            "uds 10 03",
            "uds 27",
            "uds 27",
            "uds 2E 0120",
            "uds 22 0120",
            "uds 2E 0120",
            "uds 22 0120"
        ]
    );
    assert_eq!(sim.coding(), CODING_BEFORE);
    // Only a completed run uploads its result (`crates/agent/src/intake.rs`).
    assert_eq!(lab.result_rows(&job).await, 0);
    assert_eq!(lab.created_rows(&job).await, "1");

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// Cancels the job through the Web API, which accepts it for the agent to end.
async fn cancel(lab: &Lab, cookie: &str, job: &str) {
    let addr = lab.addr();
    let origin = ngr_local_guard::pinned_origin(addr.port());
    let reply = crate::job_cancel::post_cancel(addr, job, Some(cookie), Some(&origin)).await;
    assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);
    assert_eq!(json(&reply)["state"], "cancelRequested", "{}", reply.body);
}

/// An acquisition job that runs on the simulators, waiting for the ECU's answer to its VIN read,
/// is cancelled through the Web API (design 5.6, ADR-568): the server sends the cancel, the run
/// ends at its next interruptible point without its second read, and the job ends `cancelled`,
/// with no result and its vehicle's lock freed.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_job_cancelled_through_the_web_api_ends_cancelled() {
    cancel_while_waiting_for_the_vin(safe_acquisition()).await;
}

/// The same for an acquisition that declares no sections (ADR-569): its journal holds a request
/// nothing confirms repeatable, and the cancel still ends the run `cancelled`, not
/// `needsOnSiteRecovery`, since the run stopped at an interruptible point.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_job_with_no_safe_sections_cancelled_through_the_web_api_ends_cancelled() {
    cancel_while_waiting_for_the_vin(sim_worker::document(&sim_worker::program())).await;
}

async fn cancel_while_waiting_for_the_vin(acquisition: Vec<u8>) {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let reply = put_document(addr, &cookie, &acquisition).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    // The read of the VIN is answered only after a few seconds of response-pending answers,
    // within which the cancel arrives.
    sim.delay_answer("001", &[0x22, 0xF1, 0x90], 20);
    let mut agent = lab.connected_agent(&sim).await;
    let job = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    lab.until("the run to wait for the VIN", &mut agent, || async {
        lab.event_states(&job).await == ["received", "running"] && sim.sent("uds 22 F190")
    })
    .await;

    cancel(&lab, &cookie, &job).await;
    assert_eq!(
        lab.until_failed(&job, &mut agent).await,
        ("cancelled".to_owned(), String::new(), String::new())
    );
    assert_eq!(
        lab.event_states(&job).await,
        ["received", "running", "cancelled"]
    );
    assert_eq!(sim.requests().len(), 1, "{:?}", sim.requests());
    assert_eq!(lab.result_rows(&job).await, 0);

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// A cancel that reaches the agent inside an uninterruptible section is held until the section
/// ends (design 5.6, 8.10.1, ADR-330): the section's second read is still sent while the server
/// has the job in `cancelRequested`, and the job then ends `cancelled` without the read after the
/// section. Both reads of the section are kept pending by the ECU, so the cancel arrives during
/// the first and the job is looked at during the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_inside_an_uninterruptible_section_ends_the_job_only_after_the_section() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    // Reads the VIN and the coding in the section, then a DID the ECU does not know after it. The
    // section's end (exclusive) is that last request, so a runner that held the cancel through
    // the end instruction as well would send it.
    let mut program = sim_worker::program();
    program.code.truncate(2);
    program.code.extend([
        Op::PushBytes(2),
        Op::ServiceRequest { service: 0x22 },
        Op::PushBytes(1),
        Op::ServiceRequest { service: 0x22 },
    ]);
    program.constants.push(vec![0x01, 0x20]);
    program.sections = vec![diag_ir::Section {
        start_pc: 0,
        end_pc: 5,
        interruptible: diag_ir::Interruptible::No,
        idempotency: diag_ir::Idempotency::Safe,
        expected_millis: 0,
    }];
    let acquisition = sim_worker::document(&program);
    let reply = put_document(addr, &cookie, &acquisition).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    sim.delay_answer("001", &[0x22, 0xF1, 0x90], 20);
    sim.delay_answer("002", &[0x22, 0x01, 0x20], 20);
    // The agent's log says when it has the cancel.
    sim.log_attempts();
    let mut agent = lab.connected_agent(&sim).await;
    let job = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    lab.until("the run to wait for the VIN", &mut agent, || async {
        lab.event_states(&job).await == ["received", "running"] && sim.sent("uds 22 F190")
    })
    .await;

    cancel(&lab, &cookie, &job).await;
    let log = agent.log.clone();
    lab.until("the agent to take the cancel", &mut agent, || async {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("the operator cancelled the job")
    })
    .await;
    assert_eq!(
        sim.requests(),
        ["uds 22 F190"],
        "the cancel reached the agent after the section's first read"
    );

    lab.until(
        "the section's second read to be sent",
        &mut agent,
        || async { sim.sent("uds 22 0120") },
    )
    .await;
    let read = exchange(addr, &raw_get(addr, &job_read::path(&job), Some(&cookie))).await;
    assert_eq!(read.status, 200, "{} {}", read.head, read.body);
    assert_eq!(json(&read)["state"], "cancelRequested", "{}", read.body);
    assert_eq!(lab.event_states(&job).await, ["received", "running"]);

    assert_eq!(
        lab.until_failed(&job, &mut agent).await,
        ("cancelled".to_owned(), String::new(), String::new())
    );
    assert_eq!(
        lab.event_states(&job).await,
        ["received", "running", "cancelled"]
    );
    assert_eq!(sim.requests(), ["uds 22 F190", "uds 22 0120"]);
    assert_eq!(lab.result_rows(&job).await, 0);

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// A job that waits for on-site approval is cancelled through the Web API (design 6.3, ADR-564,
/// ADR-568): it leaves the waiting set and ends `cancelled` with nothing sent to the vehicle.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_waiting_for_on_site_approval_cancelled_through_the_web_api_ends_cancelled() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let acquisition = sim_worker::document(&sim_worker::program());
    let reply = put_document(addr, &cookie, &acquisition).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    sqlx::query("UPDATE confirmation_defaults SET level = 'onSiteApproval' WHERE kind = 'acquire'")
        .execute(&lab.world.pool)
        .await
        .unwrap();
    // The agent's log says when the job waits.
    sim.log_attempts();
    let mut agent = lab.connected_agent(&sim).await;
    let job = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    let log = agent.log.clone();
    lab.until("the job to wait for approval", &mut agent, || async {
        lab.event_states(&job).await == ["received"]
            && std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("the job waits for on-site approval")
    })
    .await;

    cancel(&lab, &cookie, &job).await;
    assert_eq!(
        lab.until_failed(&job, &mut agent).await,
        ("cancelled".to_owned(), String::new(), String::new())
    );
    assert_eq!(lab.event_states(&job).await, ["received", "cancelled"]);
    assert_eq!(sim.requests(), Vec::<String>::new());

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// A job that waits for on-site approval is approved as the page at the vehicle does it (design
/// 6.3, ADR-559, ADR-579): the token and the port come from the server, the decision goes to the
/// agent's loopback listener with the server's origin, and the job then runs. The installation
/// file's `local_port` is changed after registration, and the listener stays on the registered
/// one (ADR-578).
#[tokio::test(flavor = "multi_thread")]
async fn a_job_approved_on_site_through_the_agents_listener_completes() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let acquisition = sim_worker::document(&sim_worker::program());
    let reply = put_document(addr, &cookie, &acquisition).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    sqlx::query("UPDATE confirmation_defaults SET level = 'onSiteApproval' WHERE kind = 'acquire'")
        .execute(&lab.world.pool)
        .await
        .unwrap();
    let registered: u16 = lab
        .world
        .sql("SELECT approval_port::text FROM agents")
        .await
        .parse()
        .unwrap();
    let installed = agent::install(lab.env.home.path(), addr.port());
    assert_ne!(installed, registered);
    let mut agent = lab.connected_agent(&sim).await;
    let job = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    let log = agent.log.clone();
    lab.until("the agent to listen for approval", &mut agent, || async {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("listening for on-site approval")
    })
    .await;
    assert_eq!(sim.requests(), Vec::<String>::new());

    let origin = ngr_local_guard::pinned_origin(addr.port());
    let choice = serde_json::json!({ "decision": "approve" }).to_string();
    let issued = exchange(
        addr,
        &format!(
            "POST /api/v1/jobs/{job}/on-site-approval-token HTTP/1.1\r\n{}\r\nOrigin: {origin}\r\n\
             Cookie: {cookie}\r\nContent-Type: application/json\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{choice}",
            host_header(addr),
            choice.len()
        ),
    )
    .await;
    assert_eq!(issued.status, 200, "{} {}", issued.head, issued.body);
    let issued = json(&issued);
    let port = u16::try_from(issued["approvalPort"].as_u64().unwrap()).unwrap();
    assert_eq!(port, registered);
    assert!(
        agent
            .log_text()
            .contains("local_port is not the registered one")
    );
    // The listener is up, on the registered port alone.
    let unused = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, installed));
    tokio::net::TcpStream::connect(unused)
        .await
        .expect_err("nothing listens on the installation file's present port");
    let listener = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let body = serde_json::json!({ "token": issued["token"] }).to_string();
    let reply = exchange(
        listener,
        &format!(
            "POST /v1/jobs/{job}/on-site-decision HTTP/1.1\r\n{}\r\nOrigin: {origin}\r\n\
             Ngr-Request: 1\r\nContent-Type: application/json\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            host_header(listener),
            body.len()
        ),
    )
    .await;
    assert_eq!(reply.status, 204, "{} {}", reply.head, reply.body);
    lab.until_completed(&job, &mut agent).await;

    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// The acquisition with its reads declared safe to repeat and interruptible, so that a run that
/// stops between them leaves a journal a resume would go on from.
fn safe_acquisition() -> Vec<u8> {
    let mut program = sim_worker::program();
    program.sections = vec![diag_ir::Section {
        start_pc: 0,
        end_pc: u32::try_from(program.code.len()).unwrap(),
        interruptible: diag_ir::Interruptible::Yes,
        idempotency: diag_ir::Idempotency::Safe,
        expected_millis: 0,
    }];
    sim_worker::document(&program)
}

/// An agent killed while a job runs, with its worker, is started again: its `connect` finds the job
/// in its received-jobs ledger, goes on from the job's journal in the default journal directory
/// (nothing tells it where that is) and the job completes with its result (design 5.3, 5.6, 8.2.5;
/// ADR-513). The ECU keeps the first VIN read of the acquisition pending, so the run has begun, with
/// its run start journaled, and waits when the agent is killed; the read is not held again. The
/// acquisition's reads are declared safe to repeat, so the restarted run starts again from its first
/// instruction, from a journal that is clean (a plain start); the same program without that
/// declaration ends `needsOnSiteRecovery` (an unconfirmed request) after the same kill. A checkpoint
/// resume is not covered end to end here.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_job_goes_on_from_its_journal_when_the_agent_is_killed_and_started_again() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    // A run that was cut off is a plain start: it goes on from its journal by running the program
    // again from its first instruction.
    let acquisition = safe_acquisition();
    let reply = put_document(addr, &cookie, &acquisition).await;
    assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    // The next read of the VIN gets a long run of response-pending answers.
    sim.delay_answer("001", &[0x22, 0xF1, 0x90], 300);
    let mut agent = lab.connected_agent(&sim).await;
    let job = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    // The run has begun and is waiting for the VIN: the server has `running`, and the worker has
    // sent the read.
    lab.until("the run to wait for the VIN", &mut agent, || async {
        lab.event_states(&job).await == ["received", "running"] && sim.sent("uds 22 F190")
    })
    .await;
    let state = lab.env.state.path();
    let journal = state.join("journal").join(format!("{job}.g1.journal"));
    assert!(journal.is_file(), "the run left no journal");
    // The ledger file the agent keeps for the job is there and holds a record.
    let ledger_size: u64 = std::fs::read_dir(state.join("registration"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with(".received-jobs.v1")
        })
        .map(|entry| entry.metadata().unwrap().len())
        .sum();
    assert!(ledger_size > 0, "the received-jobs ledger holds no record");

    agent.kill_group();
    lab.until_disconnected().await;
    // What the killed run left: the journal of the job, as the second run must find it.
    let before = std::fs::read(&journal).unwrap();

    // Started again, the agent takes the job from its ledger and runs it on from the journal.
    let mut agent = lab.start_agent(&sim);
    lab.until_completed(&job, &mut agent).await;
    // A job whose run had begun gets no second `received`, and each run reports `running`.
    assert_eq!(
        lab.event_states(&job).await,
        ["received", "running", "running", "completed"]
    );
    // The second run went on in the journal the first one left, at the same path: that file starts
    // with the bytes the kill left and holds more, since the restart counts its resume in the
    // journal and then journals its run. A run that looked elsewhere, or began afresh, could not
    // have added to it.
    let after = std::fs::read(&journal).unwrap();
    assert!(
        after.len() > before.len() && after.starts_with(&before),
        "the journal was {} bytes after the kill and {} after the restart, and not an extension",
        before.len(),
        after.len()
    );
    let mut vin = vec![0x62, 0xF1, 0x90];
    vin.extend_from_slice(VIN.as_bytes());
    let acquired = lab.result(&job, &mut agent).await;
    assert_eq!(
        acquired.stack,
        [Value::Bytes(vin), Value::Bytes(vec![0x7F, 0x22, 0x31])]
    );
    assert_eq!(lab.created_rows(&job).await, "1");
    let status = agent.stop().await;
    assert_eq!(status, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// How much longer than its wait a reconnection attempt may come after the refused attempt before
/// it: for the agent to see the stand-in's close, its timer to fire and, for the last one, the
/// connection to be made and seen by the hub.
const ATTEMPT_SLACK: Duration = Duration::from_millis(750);

/// An agent whose server is stopped comes back after the waits of its backoff with jitter, and a
/// job it runs while the server is away ends once, with the state the agent reported, and is not
/// sent again (design 5.3; ADR-520). The server is stopped as a restart stops it, and while it is
/// away a stand-in on its port closes each connection as it arrives:
///
/// - With no job, the server stays away for three attempts. The first comes no sooner than 50
///   percent of 1 s after the stop, the next two after a wait of 50 to 100 percent of 2 s and then
///   of 4 s, and the agent connects to the server started again after a wait of 50 to 100 percent
///   of 8 s. Each of those waits is timed from the refused attempt before it, which the stand-in
///   closes as it arrives: the agent times its wait from the end of that attempt, so the interval
///   holds the wait and little else. The first has no upper bound, since it also holds the
///   server's stop and the close handshake, which are not the agent's wait.
/// - An acquisition job is cut off while the ECU keeps its VIN read pending, and the server comes
///   back only once the program has sent its last read. The job ends `completed`, with each of its
///   events stored once, one delivery and one VIN read.
/// - A configuration write job is cut off while the ECU keeps its write pending, and the server
///   comes back once the program has read the coding back. It ends the same way, the write sent
///   once and the coding changed.
///
/// The agent is started again between the parts, gracefully, so that each part starts from the
/// first delay: the delay goes back to it only after a connection lived 60 seconds.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_comes_back_after_jittered_waits_and_its_jobs_cut_off_end_once() {
    let sim = Sim::new().await;
    let mut lab = Lab::new().await;
    let addr = lab.addr();
    let cookie = login(addr, "alice").await;
    let acquisition = sim_worker::document(&sim_worker::program());
    let coding = fictional_ecm::coding_document();
    for bytes in [&acquisition, &coding] {
        let reply = put_document(addr, &cookie, bytes).await;
        assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    }

    // The waits: three refused attempts, then the server is back for the fourth.
    sim.log_attempts();
    let mut agent = lab.connected_agent(&sim).await;
    let (stopped, stand_in) = lab.stop_server().await;
    lab.until("three refused attempts", &mut agent, || async {
        stand_in.arrivals().len() >= 3
    })
    .await;
    let mut attempts = stand_in.arrivals();
    let bound = stand_in.bound_at;
    lab.start_server(stand_in).await;
    lab.until("the agent to connect again", &mut agent, || async {
        lab.is_connected().await
    })
    .await;
    let connected = Instant::now();
    let timeline = bound.timeline(stopped, &attempts, connected, &agent.log_text());
    attempts.push(connected);
    assert_eq!(
        attempts.len(),
        4,
        "the stand-in saw {attempts:?}\n{timeline}"
    );
    // The first attempt's wait began when the agent saw the server's close, after the stop.
    let first = attempts[0] - stopped;
    assert!(
        first >= Duration::from_secs(1) / 2,
        "the first attempt came {first:?} after the stop; the stand-in listened from {}\n\
         {timeline}",
        bound.stamp(bound.at),
    );
    let delays = [2, 4, 8].map(Duration::from_secs);
    let mut waits = Vec::new();
    for (pair, delay) in attempts.windows(2).zip(delays) {
        let wait = pair[1] - pair[0];
        assert!(
            wait >= delay / 2 && wait <= delay + ATTEMPT_SLACK,
            "an attempt came {wait:?} after the one before it, for a delay of {delay:?}; the \
             stand-in listened from {} (an attempt before that went unrecorded and shifts the \
             delays)\n{timeline}",
            bound.stamp(bound.at),
        );
        waits.push(wait);
    }
    // Without the jitter each wait is the whole delay and more. With it, a gap reaches its delay
    // only when its draw lands within the gap's overhead (the agent seeing the close, its timer,
    // the next connect) of the top: for overheads of 100 ms each, all three draws doing so is a
    // chance of about one in eight thousand, and less where the overheads are smaller.
    assert!(
        waits.iter().zip(delays).any(|(wait, delay)| *wait < delay),
        "no wait was shorter than its delay: {waits:?}\n{timeline}"
    );
    assert_eq!(agent.stop().await, Some(0), "{}", agent.log_text());

    // The acquisition: the ECU answers the VIN read pending for about 4.5 s.
    sim.delay_answer("001", &[0x22, 0xF1, 0x90], 15);
    let mut agent = lab.connected_agent(&sim).await;
    // A restart ends the operator's sessions.
    let cookie = login(addr, "alice").await;
    let first = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    lab.until("the run to wait for the VIN", &mut agent, || async {
        lab.event_states(&first).await == ["received", "running"] && sim.sent("uds 22 F190")
    })
    .await;
    let (_, stand_in) = lab.stop_server().await;
    lab.until("the run's last read", &mut agent, || async {
        sim.requests().iter().any(|line| line == "uds 22 1234")
    })
    .await;
    lab.start_server(stand_in).await;
    lab.until_completed(&first, &mut agent).await;
    assert_eq!(
        lab.event_states(&first).await,
        ["received", "running", "completed"]
    );
    assert_eq!(lab.delivery_attempts(&first).await, 1);
    let mut vin = vec![0x62, 0xF1, 0x90];
    vin.extend_from_slice(VIN.as_bytes());
    let acquired = lab.result(&first, &mut agent).await;
    assert_eq!(
        acquired.stack,
        [Value::Bytes(vin), Value::Bytes(vec![0x7F, 0x22, 0x31])]
    );
    assert_eq!(sim.requests(), ["uds 22 F190", "uds 22 1234"]);
    assert_eq!(lab.created_rows(&first).await, "1");
    assert_eq!(agent.stop().await, Some(0), "{}", agent.log_text());

    // The write: the gateway's authentication, and the ECU answers the write pending for about
    // 4.5 s.
    fictional_ecm::send(
        &sim.control_dir(),
        "002",
        r#"{"command": "set_gateway_authentication", "authenticated": true}"#,
    );
    sim.delay_answer("003", &[0x2E, 0x01, 0x20], 15);
    let before_write = sim.requests().len();
    let mut agent = lab.connected_agent(&sim).await;
    let cookie = login(addr, "alice").await;
    let second = create(
        &lab,
        &cookie,
        "write",
        &request("writeSettings", &lab.agent_id, &coding),
    )
    .await;
    end_grace_period(&lab, &second).await;
    lab.until("the run to wait for the write", &mut agent, || async {
        sim.requests().iter().any(|line| line == "uds 2E 0120")
    })
    .await;
    let (_, stand_in) = lab.stop_server().await;
    lab.until("the coding to be read back", &mut agent, || async {
        sim.requests().len() == before_write + 6
    })
    .await;
    lab.start_server(stand_in).await;
    lab.until_completed(&second, &mut agent).await;
    assert_eq!(
        lab.event_states(&second).await,
        ["received", "running", "completed"]
    );
    assert_eq!(lab.delivery_attempts(&second).await, 1);
    assert_eq!(
        sim.requests().split_off(before_write),
        [
            "uds 22 0120",
            "uds 10 03",
            "uds 27",
            "uds 27",
            "uds 2E 0120",
            "uds 22 0120"
        ]
    );
    assert_eq!(sim.coding(), CODING_AFTER);
    assert_eq!(lab.created_rows(&second).await, "1");
    assert_eq!(agent.stop().await, Some(0), "{}", agent.log_text());
    lab.finish().await;
}

/// The agent's own link fails under two jobs (design 5.3, 13.4; ADR-522). Each job starts on a slow
/// link, every read and write to the server and to the object server held back by 100 ms. While
/// the ECU keeps one of the job's requests pending, the link to the server is cut: the open control
/// channel is reset, so the server drops the connection, and each reconnection is refused. The cut
/// is lifted only once the program has sent its last request, so the job ends while the agent is
/// cut off, and its end and its result travel over the slow link that is left.
///
/// - The acquisition job ends `completed`, with each of its events stored once, one delivery and
///   one VIN read.
/// - The configuration write job ends the same way, its write sent once and the coding changed.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_job_and_a_write_job_run_once_across_a_cut_and_a_slow_link() {
    let sim = Sim::new().await;
    let lab = Lab::new().await;
    let addr = lab.addr();
    let server_port = addr.port();
    let cookie = login(addr, "alice").await;
    let acquisition = sim_worker::document(&sim_worker::program());
    let coding = fictional_ecm::coding_document();
    for bytes in [&acquisition, &coding] {
        let reply = put_document(addr, &cookie, bytes).await;
        assert_eq!(reply.status / 100, 2, "{} {}", reply.head, reply.body);
    }
    let slow = "* delay 100\n";
    let cut = format!("* delay 100\n{server_port} cut\n");
    // The cut names the server's port, so the object server's link is only slow.
    assert_ne!(server_port, lab.object_port());

    // The acquisition: the ECU answers the VIN read pending for about 4.5 s.
    sim.delay_answer("001", &[0x22, 0xF1, 0x90], 15);
    let mut agent = lab.connected_agent(&sim).await;
    sim.set_faults(slow);
    let first = create(
        &lab,
        &cookie,
        "acquire",
        &request("acquire", &lab.agent_id, &acquisition),
    )
    .await;
    lab.until("the run to wait for the VIN", &mut agent, || async {
        lab.event_states(&first).await == ["received", "running"] && sim.sent("uds 22 F190")
    })
    .await;
    sim.set_faults(&cut);
    lab.until_disconnected().await;
    lab.until("the run's last read", &mut agent, || async {
        sim.requests().iter().any(|line| line == "uds 22 1234")
    })
    .await;
    assert!(!lab.is_connected().await, "the cut kept the agent away");
    sim.set_faults(slow);
    lab.until_completed(&first, &mut agent).await;
    assert_eq!(
        lab.event_states(&first).await,
        ["received", "running", "completed"]
    );
    assert_eq!(lab.delivery_attempts(&first).await, 1);
    let mut vin = vec![0x62, 0xF1, 0x90];
    vin.extend_from_slice(VIN.as_bytes());
    let acquired = lab.result(&first, &mut agent).await;
    assert_eq!(
        acquired.stack,
        [Value::Bytes(vin), Value::Bytes(vec![0x7F, 0x22, 0x31])]
    );
    assert_eq!(sim.requests(), ["uds 22 F190", "uds 22 1234"]);
    assert_eq!(lab.created_rows(&first).await, "1");

    // The write: the gateway's authentication, and the ECU answers the write pending for about
    // 4.5 s.
    sim.set_faults("");
    fictional_ecm::send(
        &sim.control_dir(),
        "002",
        r#"{"command": "set_gateway_authentication", "authenticated": true}"#,
    );
    sim.delay_answer("003", &[0x2E, 0x01, 0x20], 15);
    let before_write = sim.requests().len();
    sim.set_faults(slow);
    let second = create(
        &lab,
        &cookie,
        "write",
        &request("writeSettings", &lab.agent_id, &coding),
    )
    .await;
    end_grace_period(&lab, &second).await;
    lab.until("the run to wait for the write", &mut agent, || async {
        lab.event_states(&second).await == ["received", "running"]
            && sim.requests().iter().any(|line| line == "uds 2E 0120")
    })
    .await;
    sim.set_faults(&cut);
    lab.until_disconnected().await;
    lab.until("the coding to be read back", &mut agent, || async {
        sim.requests().len() == before_write + 6
    })
    .await;
    assert!(!lab.is_connected().await, "the cut kept the agent away");
    sim.set_faults(slow);
    lab.until_completed(&second, &mut agent).await;
    assert_eq!(
        lab.event_states(&second).await,
        ["received", "running", "completed"]
    );
    assert_eq!(lab.delivery_attempts(&second).await, 1);
    assert_eq!(
        sim.requests().split_off(before_write),
        [
            "uds 22 0120",
            "uds 10 03",
            "uds 27",
            "uds 27",
            "uds 2E 0120",
            "uds 22 0120"
        ]
    );
    assert_eq!(sim.coding(), CODING_AFTER);
    assert_eq!(lab.created_rows(&second).await, "1");
    sim.set_faults("");
    assert_eq!(agent.stop().await, Some(0), "{}", agent.log_text());
    lab.finish().await;
}
