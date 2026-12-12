//! `ngr-agent connect` against a real local-profile server (design 5.3, 6.4, 13.3, ADR-466,
//! ADR-468, ADR-471): the agent binary registers and connects as a process with the plain-file key
//! store and its own state directory, and the server runs in the test's process over a throwaway
//! PostgreSQL. The test is the server's side of the control channel: it sends signed job commands
//! through the hub and reads the agent's answers from the hub's inbox.
//!
//! The agent has no job runner behind the session yet, so a verified command is acknowledged and
//! dropped (`LogIntake`); the answers are the observable behaviour. After `commandAck` the agent
//! sends the `received` event it recorded in its outbox (design 5.3, ADR-478). A test that holds
//! the hub's inbox itself reads those events and acknowledges none, so the agent sends them again
//! at every connection; with the delivery queue on, the server stores each event once and
//! acknowledges it after the commit (ADR-479), which the last test follows through a kill and a
//! restart of the agent.
//!
//! A release agent has no plain-file store, so this module is compiled in debug builds only. The
//! stop signal is SIGINT on Unix; elsewhere the child is killed and its exit status is not
//! asserted.

use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ngr_server_harness::http::post_job;
use server::config::Http;
use server::hub::Inbound;
use server::job_queue::{EventCounts, Settings};
use server::{Hub, Server};
use shared_proto::{
    AgentEventKind, AgentEventMessage, AgentId, AgentMessage, INSTRUCTION_VERSION,
    InstructionRejectReason, JobId, JobInstruction, JobKind, VciId, Vin,
};
use tokio::sync::mpsc::Receiver;

use crate::agent_register::{AgentEnv, fingerprint, run, text};
use crate::jobs::{add_user, hold_named, login, password};
use crate::redeem::World;
use crate::serving::Running;

const LIMIT: Duration = Duration::from_secs(30);
const JOB_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f";
/// A second job, for a test that needs a command that is not a redelivery of `JOB_ID`.
const OTHER_JOB_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d50";

/// A world with a registered agent, a server whose hub the test holds and the agent's surroundings.
struct Fixture {
    world: World,
    server: Option<Running>,
    hub: Hub,
    /// The test's side of the inbox; `None` when the delivery queue holds it.
    inbox: Option<Receiver<Inbound>>,
    env: AgentEnv,
    agent_id: String,
    /// What the delivery queue has done with the agent's events (the queue is on).
    counts: Arc<EventCounts>,
}

impl Fixture {
    async fn new() -> Fixture {
        Fixture::with_queue(false).await
    }

    /// With `queue` the server's delivery queue is on and the test takes no inbox.
    async fn with_queue(queue: bool) -> Fixture {
        Fixture::build(queue, false).await
    }

    /// With the delivery queue on, and `alice` a local user with the role worker, who can sign in
    /// and create jobs.
    async fn with_local_user() -> Fixture {
        Fixture::build(true, true).await
    }

    async fn build(queue: bool, local_user: bool) -> Fixture {
        let world = World::new().await;
        if local_user {
            let hash = server::local_user::Hasher::new()
                .hash(password().to_owned())
                .await
                .unwrap();
            add_user(&world.pool, "alice", &["worker"], &hash).await;
        } else {
            world.add_operator("alice").await;
        }
        let http = Http {
            port: 0,
            shutdown_grace_secs: 2,
        };
        let server = Server::bind(
            &http,
            world.pg.pool_connected().await,
            Arc::clone(&world.key),
        )
        .await
        .unwrap();
        let hub = server.hub();
        let counts = Arc::new(EventCounts::default());
        let (server, inbox) = if queue {
            let settings = Settings {
                period: Duration::from_millis(50),
                lease: LIMIT,
                passes: None,
                events: Some(Arc::clone(&counts)),
            };
            (server.with_job_queue(settings), None)
        } else {
            (server, Some(hub.inbox().expect("the inbox is taken once")))
        };
        let server = Running::spawn(server);
        let env = AgentEnv::new();
        let fingerprint = fingerprint(&env).await;
        let request =
            server::registration::IssueRequest::new("alice", "Bench PC", &fingerprint, None)
                .unwrap();
        let issued = server::registration::issue(&world.pool, &request)
            .await
            .unwrap();
        // The installation file names the server (ADR-494); `connect` reads it too.
        env.install(server.addr.port());
        let args: Vec<String> = [
            "register",
            "--mode",
            "user",
            "--server-key",
            &issued.server_key_id,
        ]
        .map(str::to_owned)
        .to_vec();
        let output = run(env.command(&args), issued.code.as_str().to_owned()).await;
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let agent_id = world.sql("SELECT id::text FROM agents").await;
        Fixture {
            world,
            server: Some(server),
            hub,
            inbox,
            env,
            agent_id,
            counts,
        }
    }

