//! The agent's data channel against a real local-profile server and the bundled RustFS (design 5.2,
//! 13.4, 14.3, ADR-493, ADR-495): `ngr-agent debug enqueue` puts a communication log (and, in
//! the first test, a result) into the upload ledger, `ngr-agent connect` uploads them through
//! the four routes, a test kills the agent while the log is half stored (between two parts in
//! the first test, inside a part's PUT in the second) and starts it again, and the objects the
//! store holds are byte-identical to the sources.
//!
//! The first test places its cut with the server's store, not with a sleep: the store wrapper
//! refuses the URL of every part from the third on (503, which the agent retries after its
//! back-off) until the test lets it go. The state that holds then is fixed: parts 1 and 2 of the
//! log are stored, part 3 was asked for and never given, and the agent's request for it has been
//! seen. The test kills the agent in that state, lifts the refusal and starts the agent again.
//!
//! The second test cuts inside a part's PUT. The object server sits behind a TCP relay on
//! 127.0.0.1 that copies bytes both ways untouched, so the TLS session, the certificate pin and the
//! URL's signature are the real ones; the server's store is opened on the relay's port, so every
//! presigned URL names the relay. When the store issues the URL of the log's second part the relay
//! is armed, and once it has taken more than half a part's bytes on one connection since then it
//! stops forwarding them, says so, and holds the connection. That state is fixed: part 1 is
//! stored, part 2's body is half sent and cannot end, part 3 was never asked for. The test kills the
//! agent there, drops the held connection, and starts the agent again.
//!
//! "Not sent again" is read from the URLs the server issued. The agent PUTs a part only to a URL
//! it was given for that part (design 5.2, ADR-493 item 13), so a part the server never issued a
//! second URL for was not sent a second time; the tests also check, through the store's own
//! listing, which parts existed before the kill. A part whose PUT was cut does not exist in a
//! multipart upload (the object server keeps a part only once its PUT ends), so the listing shows
//! the earlier parts and not the cut one, and the second run issues the cut part's URL again.
//!
//! The third test is ADR-508 step 5: nothing is enqueued by hand. The server's delivery queue
//! hands the agent two jobs, which it accepts and acknowledges (so its received-jobs ledger holds
//! them at generation 1); the jobs are then ended on the server; the test places a log with
//! complete lines and a torn last line at the path the agent reads for one of them (the runner
//! does not write a server job's log there yet); the operator requests that job's log through the
//! Web API, and the server's delivery task sends the command to the connected agent, which
//! queues the log and uploads it. The second job, which nobody requested, has no log object.
//!
//! A release agent has no plain-file key store and no debug command, so this module is compiled
//! in debug builds only. The tests need `NGR_TEST_RUSTFS_BIN` (`scripts/fetch-rustfs.sh`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use server::Server;
use server::config::Http;
use server::storage::{
    GetUrl, MultipartStore, ObjectBody, ObjectKey, Part, PartUrl, S3Store, S3Tuning, StoreError,
    StoreFuture, UnfinishedUploads, Upload, UploadId,
};
use server::uploads::{Backend, PART_BYTES};
use shared_proto::{AgentId, INSTRUCTION_VERSION, JobId, JobInstruction, JobKind, VciId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::agent_connect::Agent;
use crate::agent_register::{AgentEnv, fingerprint, run, text};
use crate::comm_log_uploads::{Site, alice, request};
use crate::redeem::World;
use crate::serving::Running;
use crate::storage::{content, part_len, read_all, sha256};
use crate::uploads::{hex, v4};

const LIMIT: Duration = Duration::from_secs(60);

/// A TCP relay in front of the object server that copies both ways untouched, and that, once
/// armed, stops forwarding a connection's bytes to the server once it has taken more than
/// `cut_after` of them since the arming (and holds the connection) until it is released.
struct Relay {
    port: u16,
    shared: Arc<RelayShared>,
    accept: tokio::task::JoinHandle<()>,
}

struct RelayShared {
    /// Counts the armings; a connection counts its bytes from the arming it last saw.
    epoch: AtomicU64,
    /// Cutting is on until [`Relay::release`].
    enabled: AtomicBool,
    cut_after: u64,
    /// Notified (a permit is kept) when a connection was cut.
    cut: Notify,
    /// Notified to end the held connection.
    release: Notify,
}

/// How a client-to-server copy ended.
enum Flow {
    Eof,
    Cut,
}

impl Relay {
    async fn start(target: u16, cut_after: u64) -> Relay {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(RelayShared {
            epoch: AtomicU64::new(0),
            enabled: AtomicBool::new(true),
            cut_after,
            cut: Notify::new(),
            release: Notify::new(),
        });
        let accept = tokio::spawn({
            let shared = Arc::clone(&shared);
            async move {
                loop {
                    let Ok((client, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(relay_connection(client, target, Arc::clone(&shared)));
                }
            }
        });
        Relay {
            port,
            shared,
            accept,
        }
    }

    /// Resolves once a connection was cut, panicking after [`LIMIT`] or when the agent exits
    /// first, with the agent's log.
    async fn cut(&self, agent: &mut Agent) {
        let deadline = Instant::now() + LIMIT;
        while tokio::time::timeout(Duration::from_millis(20), self.shared.cut.notified())
            .await
            .is_err()
        {
            if let Some(status) = agent.child.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "the agent exited ({status}) before a connection was cut:\n{}",
                    agent.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "no connection was cut; the agent says:\n{}",
                agent.log_text()
            );
        }
    }

    /// Ends the held connection and stops cutting.
    fn release(&self) {
        self.shared.enabled.store(false, Ordering::SeqCst);
        self.shared.release.notify_waiters();
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl RelayShared {
    fn arm(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

async fn relay_connection(client: TcpStream, target: u16, shared: Arc<RelayShared>) {
    let Ok(upstream) = TcpStream::connect(("127.0.0.1", target)).await else {
        return;
    };
    let (mut client_read, mut client_write) = client.into_split();
    let (mut upstream_read, mut upstream_write) = upstream.into_split();
    let up = async {
        let mut buf = vec![0u8; 16 * 1024];
        let (mut seen, mut counted) = (0u64, 0u64);
        loop {
            let n = client_read.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                let _ = upstream_write.shutdown().await;
                return Flow::Eof;
            }
            let epoch = shared.epoch.load(Ordering::SeqCst);
            if epoch != seen {
                (seen, counted) = (epoch, 0);
            }
            if epoch > 0 && shared.enabled.load(Ordering::SeqCst) {
                counted += n as u64;
                if counted > shared.cut_after {
                    // This chunk and every later one stay here: the object server never sees
                    // the end of the body.
                    let released = shared.release.notified();
                    tokio::pin!(released);
                    released.as_mut().enable();
                    shared.cut.notify_one();
                    released.await;
                    return Flow::Cut;
                }
            }
            if upstream_write.write_all(&buf[..n]).await.is_err() {
                return Flow::Eof;
            }
        }
    };
    let down = async {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = upstream_read.read(&mut buf).await.unwrap_or(0);
            if n == 0 || client_write.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
    };
    tokio::pin!(down);
    tokio::select! {
        flow = up => {
            if matches!(flow, Flow::Eof) {
                down.await;
            }
        }
        () = &mut down => {}
    }
}

/// The store the server uses: the real one, which records every part URL it issues, refuses the
/// URL of any part from `refuse_from` on (0 refuses none) and, when the fixture has a relay, arms
/// it as it issues the URL of part 2.
struct Gate {
    inner: Arc<S3Store>,
    refuse_from: AtomicU16,
    /// `(object key, part)` of every `presign_part`, refused or not, in order.
    asked: Mutex<Vec<(String, u16)>>,
    /// How many of them were refused.
    refused: Mutex<Vec<(String, u16)>>,
    /// Armed when the URL of part 2 is issued: with the log the only object enqueued, that is the
    /// log's second part.
    relay: Option<Arc<RelayShared>>,
}

impl Gate {
    fn asked_for(&self, key: &str) -> Vec<u16> {
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, part)| *part)
            .collect()
    }

    fn refused_for(&self, key: &str) -> usize {
        self.refused
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == key)
            .count()
    }
}

impl MultipartStore for Gate {
    fn begin(&self) -> StoreFuture<'_, Upload> {
        self.inner.begin()
    }

    fn presign_part(&self, upload: &Upload, part: u16) -> Result<PartUrl, StoreError> {
        let entry = (upload.key.to_string(), part);
        self.asked.lock().unwrap().push(entry.clone());
        if part == 2
            && let Some(relay) = &self.relay
        {
            relay.arm();
        }
        let from = self.refuse_from.load(Ordering::SeqCst);
        if from != 0 && part >= from {
            self.refused.lock().unwrap().push(entry);
            return Err(StoreError::Unavailable);
        }
        self.inner.presign_part(upload, part)
    }

    fn put_part<'a>(
        &'a self,
        upload: &'a Upload,
        part: u16,
        bytes: Vec<u8>,
    ) -> StoreFuture<'a, ()> {
        self.inner.put_part(upload, part, bytes)
    }

    fn presign_get(&self, key: &ObjectKey) -> Result<GetUrl, StoreError> {
        self.inner.presign_get(key)
    }

    fn list_parts<'a>(&'a self, upload: &'a Upload) -> StoreFuture<'a, Vec<Part>> {
        self.inner.list_parts(upload)
    }

    fn complete<'a>(
        &'a self,
        upload: &'a Upload,
        sha256: [u8; 32],
        length: u64,
    ) -> StoreFuture<'a, ()> {
        self.inner.complete(upload, sha256, length)
    }

    fn get<'a>(&'a self, key: &'a ObjectKey) -> StoreFuture<'a, ObjectBody> {
        self.inner.get(key)
    }

    fn delete<'a>(&'a self, key: &'a ObjectKey) -> StoreFuture<'a, ()> {
        self.inner.delete(key)
    }

    fn list_unfinished(&self) -> StoreFuture<'_, UnfinishedUploads> {
        self.inner.list_unfinished()
    }
}

/// A registered agent, a server over the real object server, and one job of the agent's owner.
struct Fixture {
    world: World,
    server: Running,
    real: server::object_server::ObjectServer,
    /// Owns the object server's data directory, which must outlive it.
    _object: crate::object_server_rustfs::Real,
    store: Arc<S3Store>,
    gate: Arc<Gate>,
    /// The relay the store is opened on, in the test that cuts inside a part.
    relay: Option<Relay>,
    env: AgentEnv,
    agent_id: String,
    job: String,
    sessions: server::OperatorSessions,
}

impl Site for Fixture {
    fn addr(&self) -> std::net::SocketAddr {
        self.server.addr
    }

    fn pool(&self) -> &sqlx::PgPool {
        &self.world.pool
    }

    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn operator_sessions(&self) -> &server::OperatorSessions {
        &self.sessions
    }
}

impl Fixture {
    async fn new() -> Fixture {
        Fixture::build(false, false).await
    }

    /// A fixture whose server runs the delivery queue and the communication-log task with a short
    /// period, and whose job has no request row: the operator makes it through the Web API.
    async fn delivering() -> Fixture {
        Fixture::build(false, true).await
    }

    /// A fixture whose store reaches the object server through a [`Relay`] that cuts at half a part.
    async fn through_relay() -> Fixture {
        Fixture::build(true, false).await
    }