    /// Starts `ngr-agent connect`, its operational log going to a file for a failure's message.
    fn start_agent(&self) -> Agent {
        let log = self.env.home.path().join("connect.log");
        let stderr = std::fs::File::create(&log).unwrap();
        let args: Vec<String> = ["connect", "--mode", "user"].map(str::to_owned).to_vec();
        let child = self
            .env
            .command_offering("vci-a", &args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap();
        Agent::alone(child, log)
    }

    fn is_connected(&self) -> bool {
        self.hub
            .connected()
            .iter()
            .any(|(agent, _)| agent.0 == self.agent_id)
    }

    async fn wait_connected(&self, mut agent: Option<&mut Agent>, connected: bool) {
        let deadline = Instant::now() + LIMIT;
        while self.is_connected() != connected {
            let log = agent.as_ref().map(|agent| agent.log_text());
            assert!(
                Instant::now() < deadline,
                "connected should become {connected}; the agent says:\n{log:?}"
            );
            if let Some(agent) = agent.as_deref_mut()
                && let Some(status) = agent.child.as_mut().unwrap().try_wait().unwrap()
            {
                panic!("the agent exited ({status}):\n{}", agent.log_text());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A job command for this agent, signed by the server's instruction key; `forge` flips a byte
    /// of the envelope after signing.
    async fn signed_job(&self, forge: bool) -> String {
        STANDARD.encode(self.envelope(JOB_ID, forge).await)
    }

    /// The envelope of the instruction of job `job_id`; `forge` flips its last byte.
    async fn envelope(&self, job_id: &str, forge: bool) -> Vec<u8> {
        let owner = self.owner_id().await;
        self.envelope_for(job_id, &owner, forge).await
    }

    /// The agent's registered owner: the operator ID its gate accepts on a personal preset.
    async fn owner_id(&self) -> String {
        sqlx::query_scalar("SELECT owner_id::text FROM agents WHERE id = $1::uuid")
            .bind(&self.agent_id)
            .fetch_one(&self.world.pool)
            .await
            .unwrap()
    }

    /// A second operator of the agent's tenant, who is not its owner; returns the ID.
    async fn add_second_operator(&self) -> String {
        sqlx::query_scalar(
            "INSERT INTO operators (id, tenant_id, subject, display_name) \
             SELECT gen_random_uuid(), tenant_id, 'bob', 'operator' FROM agents \
             WHERE id = $1::uuid RETURNING id::text",
        )
        .bind(&self.agent_id)
        .fetch_one(&self.world.pool)
        .await
        .unwrap()
    }

    /// The envelope of the instruction of job `job_id` made out for `operator`.
    async fn envelope_for(&self, job_id: &str, operator: &str, forge: bool) -> Vec<u8> {
        let instruction = JobInstruction {
            version: INSTRUCTION_VERSION,
            job_id: JobId(job_id.to_owned()),
            ownership_generation: 1,
            agent_id: AgentId(self.agent_id.clone()),
            operator_id: operator.to_owned(),
            kind: JobKind::RunSequence,
            vci: VciId("vci-a".to_owned()),
            vin: Some(Vin("VIN-UNDER-TEST".to_owned())),
            document_hashes: vec![],
            artifact_hash: None,
            intended_software_version: None,
            plan_hash: None,
            // The real agent judges the deadline by its clock (ADR-486): issued now, due within
            // the hour the job row gives.
            issued_at: now_secs(),
            start_deadline: now_secs() + 3_600,
        };
        let mut envelope = self.world.key.seal(&instruction).await.unwrap();
        if forge {
            *envelope.last_mut().unwrap() ^= 1;
        }
        envelope
    }

    /// A job row for this agent holding `envelope`, signed under the server's active key.
    async fn add_job(&self, id: &str, order: i64, envelope: &[u8]) {
        let owner = self.owner_id().await;
        self.add_job_of(id, order, envelope, &owner).await;
    }

    /// A job row of `operator` (an operator of the agent's tenant) for this agent.
    async fn add_job_of(&self, id: &str, order: i64, envelope: &[u8], operator: &str) {
        sqlx::query(
            "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
                 confirmation_level, start_deadline, signed_job, signing_key_id, created_at, \
                 idempotency_key) \
             SELECT a.tenant_id, $2::uuid, 'runSequence', a.id, o.id, 'vci-a', 'notifyOnly', \
                 now() + interval '1 hour', $4, $5, now() - interval '1 hour' + $3 * interval '1 second', \
                 $2 \
             FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id \
             WHERE a.id = $1::uuid AND o.id = $6::uuid",
        )
        .bind(&self.agent_id)
        .bind(id)
        .bind(order)
        .bind(envelope)
        .bind(self.world.key.key_id())
        .bind(operator)
        .execute(&self.world.pool)
        .await
        .unwrap();
    }

    /// Waits until the job's row reads `expected`: state, failure code, detail, delivered.
    async fn until_job(&self, id: &str, expected: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let now: String = sqlx::query_scalar(
                "SELECT concat_ws('|', state, coalesce(failure_code, ''), \
                     coalesce(failure_detail, ''), (delivered_at IS NOT NULL)::text) \
                 FROM jobs WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&self.world.pool)
            .await
            .unwrap();
            if now == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the job reads {now}, not {expected}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the job is delivered (the delivery time is set), whatever state it is in: the
    /// agent's intake ends a job of these tests (it names no document) as soon as it has taken it.
    async fn until_delivered(&self, id: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let delivered: bool =
                sqlx::query_scalar("SELECT delivered_at IS NOT NULL FROM jobs WHERE id = $1::uuid")
                    .bind(id)
                    .fetch_one(&self.world.pool)
                    .await
                    .unwrap();
            if delivered {
                return;
            }
            assert!(Instant::now() < deadline, "the job was not delivered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the agent's report of the job has been applied: the job carries its time.
    async fn until_stamped(&self, id: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let stamped: bool = sqlx::query_scalar(
                "SELECT last_reported_at IS NOT NULL FROM jobs WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&self.world.pool)
            .await
            .unwrap();
            if stamped {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no report of the job was applied"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the job is delivered and ended as failed: the agent's intake refuses the job
    /// of these tests, which names no document, after its `received` event (ADR-511 item 3).
    async fn until_refused_by_the_intake(&self, id: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let ended: bool = sqlx::query_scalar(
                "SELECT state = 'failed' AND delivered_at IS NOT NULL FROM jobs \
                 WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&self.world.pool)
            .await
            .unwrap();
            if ended {
                return;
            }
            assert!(Instant::now() < deadline, "the intake did not end the job");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The next message must be the agent's `failed` event with the failure code
    /// `instructionRejected` of `job` with number `seq`: the intake's refusal of a job that names
    /// no document.
    async fn expect_rejected_of(&mut self, seq: u64, job: &str) {
        match self.next().await.message {
            AgentMessage::AgentEvent(AgentEventMessage {
                seq: Some(got),
                event:
                    AgentEventKind::JobState {
                        job_id,
                        state,
                        failure_code,
                        ..
                    },
                ..
            }) => {
                assert_eq!(
                    (
                        got,
                        job_id.0.as_str(),
                        state.as_str(),
                        failure_code.as_deref()
                    ),
                    (seq, job, "failed", Some("instructionRejected"))
                );
            }
            other => panic!("the refusal {seq} expected, got {other:?}"),
        }
    }

    /// The next message must be the agent's `received` event of `JOB_ID` with number `seq`.
    async fn expect_received(&mut self, seq: u64) {
        self.expect_received_of(seq, JOB_ID).await;
    }

    /// The next message must be the agent's `received` event of `job` with number `seq`.
    async fn expect_received_of(&mut self, seq: u64, job: &str) {
        match self.next().await.message {
            AgentMessage::AgentEvent(AgentEventMessage {
                seq: Some(got),
                event: AgentEventKind::JobState { job_id, state, .. },
                ..
            }) => {
                assert_eq!(
                    (got, job_id.0.as_str(), state.as_str()),
                    (seq, job, "received")
                );
            }
            other => panic!("the received event {seq} expected, got {other:?}"),
        }
    }

    /// How many records the agent's outcome record holds: an `ended` and a `reported` for each job
    /// it has ended and appended. The file is the header's frame and one frame per record after
    /// the magic and the version; `0` while there is no file.
    fn outcome_records(&self) -> usize {
        let path = self
            .env
            .state
            .path()
            .join("registration")
            .join(format!("{}.outcomes.v1", self.agent_id));
        let Ok(bytes) = std::fs::read(path) else {
            return 0;
        };
        let mut offset = 12;
        let mut frames: usize = 0;
        while let Some(head) = bytes.get(offset..offset + 8) {
            let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
            if bytes.len() < offset + 8 + len {
                break;
            }
            offset += 8 + len;
            frames += 1;
        }
        frames.saturating_sub(1)
    }

    /// Waits until the agent's outcome record holds the `ended` and the `reported` of `jobs`
    /// jobs: their end is in the outbox and recorded as such, so a kill now leaves nothing owed
    /// for the restart to append again.
    async fn until_reported(&self, jobs: usize) {
        let deadline = Instant::now() + LIMIT;
        while self.outcome_records() != 2 * jobs {
            assert!(
                Instant::now() < deadline,
                "the outcome record holds {} records, not {}",
                self.outcome_records(),
                2 * jobs
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The size of the agent's outbox file, which goes back to its header alone once every event
    /// is acknowledged (the file is rewritten without them); `None` while it cannot be read.
    fn outbox_len(&self) -> Option<u64> {
        let path = self
            .env
            .state
            .path()
            .join("outbox")
            .join(format!("{}.outbox", self.agent_id));
        std::fs::metadata(path).ok().map(|meta| meta.len())
    }

    /// Waits until the outbox file has `len` bytes: the agent has read the acknowledgement.
    async fn until_outbox_len(&self, len: u64) {
        let deadline = Instant::now() + LIMIT;
        while self.outbox_len() != Some(len) {
            assert!(
                Instant::now() < deadline,
                "the outbox is {:?} bytes, not {len}",
                self.outbox_len()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The stored events: `seq:state` of the text each carries, in order, and the cursor.
    async fn stored_events(&self) -> (Vec<String>, i64) {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT seq, body FROM agent_events WHERE agent_id = $1::uuid ORDER BY seq",
        )
        .bind(&self.agent_id)
        .fetch_all(&self.world.pool)
        .await
        .unwrap();
        let cursor = sqlx::query_scalar(
            "SELECT coalesce((SELECT last_seq FROM agent_event_cursor WHERE agent_id = $1::uuid), -1)",
        )
        .bind(&self.agent_id)
        .fetch_one(&self.world.pool)
        .await
        .unwrap();
        let shown = rows
            .into_iter()
            .map(|(seq, body)| {
                let event: serde_json::Value = serde_json::from_str(&body).unwrap();
                format!(
                    "{seq}:{}:{}",
                    event["jobId"].as_str().unwrap(),
                    event["state"].as_str().unwrap()
                )
            })
            .collect();
        (shown, cursor)
    }

    /// The agent's next message past its `reconcile`, which it sends once per connection (ADR-520
    /// item 3) and which [`Fixture::next_any`] reads.
    async fn next(&mut self) -> Inbound {
        loop {
            let next = self.next_any().await;
            if !matches!(next.message, AgentMessage::Reconcile { .. }) {
                return next;
            }
        }
    }

    /// The capabilities report the hub holds for the agent's current connection, once there is one.
    async fn capabilities(&self) -> std::sync::Arc<shared_proto::CapabilitiesReport> {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some((_, _, report)) = self
                .hub
                .reports()
                .into_iter()
                .find(|(agent, _, _)| agent.0 == self.agent_id)
            {
                return report;
            }
            assert!(
                Instant::now() < deadline,
                "the agent sent no capabilities report"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The agent's next message, whatever it is.
    async fn next_any(&mut self) -> Inbound {
        tokio::time::timeout(
            LIMIT,
            self.inbox
                .as_mut()
                .expect("the test holds the inbox")
                .recv(),
        )
        .await
        .expect("the agent answers")
        .expect("the inbox stays open")
    }
}

/// The `connect` process; it is killed when dropped, so a failed test leaves none behind.
pub(crate) struct Agent {
    pub(crate) child: Option<Child>,
    pub(crate) log: std::path::PathBuf,
    /// The agent leads a process group of its own, which holds its worker: on Unix a drop and
    /// [`Agent::kill_group`] signal the group, and [`Agent::stop`] sends SIGINT to the agent; on
    /// Windows the agent and its worker are in [`Agent::job`] as well, which a drop and
    /// [`Agent::kill_group`] terminate, and [`Agent::stop`] sends Ctrl-Break to the group.
    leads_group: bool,
    #[cfg(windows)]
    job: Option<group::Job>,
}

/// Sends SIGKILL to the process group `pid` leads.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "libc FFI with no safe std equivalent: `killpg` sends a signal (ADR-502)"
)]
fn kill_process_group(pid: u32) -> std::io::Result<()> {
    let group = i32::try_from(pid).expect("a process ID fits in pid_t");
    // SAFETY: `killpg` takes a process group ID and a signal number and touches no memory.
    if unsafe { libc::killpg(group, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The Windows side of an agent that leads its process group: a kill-on-close job object that
/// holds the agent and the workers it starts, and the Ctrl-Break that stops the agent.
#[cfg(windows)]
pub(crate) mod group {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// `CREATE_NEW_PROCESS_GROUP`: the child leads a process group of its own, the target a
    /// Ctrl-Break can be sent to without reaching the test process.
    pub(crate) const NEW_PROCESS_GROUP: u32 =
        windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    /// A job object that holds an agent and its workers; closing it ends them all.
    pub(crate) struct Job(HANDLE);

    // SAFETY: the handle is a kernel object handle, usable from any thread.
    #[expect(
        unsafe_code,
        reason = "a Win32 handle is a raw pointer, which is not `Send` by itself (ADR-502)"
    )]
    unsafe impl Send for Job {}

    impl Job {
        /// A kill-on-close job object holding `child`. The child is assigned right after its
        /// start: it starts its worker only for a job, long after this, so the worker is created
        /// in the job too.
        #[expect(
            unsafe_code,
            reason = "creates a kill-on-close Win32 job object and assigns the agent to it (ADR-502)"
        )]
        pub(crate) fn holding(child: &Child) -> std::io::Result<Job> {
            let info_size =
                u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .expect("a Win32 limit-information structure is a few hundred bytes");
            // SAFETY: plain Win32 calls with valid arguments. `info` is a zeroed plain-data
            // structure of the size the call is told; the job handle is checked, and closed on
            // failure or by the drop.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = Job(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of!(info).cast(),
                    info_size,
                ) == 0
                    || AssignProcessToJobObject(job.0, child.as_raw_handle()) == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        /// Ends every process in the job at once, as SIGKILL to a process group does.
        #[expect(
            unsafe_code,
            reason = "terminates the Win32 job object holding the agent and its worker (ADR-502)"
        )]
        pub(crate) fn terminate(&self) -> std::io::Result<()> {
            // SAFETY: the handle is open for the life of `self`.
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl Drop for Job {
        #[expect(
            unsafe_code,
            reason = "closes the Win32 job object handle, which ends what it still holds (ADR-502)"
        )]
        fn drop(&mut self) {
            // SAFETY: the handle is open and not used after this.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Sends Ctrl-Break to the process group `pid` leads, which shares the test's console.
    #[expect(
        unsafe_code,
        reason = "Win32 FFI with no safe std equivalent: sends a console control event (ADR-502)"
    )]
    pub(crate) fn ctrl_break(pid: u32) -> std::io::Result<()> {
        // SAFETY: the call takes an event and a process group ID and touches no memory of ours.
        if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Agent {
    /// An agent started as the test's direct child, in the test's process group.
    pub(crate) fn alone(child: Child, log: std::path::PathBuf) -> Agent {
        Agent {
            child: Some(child),
            log,
            leads_group: false,
            #[cfg(windows)]
            job: None,
        }
    }

    /// An agent started in a process group of its own (`process_group(0)` on Unix,
    /// [`group::NEW_PROCESS_GROUP`] on Windows), which on Windows this puts in a job object.
    pub(crate) fn leading_group(child: Child, log: std::path::PathBuf) -> Agent {
        #[cfg(windows)]
        let (child, job) = match group::Job::holding(&child) {
            Ok(job) => (child, job),
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                panic!("putting the agent in a job object failed: {error}");
            }
        };
        Agent {
            child: Some(child),
            log,
            leads_group: true,
            #[cfg(windows)]
            job: Some(job),
        }
    }

    pub(crate) fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Asks the agent to stop and waits for it to exit: SIGINT on Unix, Ctrl-C's counterpart
    /// Ctrl-Break on Windows for an agent that leads its group, a kill for any other agent there.
    /// The exit status is `None` where the stop is a kill.
    #[allow(
        unsafe_code,
        reason = "libc FFI with no safe std equivalent: `kill` sends a signal (ADR-502)"
    )]
    pub(crate) async fn stop(&mut self) -> Option<i32> {
        let child = self.child.as_mut().unwrap();
        #[cfg(unix)]
        {
            // SAFETY: `kill` takes a process ID and a signal number and touches no memory.
            let result = unsafe {
                libc::kill(
                    i32::try_from(child.id()).expect("a process ID fits an i32"),
                    libc::SIGINT,
                )
            };
            assert_eq!(result, 0);
        }
        #[cfg(windows)]
        if self.leads_group {
            group::ctrl_break(child.id()).unwrap();
        } else {
            child.kill().unwrap();
        }
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "the agent did not stop:\n{}",
                self.log_text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        self.child = None;
        let asked = cfg!(unix) || (cfg!(windows) && self.leads_group);
        asked.then(|| status.code().expect("exited, not killed"))
    }

    /// Kills the process at once (SIGKILL on Unix) and waits for it, so that it sends and writes
    /// nothing more.
    pub(crate) fn kill(&mut self) {
        let mut child = self.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Kills the process and everything it started and waits for it, as a power loss would:
    /// SIGKILL to its process group on Unix, the termination of its job object on Windows. The
    /// agent must have been started by [`Agent::leading_group`]. If the group cannot be ended
    /// the agent alone is killed and reaped before the test fails.
    pub(crate) fn kill_group(&mut self) {
        assert!(
            self.leads_group,
            "the agent was not started in a group of its own"
        );
        let mut child = self.child.take().unwrap();
        #[cfg(unix)]
        let ended = kill_process_group(child.id());
        #[cfg(windows)]
        let ended = self
            .job
            .as_ref()
            .expect("a group's agent has a job")
            .terminate();
        if let Err(error) = ended {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the kill of the agent's process group failed: {error}");
        }
        child.wait().unwrap();
    }

    pub(crate) fn running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| child.try_wait().unwrap().is_none())
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // A test that failed leaves neither the agent nor its worker running; the agent alone
            // is killed when its group cannot be.
            #[cfg(unix)]
            if self.leads_group && kill_process_group(child.id()).is_ok() {
                let _ = child.wait();
                return;
            }
            #[cfg(windows)]
            if let Some(job) = &self.job
                && job.terminate().is_ok()
            {
                let _ = child.wait();
                return;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The agent registers, connects, acknowledges a signed command and rejects a forged one by its
/// own gate, and a stop signal ends it with exit 0 and a connection the hub sees leave.
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_agent_connects_answers_commands_and_stops_on_a_signal() {
    let mut f = Fixture::new().await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    // A new agent holds no job and has appended nothing: its reconcile comes at once (ADR-520
    // item 3). Its capabilities report does not go through the inbox: the hub holds it for the
    // connection (ADR-521 item 5), and it lists the VCI the agent was given as loadable.
    match f.next_any().await.message {
        AgentMessage::Reconcile { held_jobs } => assert!(held_jobs.is_empty(), "{held_jobs:?}"),
        other => panic!("a reconcile expected, got {other:?}"),
    }
    let report = f.capabilities().await;
    assert_eq!(report.ir_schema_versions, [diag_ir::IR_SCHEMA_VERSION]);
    assert!(
        report
            .vcis
            .iter()
            .any(|vci| vci.vci_id == "vci-a" && vci.loadable),
        "{report:?}"
    );

    let good = f.signed_job(false).await;
    let sent = f
        .hub
        .send_job_command(&AgentId(f.agent_id.clone()), good)
        .unwrap();
    let answer = f.next().await;
    assert_eq!(answer.agent.0, f.agent_id);
    assert_eq!(answer.connection, sent.connection);
    match answer.message {
        AgentMessage::CommandAck { command_id } => assert_eq!(command_id, sent.command_id),
        other => panic!("commandAck expected, got {other:?}"),
    }
    // The agent recorded the command before it acknowledged it, and now sends the event, then
    // its intake's refusal of the job, which names no document (ADR-511).
    f.expect_received(1).await;
    f.expect_rejected_of(2, JOB_ID).await;

    let forged = f.signed_job(true).await;
    let sent = f
        .hub
        .send_job_command(&AgentId(f.agent_id.clone()), forged)
        .unwrap();
    match f.next().await.message {
        AgentMessage::CommandRejected { command_id, reason } => {
            assert_eq!(command_id, sent.command_id);
            assert_eq!(reason, InstructionRejectReason::BadSignature);
        }
        other => panic!("commandRejected expected, got {other:?}"),
    }
    // The agent is still connected after a refusal.
    assert!(f.is_connected());

    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }
    f.wait_connected(None, false).await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// The agent's `received` event follows `commandAck` with its outbox number, and the server, which
/// acknowledges no event yet, gets it again after a reconnection, before the next command's
/// answer and event (design 5.3, ADR-478). A redelivery of the first job is acknowledged by the
/// agent's ledger and adds no event, so the next job's events are numbers 3 and 4 (ADR-489). Each
/// job's `received` is followed by the intake's refusal of it, as the job names no document
/// (ADR-511).
#[tokio::test(flavor = "multi_thread")]
async fn the_received_event_follows_the_ack_and_is_sent_again_after_a_reconnect() {
    let mut f = Fixture::new().await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    let id = AgentId(f.agent_id.clone());
    let sent = f
        .hub
        .send_job_command(&id, f.signed_job(false).await)
        .unwrap();
    match f.next().await.message {
        AgentMessage::CommandAck { command_id } => assert_eq!(command_id, sent.command_id),
        other => panic!("commandAck expected, got {other:?}"),
    }
    f.expect_received(1).await;
    // The agent's intake refuses the job, which names no document, right after its `received`.
    f.expect_rejected_of(2, JOB_ID).await;

    // The connection ends; the agent connects again and sends the events that were not
    // acknowledged.
    assert!(f.hub.close_agent(&id, shared_proto::CLOSE_CODE_GOING_AWAY));
    f.wait_connected(Some(&mut agent), false).await;
    f.wait_connected(Some(&mut agent), true).await;
    f.expect_received(1).await;
    f.expect_rejected_of(2, JOB_ID).await;
    // The redelivery of the first job: acknowledged, with no event and no intake call.
    let sent = f
        .hub
        .send_job_command(&id, f.signed_job(false).await)
        .unwrap();
    match f.next().await.message {
        AgentMessage::CommandAck { command_id } => assert_eq!(command_id, sent.command_id),
        other => panic!("commandAck expected, got {other:?}"),
    }
    // Another job is new: its answer comes next, which a second event for the first job would
    // have preceded, and then its event.
    let other = STANDARD.encode(f.envelope(OTHER_JOB_ID, false).await);
    let sent = f.hub.send_job_command(&id, other).unwrap();
    match f.next().await.message {
        AgentMessage::CommandAck { command_id } => assert_eq!(command_id, sent.command_id),
        other => panic!("commandAck expected, got {other:?}"),
    }
    f.expect_received_of(3, OTHER_JOB_ID).await;
    f.expect_rejected_of(4, OTHER_JOB_ID).await;

    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// A stop of the server closes the connection; the agent stays up, retries, and stops on the
/// signal.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_the_server_closes_the_connection_and_the_agent_keeps_running() {
    let mut f = Fixture::new().await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;

    f.server.take().unwrap().finish().await;
    assert!(!f.is_connected(), "the server's stop ended the connection");
    // The session logs its first failed attempt and retries; it does not exit. The server's port
    // is free after the stop, so a parallel test may bind it and answer the agent with a refusal
    // (a warning of its own): either line, written after the stop, shows the retry.
    let stopped_at = agent.log_text().len();
    let retried = |log: &str| {
        log.get(stopped_at..).is_some_and(|after| {
            after.contains("control channel attempt failed")
                || after.contains("control channel refused")
        })
    };
    let deadline = Instant::now() + LIMIT;
    while !retried(&agent.log_text()) {
        assert!(Instant::now() < deadline, "no retry:\n{}", agent.log_text());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(agent.running(), "the agent exited:\n{}", agent.log_text());
    assert!(!f.is_connected());

    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }
    f.world.finish().await;
}

/// A stored envelope with one flipped byte is delivered by the queue; the agent's own gate refuses
/// it with the bad-signature reason, which ends the job as failed with the server's code for a
/// rejection, and the agent's next job is delivered and acknowledged (design 5.3, ADR-476).
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_stored_command_is_rejected_by_the_agent_and_ends_the_job_and_the_next_is_delivered()
 {
    const NEXT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d50";
    let mut f = Fixture::with_queue(true).await;
    let forged = f.envelope(JOB_ID, true).await;
    f.add_job(JOB_ID, 1, &forged).await;
    let good = f.envelope(NEXT_ID, false).await;
    f.add_job(NEXT_ID, 2, &good).await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    f.until_delivered(NEXT_ID).await;
    f.until_job(JOB_ID, "failed|instructionRejected|badSignature|false")
        .await;
    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// O13: a stored job sealed for a second operator of the tenant is refused by the agent's own
/// operator check (a personal agent): the job ends as preconditionFailed with the code
/// operatorNotAllowed, is marked delivered, its vehicle lock is freed, and the owner's next job is
/// delivered and acknowledged (design 5.3, 6.6, ADR-483).
#[tokio::test(flavor = "multi_thread")]
async fn a_job_sealed_for_another_operator_is_refused_by_the_agent_and_the_owners_next_is_acked() {
    const NEXT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d50";
    let mut f = Fixture::with_queue(true).await;
    let other = f.add_second_operator().await;
    let sealed = f.envelope_for(JOB_ID, &other, false).await;
    f.add_job_of(JOB_ID, 1, &sealed, &other).await;
    sqlx::query("UPDATE jobs SET vin = 'VIN-UNDER-TEST' WHERE id = $1::uuid")
        .bind(JOB_ID)
        .execute(&f.world.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO vehicle_locks (tenant_id, vin, job_id, agent_id, expires_at) \
         SELECT tenant_id, vin, id, agent_id, now() + interval '1 hour' FROM jobs \
         WHERE id = $1::uuid",
    )
    .bind(JOB_ID)
    .execute(&f.world.pool)
    .await
    .unwrap();
    let good = f.envelope(NEXT_ID, false).await;
    f.add_job(NEXT_ID, 2, &good).await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    f.until_delivered(NEXT_ID).await;
    f.until_job(JOB_ID, "preconditionFailed|operatorNotAllowed||true")
        .await;
    assert_eq!(f.world.sql("SELECT count(*) FROM vehicle_locks").await, "0");
    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// A job an operator creates through `POST /api/v1/jobs` reaches the real agent through the
/// queue: the agent's own gate accepts the stored envelope and acknowledges it, and the delivery
/// is recorded (design 5.3, 12; ADR-476, ADR-477).
#[tokio::test(flavor = "multi_thread")]
async fn a_job_created_through_the_route_is_accepted_and_acknowledged_by_the_agent() {
    let mut f = Fixture::with_local_user().await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    let addr = f.server.as_ref().unwrap().addr;
    let cookie = login(addr, "alice").await;
    // The job names documents its tenant holds (ADR-501).
    hold_named(&f.world.pool, &f.agent_id).await;
    let body = serde_json::json!({
        "kind": "acquire",
        "agentId": f.agent_id,
        "vciId": "vci-a",
        "irDigests": ["aa".repeat(32)],
    })
    .to_string();
    let reply = post_job(addr, &cookie, "e2", &body).await;
    assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);
    let id = crate::redeem::json(&reply)["jobId"]
        .as_str()
        .unwrap()
        .to_owned();
    f.until_delivered(&id).await;
    // The agent's `received` report has been applied (it stamps the job) before the audit rows
    // are counted, so a report that arrives late cannot be missed.
    f.until_stamped(&id).await;
    assert!(f.is_connected(), "{}", agent.log_text());
    // A12: the creation wrote one audit row, and the agent's `received` report added none.
    assert_eq!(
        f.world
            .sql(&format!(
                "SELECT count(*) FROM audit_log WHERE job_id = '{id}'::uuid \
                   AND action = 'jobCreated'"
            ))
            .await,
        "1"
    );
    assert_eq!(f.world.sql("SELECT count(*) FROM audit_log").await, "1");
    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

async fn until_count(counter: &AtomicU64, expected: u64, what: &str, agent: &Agent) {
    let deadline = Instant::now() + LIMIT;
    while counter.load(Ordering::Relaxed) != expected {
        assert!(
            Instant::now() < deadline,
            "{what} is {}, not {expected}; the agent says:\n{}",
            counter.load(Ordering::Relaxed),
            agent.log_text()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The server stores the events of three accepted jobs, which the real agent sends, once each, and
/// acknowledges them (design 5.3, ADR-478 item 6, ADR-479; E24). Each job gives two events: its
/// `received` and the agent's intake's refusal of it, as the job names no document (ADR-511). The
/// cursor row is held locked while the events arrive, so that all six are seen and none is stored;
/// the agent is killed, the lock is released, and the events are stored without an
/// acknowledgement, since their connection is gone. The restarted agent sends the six again from
/// its outbox: each is a repeat, answered with the cursor, and nothing is doubled. A fourth job's
/// two events are stored and acknowledged (the agent's outbox file shrinks to its header again),
/// and a further restart sends nothing, repeats nothing and is closed for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn events_seen_while_the_cursor_is_held_are_stored_once_across_a_kill_and_a_restart_and_acknowledged()
 {
    const JOBS: [&str; 4] = [
        "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f",
        "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d50",
        "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d51",
        "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d52",
    ];
    let mut f = Fixture::with_queue(true).await;
    sqlx::query(
        "INSERT INTO agent_event_cursor (tenant_id, agent_id) \
         SELECT tenant_id, id FROM agents WHERE id = $1::uuid",
    )
    .bind(&f.agent_id)
    .execute(&f.world.pool)
    .await
    .unwrap();
    let mut held = f.world.pool.begin().await.unwrap();
    sqlx::query("SELECT last_seq FROM agent_event_cursor WHERE agent_id = $1::uuid FOR UPDATE")
        .bind(&f.agent_id)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    // The empty outbox is the file's header alone: measured before any job exists, since a job's
    // event is appended within moments of its delivery.
    let header = {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(len) = f.outbox_len() {
                break len;
            }
            assert!(Instant::now() < deadline, "no outbox file");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    for (order, job) in JOBS.iter().take(3).enumerate() {
        let envelope = f.envelope(job, false).await;
        f.add_job(job, i64::try_from(order).unwrap(), &envelope)
            .await;
    }
    // The queue reads all three events, though each of its attempts to store waits on the lock
    // and gives up; nothing is stored.
    until_count(&f.counts.seen, 6, "the events seen", &agent).await;
    assert_eq!(f.counts.stored.load(Ordering::Relaxed), 0);
    assert_eq!(f.stored_events().await, (vec![], 0));
    // The agent dies with its events unacknowledged, and the lock is released. Its intake has
    // recorded every end as reported by then, so the restart appends nothing it has not.
    f.until_reported(3).await;
    agent.kill();
    f.wait_connected(None, false).await;
    held.commit().await.unwrap();
    until_count(&f.counts.stored, 6, "the events stored", &agent).await;
    // The numbers are the agent's: its channel appends a job's `received` and its intake the
    // refusal, so the refusal of one job may come before or after the `received` of the next.
    let events_of = |stored: Vec<String>, ids: &[&str]| -> Vec<String> {
        for (n, event) in stored.iter().enumerate() {
            assert!(event.starts_with(&format!("{}:", n + 1)), "{stored:?}");
        }
        let at = |job: &str, state: &str| {
            stored
                .iter()
                .position(|event| event.ends_with(&format!("{job}:{state}")))
                .unwrap_or_else(|| panic!("no {state} event of {job} in {stored:?}"))
        };
        for job in ids {
            assert!(at(job, "received") < at(job, "failed"), "{stored:?}");
        }
        assert_eq!(stored.len(), 2 * ids.len(), "{stored:?}");
        stored
    };
    let (stored, cursor) = f.stored_events().await;
    assert_eq!(cursor, 6);
    let first_six = events_of(stored, &JOBS[..3]);
    assert_eq!(f.counts.duplicates.load(Ordering::Relaxed), 0);
    for job in &JOBS[..3] {
        f.until_refused_by_the_intake(job).await;
    }
    // The restart sends the three again: each is a repeat, and the answer empties the outbox.
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    until_count(&f.counts.duplicates, 6, "the repeats", &agent).await;
    f.until_outbox_len(header).await;
    assert_eq!(f.stored_events().await, (first_six, 6));
    // A fourth job: its two events are stored as numbers 7 and 8 and acknowledged.
    let envelope = f.envelope(JOBS[3], false).await;
    f.add_job(JOBS[3], 4, &envelope).await;
    f.until_refused_by_the_intake(JOBS[3]).await;
    until_count(&f.counts.stored, 8, "the events stored", &agent).await;
    let (stored, cursor) = f.stored_events().await;
    assert_eq!(cursor, 8);
    events_of(stored, &JOBS);
    f.until_outbox_len(header).await;
    // After a stop and a restart the agent has nothing pending: no repeat, no new event, and the
    // connection is not closed for an acknowledgement.
    assert_eq!(agent.stop().await.unwrap_or(0), 0, "{}", agent.log_text());
    f.wait_connected(None, false).await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    let connection = f.hub.connected();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        f.hub.connected(),
        connection,
        "the connection was not closed"
    );
    assert!(agent.running(), "{}", agent.log_text());
    assert!(
        !agent.log_text().contains("event-ack"),
        "{}",
        agent.log_text()
    );
    assert_eq!(f.counts.duplicates.load(Ordering::Relaxed), 6);
    assert_eq!(f.counts.stored.load(Ordering::Relaxed), 8);
    assert_eq!(f.counts.seen.load(Ordering::Relaxed), 14);
    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// The real agent's `received` event is applied to its job once (design 5.3, 5.6, ADR-481; J21):
/// the job carries the time of the report, and the intake's refusal that follows ends it (ADR-511).
/// The events are stored while the agent is gone, so the agent sends them again after a restart;
/// the repeats are answered with the cursor and change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_agents_received_event_stamps_its_job_once_and_a_resend_changes_nothing() {
    let mut f = Fixture::with_queue(true).await;
    sqlx::query(
        "INSERT INTO agent_event_cursor (tenant_id, agent_id) \
         SELECT tenant_id, id FROM agents WHERE id = $1::uuid",
    )
    .bind(&f.agent_id)
    .execute(&f.world.pool)
    .await
    .unwrap();
    let mut held = f.world.pool.begin().await.unwrap();
    sqlx::query("SELECT last_seq FROM agent_event_cursor WHERE agent_id = $1::uuid FOR UPDATE")
        .bind(&f.agent_id)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    let envelope = f.envelope(JOB_ID, false).await;
    f.add_job(JOB_ID, 1, &envelope).await;
    // The delivery is acknowledged by the agent (the commandAck), and its two events, `received`
    // and the intake's refusal, wait on the lock.
    f.until_delivered(JOB_ID).await;
    until_count(&f.counts.seen, 2, "the events seen", &agent).await;
    assert_eq!(f.counts.applied.load(Ordering::Relaxed), 0);
    f.until_reported(1).await;
    agent.kill();
    f.wait_connected(None, false).await;
    held.commit().await.unwrap();
    until_count(&f.counts.applied, 2, "the reports applied", &agent).await;
    let reported = f
        .world
        .sql("SELECT coalesce(last_reported_at::text, '-') FROM jobs")
        .await;
    assert_ne!(reported, "-");
    f.until_refused_by_the_intake(JOB_ID).await;
    let ended = f
        .world
        .sql("SELECT state || '|' || coalesce(finished_at::text, '-') FROM jobs")
        .await;
    let mut agent = f.start_agent();
    f.wait_connected(Some(&mut agent), true).await;
    until_count(&f.counts.duplicates, 2, "the repeats", &agent).await;
    assert_eq!(f.counts.applied.load(Ordering::Relaxed), 2);
    assert_eq!(
        f.world
            .sql("SELECT coalesce(last_reported_at::text, '-') FROM jobs")
            .await,
        reported
    );
    assert_eq!(
        f.world
            .sql("SELECT state || '|' || coalesce(finished_at::text, '-') FROM jobs")
            .await,
        ended
    );
    agent.stop().await;
    f.server.take().unwrap().finish().await;
    f.world.finish().await;
}

/// The current time in Unix seconds.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after the epoch")
        .as_secs()
}