    async fn build(relayed: bool, delivering: bool) -> Fixture {
        let world = World::new().await;
        world.add_operator("alice").await;
        let mut object = crate::object_server_rustfs::Real::new();
        let real = object.start().await;
        let relay = if relayed {
            Some(Relay::start(real.port(), PART_BYTES / 2).await)
        } else {
            None
        };
        let store = Arc::new(
            tokio::time::timeout(
                Duration::from_secs(60),
                S3Store::open(
                    relay.as_ref().map_or(real.port(), |relay| relay.port),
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
        let gate = Arc::new(Gate {
            inner: Arc::clone(&store),
            refuse_from: AtomicU16::new(0),
            asked: Mutex::default(),
            refused: Mutex::default(),
            relay: relay.as_ref().map(|relay| Arc::clone(&relay.shared)),
        });
        let backend = Backend::new(Some(Arc::clone(&gate) as Arc<dyn MultipartStore>));
        let http = Http {
            port: 0,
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
        let server = if delivering {
            let queue = server::job_queue::Settings {
                period: Duration::from_millis(50),
                lease: LIMIT,
                passes: None,
                events: None,
            };
            let comm_log = server::comm_log_requests::Settings {
                period: Duration::from_millis(50),
                lease: LIMIT,
                passes: None,
                failures: None,
            };
            server
                .with_job_queue(queue)
                .with_comm_log_requests(comm_log)
        } else {
            server
        };
        let sessions = server.operator_sessions();
        let server = Running::spawn(server);
        let env = AgentEnv::new();
        let fingerprint = fingerprint(&env).await;
        let issue_request =
            server::registration::IssueRequest::new("alice", "Bench PC", &fingerprint, None)
                .unwrap();
        let issued = server::registration::issue(&world.pool, &issue_request)
            .await
            .unwrap();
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
        let mut fx = Fixture {
            world,
            server,
            real,
            _object: object,
            store,
            gate,
            relay,
            env,
            agent_id,
            job: String::new(),
            sessions,
        };
        fx.job = fx.seed_job(!delivering).await;
        fx
    }

    async fn finish(self) {
        self.server.finish().await;
        self.real.stop(std::future::pending()).await;
        self.world.finish().await;
    }

    /// A job of the agent's owner at ownership generation 1, with its signed instruction, so that
    /// begin's judgment of the job and its generation passes. With `requested` the job also has an
    /// operator's request row for its log, which the begin of a `commLog` needs.
    async fn seed_job(&self, requested: bool) -> String {
        let owner: String =
            sqlx::query_scalar("SELECT owner_id::text FROM agents WHERE id = $1::uuid")
                .bind(&self.agent_id)
                .fetch_one(&self.world.pool)
                .await
                .unwrap();
        let id = v4();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let instruction = JobInstruction {
            version: INSTRUCTION_VERSION,
            job_id: JobId(id.clone()),
            ownership_generation: 1,
            agent_id: AgentId(self.agent_id.clone()),
            operator_id: owner.clone(),
            kind: JobKind::RunSequence,
            confirmation_level: shared_proto::ConfirmationLevel::GracePeriod,
            vci: VciId("vci-a".to_owned()),
            vin: None,
            document_hashes: vec![],
            artifact_hash: None,
            intended_software_version: None,
            plan_hash: None,
            issued_at: now,
            start_deadline: now + 3_600,
        };
        let envelope = self.world.key.seal(&instruction).await.unwrap();
        sqlx::query(
            "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
                 confirmation_level, start_deadline, signed_job, signing_key_id, \
                 idempotency_key) \
             SELECT a.tenant_id, $2::uuid, 'runSequence', a.id, o.id, 'vci-a', 'notifyOnly', \
                 now() + interval '1 hour', $3, $4, $2 \
             FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id \
             WHERE a.id = $1::uuid AND o.id = $5::uuid",
        )
        .bind(&self.agent_id)
        .bind(&id)
        .bind(&envelope)
        .bind(self.world.key.key_id())
        .bind(&owner)
        .execute(&self.world.pool)
        .await
        .unwrap();
        if requested {
            sqlx::query(
                "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, \
                     requested_by) \
                 SELECT tenant_id, id, 1, agent_id, operator_id FROM jobs WHERE id = $1::uuid",
            )
            .bind(&id)
            .execute(&self.world.pool)
            .await
            .unwrap();
        }
        id
    }

    /// `ngr-agent debug enqueue` of `file` as the job's object of `kind`; returns the entry's
    /// number. It needs the ledger, so no `connect` of this agent may be running.
    async fn enqueue(&self, kind: &str, file: &Path) -> u64 {
        let args: Vec<String> = [
            "debug",
            "enqueue",
            "--mode",
            "user",
            "--job",
            &self.job,
            "--generation",
            "1",
            "--kind",
            kind,
            "--file",
            file.to_str().unwrap(),
        ]
        .map(str::to_owned)
        .to_vec();
        let output = run(self.env.command(&args), String::new()).await;
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        printed["seq"].as_u64().unwrap()
    }

    /// Starts `ngr-agent connect`, its operational log going to a file for a failure's message.
    fn start_agent(&self, name: &str) -> Agent {
        let log = self.env.home.path().join(name);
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

    fn ledger_file(&self) -> PathBuf {
        self.env.state.path().join("uploads").join(&self.agent_id)
    }

    fn ledger_len(&self) -> u64 {
        std::fs::metadata(self.ledger_file())
            .map(|meta| meta.len())
            .unwrap_or(0)
    }

    /// `(state, storage_key, upload_id)` of the job's row of `kind`, once it has one.
    async fn row(&self, kind: &str) -> Option<(String, String, String)> {
        sqlx::query_as(
            "SELECT state, storage_key, upload_id FROM job_objects \
             WHERE job_id = $1::uuid AND kind = $2",
        )
        .bind(&self.job)
        .bind(kind)
        .fetch_optional(&self.world.pool)
        .await
        .unwrap()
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

    async fn upload_of(&self, kind: &str) -> (Upload, ObjectKey) {
        let (_, key, id) = self.row(kind).await.expect("the row exists");
        let key = ObjectKey::parse(&key).unwrap();
        let upload = Upload {
            key: key.clone(),
            id: UploadId::parse(&id).unwrap(),
        };
        (upload, key)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_agent_resumes_a_half_stored_log_and_sends_no_stored_part_again() {
    let fx = Fixture::new().await;
    let result = content(1, 3_000);
    // Three parts: two whole ones and a rest.
    let log = content(2, 2 * part_len() + 123_456);
    let result_file = fx.env.home.path().join("result.json");
    let log_file = fx.env.home.path().join("comm.log");
    std::fs::write(&result_file, &result).unwrap();
    std::fs::write(&log_file, &log).unwrap();
    assert_eq!(fx.enqueue("result", &result_file).await, 1);
    assert_eq!(fx.enqueue("commLog", &log_file).await, 2);

    // The store gives no URL for part 3 until the test says so.
    fx.gate.refuse_from.store(3, Ordering::SeqCst);
    let mut agent = fx.start_agent("connect-1.log");
    // The log's row exists, and the agent has asked for the URL of its third part (which it did
    // not get): parts 1 and 2 were sent, since the agent sends one part at a time in order. The
    // result goes first, so its row is finished by then.
    fx.until(
        "the log's third part to be asked for",
        &mut agent,
        || async {
            match fx.row("commLog").await {
                Some((_, key, _)) => fx.gate.refused_for(&key) >= 1,
                None => false,
            }
        },
    )
    .await;
    let (log_upload, log_key) = fx.upload_of("commLog").await;
    let (state, ..) = fx.row("commLog").await.unwrap();
    assert_eq!(state, "open", "the log is not finished");
    let (result_state, ..) = fx.row("result").await.unwrap();
    assert_eq!(result_state, "finished", "the result goes first");
    let stored = fx.store.list_parts(&log_upload).await.unwrap();
    let held: Vec<(u16, u64)> = stored.iter().map(|p| (p.number, p.size)).collect();
    assert_eq!(
        held,
        [(1, PART_BYTES), (2, PART_BYTES)],
        "parts 1 and 2 are stored"
    );

    // The cut: SIGKILL, with nothing more sent or written after it.
    agent.kill();
    let ledger_len_at_kill = fx.ledger_len();
    let asked_before = fx.gate.asked_for(log_key.as_str());
    // The first run asked for parts 1 and 2 (it may have asked again after a failed attempt) and
    // for part 3, which it was refused.
    assert!(
        asked_before.contains(&1) && asked_before.contains(&2),
        "{asked_before:?}"
    );
    assert!(
        asked_before.iter().all(|part| *part <= 3),
        "{asked_before:?}"
    );
    assert_eq!(
        fx.store.list_parts(&log_upload).await.unwrap().len(),
        2,
        "nothing was stored after the observation"
    );

    // The second run.
    fx.gate.refuse_from.store(0, Ordering::SeqCst);
    let mut agent = fx.start_agent("connect-2.log");
    fx.until("both rows to be finished", &mut agent, || async {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM job_objects WHERE job_id = $1::uuid ORDER BY kind",
        )
        .bind(&fx.job)
        .fetch_all(&fx.world.pool)
        .await
        .unwrap();
        rows == ["finished", "finished"]
    })
    .await;
    // The row is finished before the agent has read the answer and removed the entry: the ledger
    // file is rewritten without the entry, which makes it shorter than it was at the kill (one
    // entry and the header).
    fx.until("the ledger to be emptied", &mut agent, || async {
        fx.ledger_len() < ledger_len_at_kill
    })
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }

    // Not sent again: the requests made after the restart are for the third part only, so no URL
    // was asked for a part the first run had stored.
    let asked = fx.gate.asked_for(log_key.as_str());
    assert_eq!(asked[..asked_before.len()], asked_before[..]);
    let after = &asked[asked_before.len()..];
    assert!(
        !after.is_empty() && after.iter().all(|part| *part == 3),
        "the second run asked for {after:?}"
    );
    // One row for each object, none failed, so the second run continued the first one's upload.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM job_objects")
        .fetch_one(&fx.world.pool)
        .await
        .unwrap();
    assert_eq!(rows, 2);

    // Both objects are complete and byte-identical in the store.
    for (kind, bytes) in [("result", &result), ("commLog", &log)] {
        let (_, key) = fx.upload_of(kind).await;
        let stored = read_all(&fx.store, &key).await.unwrap();
        assert_eq!(stored.len(), bytes.len(), "{kind}");
        assert_eq!(hex(&sha256(&stored)), hex(&sha256(bytes)), "{kind}");
        assert!(stored == *bytes, "{kind} differs");
        let (size, digest): (i64, String) = sqlx::query_as(
            "SELECT size_bytes, digest FROM job_objects WHERE job_id = $1::uuid AND kind = $2",
        )
        .bind(&fx.job)
        .bind(kind)
        .fetch_one(&fx.world.pool)
        .await
        .unwrap();
        assert_eq!(
            (usize::try_from(size).unwrap(), digest),
            (bytes.len(), hex(&sha256(bytes)))
        );
    }

    // The ledger is empty: the same objects enqueue as new entries, numbered after the two the
    // ledger gave before (a number is never reused, and an entry still pending would have been
    // answered with its own number). The result's stored file is gone as well.
    let objects = fx
        .env
        .state
        .path()
        .join("uploads")
        .join(format!("{}.objects", fx.agent_id));
    let left: Vec<_> = std::fs::read_dir(&objects)
        .map(|entries| entries.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "stored files left: {left:?}");
    assert_eq!(fx.enqueue("result", &result_file).await, 3);
    assert_eq!(fx.enqueue("commLog", &log_file).await, 4);
    fx.finish().await;
}

/// The kill falls inside a part's PUT: the log's second part is half sent when the relay holds its
/// connection. After the restart that part is sent whole, the stored part before it is not sent
/// again, and the object is byte-identical to the source.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_agent_resumes_a_part_cut_inside_its_put_and_sends_the_stored_part_no_more() {
    let fx = Fixture::through_relay().await;
    let relay = fx.relay.as_ref().expect("the fixture has a relay");
    let log = content(3, 2 * part_len() + 123_456);
    let log_file = fx.env.home.path().join("comm.log");
    std::fs::write(&log_file, &log).unwrap();
    assert_eq!(fx.enqueue("commLog", &log_file).await, 1);

    let mut agent = fx.start_agent("connect-1.log");
    // The relay holds a connection that took half of part 2's body. The agent sends one part at
    // a time in order, so part 1 was stored before part 2's URL was issued.
    relay.cut(&mut agent).await;
    let (log_upload, log_key) = fx.upload_of("commLog").await;
    let (state, ..) = fx.row("commLog").await.unwrap();
    assert_eq!(state, "open", "the log is not finished");
    let held: Vec<(u16, u64)> = fx
        .store
        .list_parts(&log_upload)
        .await
        .unwrap()
        .iter()
        .map(|p| (p.number, p.size))
        .collect();
    assert_eq!(
        held,
        [(1, PART_BYTES)],
        "part 1 is stored and the part cut inside its PUT is not"
    );
    // The first run asked for parts 1 and 2 only (it may have asked again after a failed
    // attempt), and never for part 3.
    let (_, _, upload_before) = fx.row("commLog").await.unwrap();
    let asked_before = fx.gate.asked_for(log_key.as_str());
    assert!(
        first_run_asked_only_up_to_the_cut_part(&asked_before),
        "{asked_before:?}"
    );

    // The cut: SIGKILL while the body is half sent, then the held connection goes.
    agent.kill();
    relay.release();
    let ledger_len_at_kill = fx.ledger_len();

    // The second run.
    let mut agent = fx.start_agent("connect-2.log");
    fx.until("the log to be finished", &mut agent, || async {
        matches!(fx.row("commLog").await, Some((state, ..)) if state == "finished")
    })
    .await;
    fx.until("the ledger to be emptied", &mut agent, || async {
        fx.ledger_len() < ledger_len_at_kill
    })
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }

    // The cut part's URL was issued again and is followed by the last part's; part 1's was not.
    let asked = fx.gate.asked_for(log_key.as_str());
    assert_eq!(asked[..asked_before.len()], asked_before[..]);
    let after = &asked[asked_before.len()..];
    assert!(
        second_run_resent_the_cut_part_and_not_the_stored_one(after),
        "the second run asked for {after:?}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM job_objects")
        .fetch_one(&fx.world.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "the second run continued the first one's upload");
    let (_, _, upload_after) = fx.row("commLog").await.unwrap();
    assert_eq!(upload_after, upload_before, "the same upload");
    let (size, digest): (i64, String) =
        sqlx::query_as("SELECT size_bytes, digest FROM job_objects WHERE job_id = $1::uuid")
            .bind(&fx.job)
            .fetch_one(&fx.world.pool)
            .await
            .unwrap();
    assert_eq!(
        (usize::try_from(size).unwrap(), digest),
        (log.len(), hex(&sha256(&log)))
    );
    let stored = read_all(&fx.store, &log_key).await.unwrap();
    assert_eq!(stored.len(), log.len());
    assert_eq!(hex(&sha256(&stored)), hex(&sha256(&log)));
    assert!(stored == log, "the object differs from the source");
    fx.finish().await;
}

/// ADR-508 step 5: an operator's request over the Web API reaches the real agent through the
/// server's delivery task, the agent uploads the log it holds for the job, and the object the
/// store ends up with is the log up to its last line end. A job nobody requested has no object
/// even though the agent holds a log for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_requested_log_is_stored_up_to_its_last_line_and_an_unrequested_one_is_not() {
    let fx = Fixture::delivering().await;
    let requested = fx.job.clone();
    let unrequested = fx.seed_job(false).await;

    let mut agent = fx.start_agent("connect.log");
    let agent_log = fx.env.home.path().join("connect.log");
    // The queue delivers both jobs and the agent acknowledges them, which puts them in its
    // received-jobs ledger at generation 1. The jobs name no document, so the agent's intake
    // refuses each right after its `received` event (ADR-511): the state is not looked at.
    fx.until("both jobs to be received", &mut agent, || async {
        let delivered: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE delivered_at IS NOT NULL")
                .fetch_one(&fx.world.pool)
                .await
                .unwrap();
        delivered == 2
    })
    .await;
    // One row per statement: the server may still be storing the agent's events for both jobs,
    // in one transaction that locks each job's row in the order of its events. A statement that
    // locked both rows could take them in the other order and deadlock with it, which is why the
    // server's own sweeps over several jobs (`job_expiry`) skip a locked row.
    for job in [&requested, &unrequested] {
        sqlx::query(
            "UPDATE jobs SET state = 'completed', progress_permille = 1000, finished_at = now() \
             WHERE id = $1::uuid",
        )
        .bind(job)
        .execute(&fx.world.pool)
        .await
        .unwrap();
    }

    // The logs: complete lines and a torn last line, at the path the agent reads.
    let journal = fx.env.state.path().join("journal");
    std::fs::create_dir_all(&journal).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let complete = b"{\"seq\":1,\"dir\":\"tx\"}\n{\"seq\":2,\"dir\":\"rx\"}\n".to_vec();
    let mut written = complete.clone();
    written.extend_from_slice(b"{\"seq\":3,\"dir\"");
    for job in [&requested, &unrequested] {
        std::fs::write(journal.join(format!("{job}.g1.commlog.jsonl")), &written).unwrap();
    }

    let operator = alice(&fx).await;
    let reply = request(&fx, &operator, &[&requested]).await;
    assert_eq!(reply.status, 202, "{} {}", reply.head, reply.body);

    fx.until("the request to be accepted", &mut agent, || async {
        let (state, refusal): (String, Option<String>) =
            sqlx::query_as("SELECT state, refusal FROM comm_log_requests WHERE job_id = $1::uuid")
                .bind(&requested)
                .fetch_one(&fx.world.pool)
                .await
                .unwrap();
        assert_ne!(
            state,
            "refused",
            "the agent refused the request: {refusal:?}; it says:\n{}",
            std::fs::read_to_string(&agent_log).unwrap_or_default()
        );
        state == "accepted"
    })
    .await;
    fx.until("the log to be finished", &mut agent, || async {
        matches!(fx.row("commLog").await, Some((state, ..)) if state == "finished")
    })
    .await;

    let (_, key) = fx.upload_of("commLog").await;
    let stored = read_all(&fx.store, &key).await.unwrap();
    assert!(
        stored == complete,
        "the object is not the log up to its last line end: {} bytes",
        stored.len()
    );
    let (size, digest): (i64, String) = sqlx::query_as(
        "SELECT size_bytes, digest FROM job_objects WHERE job_id = $1::uuid AND kind = 'commLog'",
    )
    .bind(&requested)
    .fetch_one(&fx.world.pool)
    .await
    .unwrap();
    assert_eq!(
        (usize::try_from(size).unwrap(), digest),
        (complete.len(), hex(&sha256(&complete)))
    );

    // The other job's log was never asked for: no request, no object, and the agent is still up.
    let others: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM job_objects WHERE job_id = $1::uuid) \
              + (SELECT count(*) FROM comm_log_requests WHERE job_id = $1::uuid)",
    )
    .bind(&unrequested)
    .fetch_one(&fx.world.pool)
    .await
    .unwrap();
    assert_eq!(others, 0);
    let objects: i64 = sqlx::query_scalar("SELECT count(*) FROM job_objects")
        .fetch_one(&fx.world.pool)
        .await
        .unwrap();
    assert_eq!(objects, 1);
    assert!(agent.running(), "{}", agent.log_text());
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }
    // Ledger numbers are never reused, so the next entry's number shows how many entries this
    // agent made in its lifetime: 2 means the requested log's entry was the only one, which
    // rules out the unrequested log ever having been queued (not just not yet). A result is
    // enqueued because a log's enqueue could be answered with a pending entry's number.
    let result_file = fx.env.home.path().join("result.json");
    std::fs::write(&result_file, b"{}").unwrap();
    assert_eq!(fx.enqueue("result", &result_file).await, 2);
    fx.finish().await;
}

/// ADR-526 item 7: a log whose job and generation already have a `finished` row of another
/// declaration is answered 409 by begin, which the agent takes as the end of the entry: its ledger
/// entry is removed, its file is left, and the stored object is the first one.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_changed_after_its_first_one_was_stored_is_abandoned_not_passed_over() {
    let fx = Fixture::new().await;
    let first = content(5, 3_000);
    let second = content(6, 4_000);
    let first_file = fx.env.home.path().join("first.log");
    let second_file = fx.env.home.path().join("second.log");
    std::fs::write(&first_file, &first).unwrap();
    std::fs::write(&second_file, &second).unwrap();

    assert_eq!(fx.enqueue("commLog", &first_file).await, 1);
    let len_with_first = fx.ledger_len();
    let mut agent = fx.start_agent("connect-1.log");
    // The row is finished before the agent's ledger drops the entry, and a stop that ends the
    // agent in between (as it does on Windows) would leave the entry, whose bytes the next
    // enqueue then refuses: wait for both.
    fx.until(
        "the first log to be finished and delivered",
        &mut agent,
        || async {
            matches!(fx.row("commLog").await, Some((state, ..)) if state == "finished")
                && fx.ledger_len() < len_with_first
        },
    )
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }

    // The same job and generation again, with other bytes: begin answers 409.
    assert_eq!(fx.enqueue("commLog", &second_file).await, 2);
    let len_with_entry = fx.ledger_len();
    let mut agent = fx.start_agent("connect-2.log");
    fx.until("the entry to leave the ledger", &mut agent, || async {
        fx.ledger_len() < len_with_entry
    })
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }

    // The entry is gone for good, the file is where it was, and the server still has the first.
    assert_eq!(std::fs::read(&second_file).unwrap(), second);
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT state, digest FROM job_objects WHERE job_id = $1::uuid AND kind = 'commLog'",
    )
    .bind(&fx.job)
    .fetch_all(&fx.world.pool)
    .await
    .unwrap();
    assert_eq!(rows, [("finished".to_owned(), hex(&sha256(&first)))]);
    let (_, key) = fx.upload_of("commLog").await;
    assert!(read_all(&fx.store, &key).await.unwrap() == first);
    // A number is never reused: the next entry is the third, so no entry of the ledger was
    // left behind to be answered with its own number.
    assert_eq!(fx.enqueue("commLog", &second_file).await, 3);
    fx.finish().await;
}

/// ADR-526 item 1: an `open` row of the same job and generation with another declaration is
/// replaced by the agent's begin, and the new object is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_changed_while_its_upload_was_open_replaces_the_open_row_and_is_stored() {
    let fx = Fixture::new().await;
    let first = content(7, 3_000);
    let second = content(8, 4_000);
    let first_file = fx.env.home.path().join("first.log");
    let second_file = fx.env.home.path().join("second.log");
    std::fs::write(&first_file, &first).unwrap();
    std::fs::write(&second_file, &second).unwrap();

    // The store gives no part URL: the row is begun and stays open.
    fx.gate.refuse_from.store(1, Ordering::SeqCst);
    assert_eq!(fx.enqueue("commLog", &first_file).await, 1);
    let mut agent = fx.start_agent("connect-1.log");
    fx.until("the first part to be asked for", &mut agent, || async {
        match fx.row("commLog").await {
            Some((_, key, _)) => fx.gate.refused_for(&key) >= 1,
            None => false,
        }
    })
    .await;
    agent.kill();
    let (state, ..) = fx.row("commLog").await.unwrap();
    assert_eq!(state, "open");

    // The first log's file goes while the agent is down: the next run's source check abandons the
    // entry, and its row stays open on the server.
    let len_with_entry = fx.ledger_len();
    std::fs::remove_file(&first_file).unwrap();
    fx.gate.refuse_from.store(0, Ordering::SeqCst);
    let mut agent = fx.start_agent("connect-2.log");
    fx.until(
        "the abandoned entry to leave the ledger",
        &mut agent,
        || async { fx.ledger_len() < len_with_entry },
    )
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }
    let (state, ..) = fx.row("commLog").await.unwrap();
    assert_eq!(state, "open");

    // The changed log is a new entry for the same job and generation, with a number of its own.
    assert_eq!(fx.enqueue("commLog", &second_file).await, 2);
    let mut agent = fx.start_agent("connect-3.log");
    fx.until("the changed log to be finished", &mut agent, || async {
        let finished: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM job_objects \
             WHERE job_id = $1::uuid AND kind = 'commLog' AND state = 'finished'",
        )
        .bind(&fx.job)
        .fetch_one(&fx.world.pool)
        .await
        .unwrap();
        finished == 1
    })
    .await;
    let status = agent.stop().await;
    if cfg!(unix) {
        assert_eq!(status, Some(0), "{}", agent.log_text());
    }

    let mut rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT state, digest FROM job_objects WHERE job_id = $1::uuid AND kind = 'commLog'",
    )
    .bind(&fx.job)
    .fetch_all(&fx.world.pool)
    .await
    .unwrap();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("failed".to_owned(), hex(&sha256(&first))),
            ("finished".to_owned(), hex(&sha256(&second)))
        ]
    );
    let finished_key: String = sqlx::query_scalar(
        "SELECT storage_key FROM job_objects \
         WHERE job_id = $1::uuid AND kind = 'commLog' AND state = 'finished'",
    )
    .bind(&fx.job)
    .fetch_one(&fx.world.pool)
    .await
    .unwrap();
    let key = ObjectKey::parse(&finished_key).unwrap();
    assert!(read_all(&fx.store, &key).await.unwrap() == second);
    fx.finish().await;
}

/// What the first run may have asked for before the cut: parts 1 and 2 (a failed attempt may
/// have asked again), never part 3, which comes after the cut part.
fn first_run_asked_only_up_to_the_cut_part(asked: &[u16]) -> bool {
    asked.iter().all(|part| *part <= 2) && asked.contains(&1) && asked.contains(&2)
}

/// What the second run must have asked for: never part 1, which was stored; part 2 again, which
/// was cut; and part 3 after the last request for part 2 (a refused attempt may repeat either).
fn second_run_resent_the_cut_part_and_not_the_stored_one(asked: &[u16]) -> bool {
    let Some(last_two) = asked.iter().rposition(|part| *part == 2) else {
        return false;
    };
    !asked.contains(&1) && asked[last_two..].contains(&3)
}

#[test]
fn the_url_checks_accept_retries_and_refuse_a_resent_stored_part() {
    assert!(first_run_asked_only_up_to_the_cut_part(&[1, 2]));
    assert!(first_run_asked_only_up_to_the_cut_part(&[1, 1, 2]));
    assert!(!first_run_asked_only_up_to_the_cut_part(&[1]));
    assert!(!first_run_asked_only_up_to_the_cut_part(&[1, 2, 3]));
    assert!(second_run_resent_the_cut_part_and_not_the_stored_one(&[
        2, 3
    ]));
    assert!(second_run_resent_the_cut_part_and_not_the_stored_one(&[
        2, 2, 3
    ]));
    // The agent resends the stored part, never resends the cut one, or sends part 3 first.
    assert!(!second_run_resent_the_cut_part_and_not_the_stored_one(&[
        1, 2, 3
    ]));
    assert!(!second_run_resent_the_cut_part_and_not_the_stored_one(&[3]));
    assert!(!second_run_resent_the_cut_part_and_not_the_stored_one(&[
        3, 2
    ]));
}
