//! The control channel session library's cases (ADR-471's case table; the row's letter and number
//! begin each test's name). The loop runs against an in-process fake server over
//! `tokio::io::duplex` on a paused clock, through the private dial seam. Two smoke tests run over
//! real loopback in real time and never pause.
//!
//! Keys, tokens, challenges and nonces are made at run time, and no assertion prints one: the
//! checks compare with `assert!` and a fixed message. Nothing here sleeps for a fixed real time;
//! a paused clock moves only when every task is waiting, so what a test waits for is an event
//! (a connection, a frame, a phase) within a bounded virtual time.

use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use shared_crypto::proof::{Audience, ProofTranscript, verify_proof};
use shared_crypto::registration::RegistrationCode;
use shared_crypto::{SignError, SignErrorKind, Signature, SigningKey};
use shared_proto::{
    AgentId, AgentMessage, CLOSE_CODE_TOO_BIG, CONTROL_SUBPROTOCOL, INSTRUCTION_VERSION, JobId,
    JobInstruction, JobKind, LogUploadOutcome, MAX_CONTROL_MESSAGE_LEN, OfflineKitOutcome,
    ServerMessage, VciId, Vin,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{self, Message};

use super::channel::{self, CONTROL_PATH, HEARTBEAT};
use super::dial::{Dialled, Stream};
use super::exchange::{CHALLENGE_PATH, SESSION_PATH};
use super::*;
use crate::answer_proof::TestProver;
use crate::identity::load_or_create;
use crate::identity::store::{MemoryStore, SecretName};
use crate::instruction::VerifiedInstruction;
use crate::log_upload::{Handled as LogHandled, NoLogUploads};
use crate::offline_kit::receive::{Answering, KitOffer, NoOfflineKits};
use crate::outbox::{Kind, Outbox, Probe};
use crate::registration::{Request as RegisterRequest, register_in};
use crate::server_http::Timeouts;

/// The longest a test waits for anything, in (paused) time: a test that waits this long has failed.
const DEADLINE: Duration = Duration::from_secs(3600);
/// How far a measured instant may lie past the scheduled one: the clock ticks in milliseconds and
/// each step of a chain may round up once.
const TOL: Duration = Duration::from_millis(50);
const ORIGIN: &str = "http://127.0.0.1:8080";
const AGENT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
/// The registered owner, and the operator of every command a test means to be accepted.
const OWNER_ID: &str = "owner-1";
/// An operator of the same tenant who is not the owner.
const OTHER_OPERATOR: &str = "operator-2";
const JOB_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f";

// ---------------------------------------------------------------------------------------------
// The log

/// The captured log, with the queries the tests make of it.
#[derive(Clone)]
struct Log(crate::test_log::Log);

impl Log {
    fn text(&self) -> String {
        self.0.text()
    }

    fn lines(&self, level: &str) -> Vec<String> {
        self.text()
            .lines()
            .filter(|line| line.contains(level))
            .map(str::to_owned)
            .collect()
    }

    /// The warnings whose line holds `word`.
    fn warns(&self, word: &str) -> usize {
        self.lines("WARN")
            .iter()
            .filter(|line| line.contains(word))
            .count()
    }

    fn contains(&self, word: &str) -> bool {
        self.text().contains(word)
    }
}

// ---------------------------------------------------------------------------------------------
// The dial

/// What a test can do to the client's end of every connection.
#[derive(Default)]
struct Flags {
    fail_read: AtomicBool,
    fail_write: AtomicBool,
    stall_write: AtomicBool,
}

/// The client's end of a duplex pipe, with faults a test switches on.
struct Flaky {
    inner: DuplexStream,
    flags: Arc<Flags>,
}

impl AsyncRead for Flaky {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.flags.fail_read.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Flaky {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.flags.fail_write.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if self.flags.stall_write.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.flags.fail_write.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if self.flags.stall_write.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// One dial the loop made: when, and the server's end (none when the dial was refused or hangs).
type Dialed = (Instant, Option<DuplexStream>);

struct FakeDial {
    conns: mpsc::UnboundedSender<Dialed>,
    refuse: AtomicBool,
    hang: AtomicBool,
    flags: Arc<Flags>,
}

impl Dial for FakeDial {
    fn dial(&self) -> Dialled<'_> {
        Box::pin(async move {
            let at = Instant::now();
            if self.hang.load(Ordering::SeqCst) {
                let _ = self.conns.send((at, None));
                std::future::pending::<()>().await;
            }
            if self.refuse.load(Ordering::SeqCst) {
                let _ = self.conns.send((at, None));
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            let (client, server) = tokio::io::duplex(1 << 20);
            let _ = self.conns.send((at, Some(server)));
            Ok(Box::new(Flaky {
                inner: client,
                flags: Arc::clone(&self.flags),
            }) as Stream)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The state directory, the record and the key

struct Fixture {
    origin: String,
    dir: tempfile::TempDir,
    key: Arc<SigningKey>,
    /// The key whose public half the record names as the instruction key.
    instruction: Arc<SigningKey>,
}

fn record_for(public: &PublicKey, origin: &str) -> Record {
    record_with(
        public,
        origin,
        &SigningKey::generate().unwrap().public_key(),
    )
}

fn record_with(public: &PublicKey, origin: &str, instruction: &PublicKey) -> Record {
    Record {
        agent_id: AGENT_ID.to_owned(),
        owner_id: OWNER_ID.to_owned(),
        preset: "personal".to_owned(),
        allow_remote: false,
        server_origin: origin.to_owned(),
        instruction_key_pem: instruction.to_spki_pem(),
        instruction_key_id: instruction.fingerprint_hex(),
        agent_key_fingerprint: public.fingerprint_hex(),
        approval_port: None,
    }
}

impl Fixture {
    fn with_origin(origin: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(DIR_NAME)).unwrap();
        std::fs::create_dir(dir.path().join(record::DIR_NAME)).unwrap();
        let key = Arc::new(SigningKey::generate().unwrap());
        let instruction = Arc::new(SigningKey::generate().unwrap());
        let fixture = Fixture {
            origin: origin.to_owned(),
            dir,
            key,
            instruction,
        };
        fixture.write(&record_with(
            &fixture.key.public_key(),
            origin,
            &fixture.instruction.public_key(),
        ));
        fixture
    }

    fn new() -> Fixture {
        Fixture::with_origin(ORIGIN)
    }

    /// The server's side of the answer proof: signs with the key the record names as the
    /// instruction key.
    fn prover(&self) -> TestProver {
        TestProver::new(Arc::clone(&self.instruction), &self.origin, AGENT_ID)
    }

    fn control_dir(&self) -> PathBuf {
        self.dir.path().join(DIR_NAME)
    }

    fn registration_dir(&self) -> PathBuf {
        self.dir.path().join(record::DIR_NAME)
    }

    fn record_path(&self) -> PathBuf {
        self.registration_dir().join(record::RECORD_FILE)
    }

    fn connection_lock(&self) -> PathBuf {
        self.control_dir().join(LOCK_FILE)
    }

    fn registration_lock(&self) -> PathBuf {
        self.registration_dir().join(record::LOCK_FILE)
    }

    fn write(&self, record: &Record) {
        std::fs::write(
            self.record_path(),
            serde_json::to_vec_pretty(record).unwrap(),
        )
        .unwrap();
    }

    /// Step 1 with the installed origin the fixture's record names, so the comparison with the
    /// installation file passes; the origin tests give their own ([`Fixture::open_installed`]).
    fn open(&self) -> Result<Opened, ControlError> {
        let installed = std::fs::read(self.record_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|json| json["server_origin"].as_str().map(str::to_owned))
            .and_then(|text| ServerOrigin::parse(&text).ok())
            .unwrap_or_else(|| ServerOrigin::parse(ORIGIN).unwrap());
        self.open_installed(&installed)
    }

    /// Step 1 against the origin `installed` that the installation file names.
    fn open_installed(&self, installed: &ServerOrigin) -> Result<Opened, ControlError> {
        open_in(&self.control_dir(), &self.registration_dir(), installed)
    }

    /// Whether both lock files can be taken now (and are released again at once).
    fn locks_are_free(&self) -> bool {
        let connection = WriterLock::at(&self.connection_lock());
        let registration = WriterLock::at(&self.registration_lock());
        connection.is_ok() && registration.is_ok()
    }
}

/// An agent key of the kind the store gives, holding `signing`.
fn agent_key_for(signing: &SigningKey) -> AgentKey {
    let store = MemoryStore::new();
    let name = SecretName::agent_key(OperatingMode::User);
    store.insert_raw(&name, &signing.to_pkcs8_der());
    let lock_dir = tempfile::tempdir().unwrap();
    load_or_create(
        &store,
        &name,
        &|| Ok(lock_dir.path().to_owned()),
        Duration::from_millis(100),
    )
    .unwrap()
}

// ---------------------------------------------------------------------------------------------
// The environment: the loop under test and the fake server's side

fn failing_random() -> Result<[u8; 32], RandomError> {
    Err(RandomError::new("test: no randomness"))
}

fn panicking_random() -> Result<[u8; 32], RandomError> {
    panic!("a scripted panic in the task");
}

/// A signer that cannot sign.
struct BrokenSigner(Arc<SigningKey>);

impl Signer for BrokenSigner {
    fn public_key(&self) -> PublicKey {
        self.0.public_key()
    }

    fn sign(&self, _: &[u8]) -> Result<Signature, SignError> {
        Err(SignError::new(SignErrorKind::Failed))
    }
}

struct Opts {
    random: fn() -> Result<[u8; 32], RandomError>,
    /// The reconnection jitter's draw; `u32::MAX`, the whole delay, unless a test sets it.
    jitter: fn() -> u32,
    broken_signer: bool,
    origin: &'static str,
    /// The record's preset.
    preset: &'static str,
    /// A hook on the outbox's write path.
    probe: Option<Probe>,
    /// A hook on the issue-time mark's write path.
    mark_probe: Option<Probe>,
    /// A hook on the received-jobs ledger's write path.
    ledger_probe: Option<Probe>,
    /// What log requests go to, in place of the scripted handler.
    log_uploads: Option<Arc<dyn LogUploads>>,
    /// What offered offline kits go to; the refusing default unless a test brings one.
    offline_kits: Option<Arc<dyn OfflineKits>>,
    /// Gives the session the agent's own job intake over the fixture's stores, in place of the
    /// recording one.
    job_intake: bool,
    /// The capabilities report the session sends; none unless a test brings one.
    capabilities: Option<Reporter>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            random: shared_crypto::random_32,
            jitter: || u32::MAX,
            broken_signer: false,
            origin: ORIGIN,
            preset: "personal",
            probe: None,
            mark_probe: None,
            ledger_probe: None,
            log_uploads: None,
            offline_kits: None,
            job_intake: false,
            capabilities: None,
        }
    }
}

/// An object source that refuses everything: no job of these tests gets as far as a document.
struct NoObjects;

impl crate::intake::Objects for NoObjects {
    fn fetch_all<'a>(
        &'a self,
        _instruction: &'a VerifiedInstruction,
        _attempts: u32,
    ) -> crate::intake::ObjectFuture<'a, Vec<crate::fetch::Fetched>> {
        Box::pin(std::future::ready(Err(crate::fetch::FetchError::Refused {
            why: "test",
            status: Some(404),
        })))
    }

    fn read_document<'a>(
        &'a self,
        _instruction: &'a VerifiedInstruction,
        _digest: &'a [u8; 32],
        _attempts: u32,
    ) -> crate::intake::ObjectFuture<'a, Vec<u8>> {
        Box::pin(std::future::ready(Err(crate::fetch::FetchError::Refused {
            why: "test",
            status: Some(404),
        })))
    }

    fn read_plan<'a>(
        &'a self,
        _instruction: &'a VerifiedInstruction,
        _attempts: u32,
    ) -> crate::intake::ObjectFuture<'a, crate::fetch::PlanObjects> {
        Box::pin(std::future::ready(Err(crate::fetch::FetchError::Refused {
            why: "test",
            status: Some(404),
        })))
    }
}

/// A VCI lookup that knows no VCI.
struct NoVcis;

impl crate::vci_shell::VciLookup for NoVcis {
    fn find(
        &self,
        vci: &str,
    ) -> Result<crate::vci_shell::VciRoute, crate::vci_shell::VciShellError> {
        Err(crate::vci_shell::VciShellError::UnknownVci {
            vci: vci.to_owned(),
        })
    }
}

/// The agent's job intake over the stores of the fixture.
fn job_intake(
    fx: &Fixture,
    outbox: &SharedOutbox,
    marks: &IssueMark,
    ledger: &ReceivedJobs,
    outcomes: &OutcomeRecord,
    clock: &Arc<TestClock>,
) -> (Arc<crate::intake::JobIntake>, crate::intake::Handle) {
    let uploads = fx.dir.path().join("uploads");
    std::fs::create_dir_all(&uploads).unwrap();
    let journal = fx.dir.path().join("journal");
    crate::intake::start(crate::intake::Parts {
        objects: Arc::new(NoObjects),
        vcis: Arc::new(NoVcis),
        workers: Arc::new(crate::vci_shell::LaunchedWorkers),
        mode: OperatingMode::User,
        journal_dir: Arc::new(move || Ok(journal.clone())),
        outbox: outbox.clone(),
        uploads: crate::uploader::SharedLedger::new(
            crate::upload_ledger::UploadLedger::open_in(&uploads, AGENT_ID).unwrap(),
        ),
        marks: marks.clone(),
        clock: Arc::<TestClock>::clone(clock),
        outcomes: outcomes.clone(),
        resume: crate::intake::Resume::for_test(
            ledger.clone(),
            &fx.registration_dir(),
            AGENT_ID,
            fx.key.public_key(),
            Vec::new(),
        ),
    })
}

/// The outbox of the fixture's agent in its state directory.
fn open_outbox(fx: &Fixture, probe: Option<Probe>) -> SharedOutbox {
    let dir = fx.dir.path().join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let probe = probe.unwrap_or_else(|| Box::new(|_| Ok(())));
    SharedOutbox::new(Outbox::open_with(&dir, AGENT_ID, probe).unwrap())
}

/// The device clock of a test: a time it can set, and a count of the reads.
struct TestClock {
    now: AtomicU64,
    reads: AtomicUsize,
}

/// The device time a test starts at: below every deadline the fixtures sign (2000), so the cases
/// that do not mean to expire a job do not.
const DEVICE_NOW: u64 = 500;

impl TestClock {
    fn at(now: u64) -> Arc<TestClock> {
        Arc::new(TestClock {
            now: AtomicU64::new(now),
            reads: AtomicUsize::new(0),
        })
    }

    fn set(&self, now: u64) {
        self.now.store(now, Ordering::SeqCst);
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl Clock for TestClock {
    fn now_unix(&self) -> u64 {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.now.load(Ordering::SeqCst)
    }
}

/// The issue-time mark of the fixture's agent in its registration directory.
fn open_marks(fx: &Fixture, probe: Option<Probe>) -> IssueMark {
    let probe = probe.unwrap_or_else(|| Box::new(|_| Ok(())));
    IssueMark::open_with(&fx.registration_dir(), AGENT_ID, probe).unwrap()
}

/// The received-jobs ledger of the fixture's agent in its registration directory.
fn open_ledger(fx: &Fixture, probe: Option<Probe>) -> ReceivedJobs {
    let probe = probe.unwrap_or_else(|| Box::new(|_| Ok(())));
    ReceivedJobs::open_with(&fx.registration_dir(), AGENT_ID, probe).unwrap()
}

fn open_outcomes(fx: &Fixture) -> OutcomeRecord {
    OutcomeRecord::open_in(&fx.registration_dir(), AGENT_ID).unwrap()
}

/// An intake that keeps what it was given: the job ID and the envelope. It can be made to fail
/// (the instruction is still kept, so a test sees what was handed over) or to never finish.
#[derive(Default)]
struct RecordingIntake {
    taken: Mutex<Vec<(String, Vec<u8>)>>,
    /// The job and generation of each [`Intake::received`] call.
    received: Mutex<Vec<(String, u64)>>,
    /// The job of each [`Intake::cancel`] call.
    cancelled: Mutex<Vec<String>>,
    fail: AtomicBool,
    hang: AtomicBool,
}

impl RecordingIntake {
    fn calls(&self) -> usize {
        self.taken.lock().unwrap().len()
    }
}

impl Intake for RecordingIntake {
    fn cancel(&self, job_id: &str) {
        self.cancelled.lock().unwrap().push(job_id.to_owned());
    }

    fn received(&self, job_id: &str, generation: u64) {
        self.received
            .lock()
            .unwrap()
            .push((job_id.to_owned(), generation));
    }

    fn take(&self, instruction: VerifiedInstruction) -> Taken<'_> {
        self.taken.lock().unwrap().push((
            instruction.instruction().job_id.0.clone(),
            instruction.envelope().to_vec(),
        ));
        let (fail, hang) = (
            self.fail.load(Ordering::SeqCst),
            self.hang.load(Ordering::SeqCst),
        );
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            if fail { Err(IntakeError) } else { Ok(()) }
        })
    }
}

/// A log-request handler that records what it was asked and answers a scripted outcome. It can
/// be held until the test releases it, which stands for a log that takes long to hash.
struct ScriptedLogUploads {
    asked: Mutex<Vec<(String, u64)>>,
    outcome: Mutex<Option<LogUploadOutcome>>,
    /// Whether a call waits for [`ScriptedLogUploads::release`].
    hold: AtomicBool,
    /// A call has started.
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
}

impl Default for ScriptedLogUploads {
    fn default() -> Self {
        Self {
            asked: Mutex::default(),
            outcome: Mutex::new(Some(LogUploadOutcome::Queued)),
            hold: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            gate: tokio::sync::Semaphore::new(0),
        }
    }
}

impl ScriptedLogUploads {
    fn asked(&self) -> Vec<(String, u64)> {
        self.asked.lock().unwrap().clone()
    }

    /// Lets one held call finish.
    fn release(&self) {
        self.gate.add_permits(1);
    }
}

impl LogUploads for ScriptedLogUploads {
    fn handle(&self, job_id: String, generation: u64, _cancel: Arc<AtomicBool>) -> LogHandled<'_> {
        self.asked.lock().unwrap().push((job_id, generation));
        Box::pin(async move {
            self.entered.notify_one();
            if self.hold.load(Ordering::SeqCst) {
                self.gate.acquire().await.unwrap().forget();
            }
            let outcome = *self.outcome.lock().unwrap();
            outcome.ok_or(LogUploadError::Task(None))
        })
    }
}

struct Env {
    fx: Fixture,
    intake: Arc<RecordingIntake>,
    log_uploads: Arc<ScriptedLogUploads>,
    /// What the session's log requests go to: the scripted handler unless a test brings its own.
    log_seam: Arc<dyn LogUploads>,
    /// `None` only while a restart has the outbox closed.
    outbox: Option<SharedOutbox>,
    /// `None` only while a restart has the mark store closed.
    marks: Option<IssueMark>,
    /// `None` only while a restart has the ledger closed.
    ledger: Option<ReceivedJobs>,
    /// `None` only while a restart has the outcome record closed.
    outcomes: Option<OutcomeRecord>,
    clock: Arc<TestClock>,
    handle: Handle,
    conns: mpsc::UnboundedReceiver<Dialed>,
    dial: Arc<FakeDial>,
    log: Log,
    started: Instant,
    /// The session's capabilities report, kept for a restart.
    capabilities: Reporter,
    /// The agent's own intake, when the test asked for it.
    _job_intake: Option<crate::intake::Handle>,
    // Dropped last: the log stays captured until the loop has ended.
    _capture: crate::test_log::Capture,
}

type Ws = WebSocketStream<DuplexStream>;

/// What the upgrade request carried, and the proofs the fake server put on its 101.
#[derive(Default, Clone)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
    proofs: Vec<String>,
}

impl Seen {
    /// The upgrade's nonce and the 101's proofs: values the log must not hold.
    fn secrets(&self) -> Vec<String> {
        self.header("ngr-nonce")
            .into_iter()
            .map(str::to_owned)
            .chain(self.proofs.iter().cloned())
            .collect()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A session request as the fake server read it: its JSON and the exact bytes, which the server's
/// proof of the answer covers.
struct Session {
    json: serde_json::Value,
    raw: Vec<u8>,
}

impl std::ops::Index<&str> for Session {
    type Output = serde_json::Value;

    fn index(&self, index: &str) -> &serde_json::Value {
        &self.json[index]
    }
}

/// What one exchange gave: when it began, the token, and the secrets the log must not hold.
struct Exchanged {
    at: Instant,
    token: String,
    secrets: Vec<String>,
}

impl Env {
    fn new() -> Env {
        Env::with(Opts::default())
    }

    fn with(opts: Opts) -> Env {
        let capture = crate::test_log::capture(tracing::Level::DEBUG);
        let log = Log(capture.log());
        let fx = Fixture::with_origin(opts.origin);
        if opts.preset != "personal" {
            let mut record = Record::read(&fx.record_path()).unwrap();
            record.preset = opts.preset.to_owned();
            fx.write(&record);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let dial = Arc::new(FakeDial {
            conns: tx,
            refuse: AtomicBool::new(false),
            hang: AtomicBool::new(false),
            flags: Arc::new(Flags::default()),
        });
        let signer: Arc<dyn Signer + Send + Sync> = if opts.broken_signer {
            Arc::new(BrokenSigner(Arc::clone(&fx.key)))
        } else {
            Arc::<SigningKey>::clone(&fx.key)
        };
        let intake = Arc::new(RecordingIntake::default());
        let log_uploads = Arc::new(ScriptedLogUploads::default());
        let log_seam: Arc<dyn LogUploads> = opts
            .log_uploads
            .unwrap_or_else(|| Arc::<ScriptedLogUploads>::clone(&log_uploads));
        let outbox = open_outbox(&fx, opts.probe);
        let marks = open_marks(&fx, opts.mark_probe);
        let ledger = open_ledger(&fx, opts.ledger_probe);
        let outcomes = open_outcomes(&fx);
        let clock = TestClock::at(DEVICE_NOW);
        let capabilities = opts.capabilities.unwrap_or_else(|| Reporter::fixed(None));
        let (session_intake, job_intake): (Arc<dyn Intake>, _) = if opts.job_intake {
            let (job_intake, handle) = job_intake(&fx, &outbox, &marks, &ledger, &outcomes, &clock);
            (job_intake, Some(handle))
        } else {
            (Arc::<RecordingIntake>::clone(&intake), None)
        };
        let seams = Seams {
            dial: Arc::<FakeDial>::clone(&dial),
            signer,
            random: opts.random,
            jitter: opts.jitter,
            intake: session_intake,
            outbox: outbox.clone(),
            marks: marks.clone(),
            clock: Arc::<TestClock>::clone(&clock),
            ledger: ledger.clone(),
            outcomes: outcomes.clone(),
            log_uploads: Arc::clone(&log_seam),
            offline_kits: opts.offline_kits.unwrap_or_else(|| Arc::new(NoOfflineKits)),
            capabilities: capabilities.clone(),
        };
        let started = Instant::now();
        let handle = fx
            .open()
            .unwrap()
            .start_with(&fx.key.public_key(), seams)
            .unwrap();
        Env {
            fx,
            intake,
            log_uploads,
            log_seam,
            outbox: Some(outbox),
            marks: Some(marks),
            ledger: Some(ledger),
            outcomes: Some(outcomes),
            clock,
            handle,
            conns: rx,
            dial,
            log,
            started,
            capabilities,
            _job_intake: job_intake,
            _capture: capture,
        }
    }

    fn outbox(&self) -> &SharedOutbox {
        self.outbox.as_ref().expect("the outbox is open")
    }

    /// Appends a `jobState` event with the state's name; returns its number.
    async fn append(&self, state: &'static str) -> u64 {
        append_event(self.outbox(), state).await
    }

    /// Stops the session, waits for its end and starts a new one on the same state directory, as
    /// a restart of the process would: the outbox is opened again from its file.
    async fn restart(&mut self) {
        self.restart_with_probes(None, None).await;
    }

    /// [`Env::restart`] with a hook on the new mark store's write path.
    async fn restart_with_mark_probe(&mut self, mark_probe: Option<Probe>) {
        self.restart_with_probes(mark_probe, None).await;
    }

    async fn restart_with_probes(
        &mut self,
        mark_probe: Option<Probe>,
        ledger_probe: Option<Probe>,
    ) {
        self.handle.stop();
        self.handle.stopped().await;
        self.outbox = None;
        self.marks = None;
        self.ledger = None;
        self.outcomes = None;
        let outbox = open_outbox(&self.fx, None);
        let marks = open_marks(&self.fx, mark_probe);
        let ledger = open_ledger(&self.fx, ledger_probe);
        let outcomes = open_outcomes(&self.fx);
        let seams = Seams {
            dial: Arc::<FakeDial>::clone(&self.dial),
            signer: Arc::<SigningKey>::clone(&self.fx.key),
            random: shared_crypto::random_32,
            jitter: || u32::MAX,
            intake: Arc::<RecordingIntake>::clone(&self.intake),
            outbox: outbox.clone(),
            marks: marks.clone(),
            clock: Arc::<TestClock>::clone(&self.clock),
            ledger: ledger.clone(),
            outcomes: outcomes.clone(),
            log_uploads: Arc::clone(&self.log_seam),
            offline_kits: Arc::new(NoOfflineKits),
            capabilities: self.capabilities.clone(),
        };
        self.handle = self
            .fx
            .open()
            .unwrap()
            .start_with(&self.fx.key.public_key(), seams)
            .unwrap();
        self.outbox = Some(outbox);
        self.marks = Some(marks);
        self.ledger = Some(ledger);
        self.outcomes = Some(outcomes);
    }

    /// The commands answered `commandAck` and `commandRejected` so far.
    fn counts(&self) -> (u64, u64) {
        let status = self.status();
        (status.commands_acknowledged, status.commands_rejected)
    }

    fn status(&self) -> Status {
        self.handle.status().borrow().clone()
    }

    async fn wait_phase(&self, phase: Phase) {
        let mut status = self.handle.status();
        let seen = tokio::time::timeout(DEADLINE, status.wait_for(|s| s.phase == phase)).await;
        assert!(matches!(seen, Ok(Ok(_))), "the phase was not reached");
    }

    /// Waits until `count` commands are answered, whichever way.
    async fn wait_commands(&self, count: u64) {
        let mut status = self.handle.status();
        let seen = tokio::time::timeout(
            DEADLINE,
            status.wait_for(|s| s.commands_acknowledged + s.commands_rejected >= count),
        )
        .await;
        assert!(matches!(seen, Ok(Ok(_))), "the commands were not answered");
    }

    /// The next dial of the loop, whatever became of it.
    async fn dialed(&mut self) -> Dialed {
        tokio::time::timeout(DEADLINE, self.conns.recv())
            .await
            .expect("the agent did not dial in time")
            .expect("the dial seam is gone")
    }

    /// The next dial, which must have reached the fake server.
    async fn conn(&mut self) -> (Instant, DuplexStream) {
        let (at, stream) = self.dialed().await;
        (at, stream.expect("the dial was refused"))
    }

    /// The next dial and the request on it.
    async fn request(&mut self) -> (Instant, DuplexStream, Req) {
        let (at, mut stream) = self.conn().await;
        let req = read_req(&mut stream).await;
        (at, stream, req)
    }

    /// An attempt's first request: the challenge. Answers it with `status`.
    async fn fail_challenge(
        &mut self,
        status: u16,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Instant {
        let (at, mut stream, req) = self.request().await;
        assert!(
            req.is_post(CHALLENGE_PATH),
            "an attempt starts with a challenge"
        );
        reply(&mut stream, status, headers, body).await;
        at
    }

    /// An attempt's challenge, answered with a good one.
    async fn challenge(&mut self) -> (Instant, [u8; 32]) {
        let (at, mut stream, req) = self.request().await;
        assert!(
            req.is_post(CHALLENGE_PATH),
            "an attempt starts with a challenge"
        );
        assert!(req.body.is_empty(), "the challenge request has no body");
        let challenge = shared_crypto::random_32().unwrap();
        json_reply(&mut stream, 200, &challenge_body(&challenge)).await;
        (at, challenge)
    }

    /// The session request for `challenge`, checked: the agent ID, the challenge and a proof that
    /// verifies. Returns the stream to answer on and the body.
    async fn session(&mut self, challenge: [u8; 32]) -> (Instant, DuplexStream, Session) {
        let (at, stream, req) = self.request().await;
        assert!(
            req.is_post(SESSION_PATH),
            "the session request follows the challenge"
        );
        let body = req.json();
        assert!(body["agentId"] == AGENT_ID, "the agent ID is the record's");
        assert!(
            body["challenge"] == STANDARD.encode(challenge),
            "the challenge is the one given"
        );
        let nonce: [u8; 32] = STANDARD
            .decode(body["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let proof =
            Signature::from_bytes(&STANDARD.decode(body["proof"].as_str().unwrap()).unwrap())
                .unwrap();
        let audience = Audience::parse_canonical(ORIGIN).unwrap();
        let transcript = ProofTranscript::new(&audience, AGENT_ID, challenge, nonce).unwrap();
        assert!(
            verify_proof(&self.fx.key.public_key(), &transcript, &proof).is_ok(),
            "the proof verifies"
        );
        assert_eq!(
            body.as_object().unwrap().len(),
            4,
            "the body has four properties"
        );
        assert!(
            req.header("ngr-nonce").is_none(),
            "the session route reads no nonce header"
        );
        (
            at,
            stream,
            Session {
                json: body,
                raw: req.body,
            },
        )
    }

    /// Challenge and session request, up to the point where the session route answers.
    async fn until_session(&mut self) -> (Instant, DuplexStream, Session) {
        let (_, challenge) = self.challenge().await;
        self.session(challenge).await
    }

    /// A whole exchange that ends in a token.
    async fn exchange(&mut self) -> Exchanged {
        let (at, challenge) = self.challenge().await;
        let (_, mut stream, body) = self.session(challenge).await;
        let token = token_text();
        let server_proof = self
            .proved_reply(&mut stream, &body, 200, &token_body(&token))
            .await;
        let secrets = ["challenge", "nonce", "proof"]
            .iter()
            .map(|name| body[name].as_str().unwrap().to_owned())
            .chain([token.clone(), server_proof])
            .collect();
        Exchanged { at, token, secrets }
    }

    /// The answer to the session request `session`, with the server's proof of it, which is
    /// returned.
    async fn proved_reply(
        &self,
        stream: &mut DuplexStream,
        session: &Session,
        status: u16,
        body: &str,
    ) -> String {
        proved_reply(&self.fx.prover(), stream, session, status, body).await
    }

    /// The upgrade: the fake server accepts the WebSocket handshake, picks the subprotocol and
    /// proves its 101.
    async fn upgrade(&mut self) -> (Instant, Ws, Seen) {
        let prover = self.fx.prover();
        self.upgrade_with(|request| vec![upgrade_proof(&prover, request)])
            .await
    }

    /// [`Env::upgrade`] with the `Ngr-Server-Proof` values of the 101 that `proofs` gives for the
    /// request: none, one that is wrong, or two.
    async fn upgrade_with(
        &mut self,
        proofs: impl FnOnce(&Request) -> Vec<String> + Unpin,
    ) -> (Instant, Ws, Seen) {
        let (at, stream) = self.conn().await;
        let seen = Arc::new(Mutex::new(Seen::default()));
        let ws = accept_ws_with(stream, Arc::clone(&seen), proofs).await;
        let seen = seen.lock().unwrap().clone();
        (at, ws, seen)
    }

    /// An exchange and an upgrade: the 101 is given, `hello` is not.
    async fn upgraded(&mut self) -> (Instant, Ws) {
        let exchanged = self.exchange().await;
        let (_, ws, seen) = self.upgrade().await;
        let bearer = format!("Bearer {}", exchanged.token);
        assert!(
            seen.header("authorization") == Some(bearer.as_str()),
            "the bearer token"
        );
        (exchanged.at, ws)
    }

    /// A connection with `hello` read: the instant of `hello` and the server's socket.
    async fn connected(&mut self, heartbeat_secs: u32) -> (Instant, Ws) {
        let (_, mut ws) = self.upgraded().await;
        send(&mut ws, &hello(heartbeat_secs)).await;
        let at = Instant::now();
        self.wait_phase(Phase::Connected).await;
        (at, ws)
    }
}

// ---------------------------------------------------------------------------------------------
// The fake server: HTTP

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn is_post(&self, path: &str) -> bool {
        self.method == "POST" && self.path == path
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("the body is JSON")
    }
}

async fn read_req<S: AsyncRead + Unpin>(stream: &mut S) -> Req {
    tokio::time::timeout(DEADLINE, async {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream
                .read_exact(&mut byte)
                .await
                .expect("the request head");
            head.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let mut lines = text.split("\r\n");
        let first = lines.next().unwrap();
        let mut parts = first.split(' ');
        let method = parts.next().unwrap().to_owned();
        let path = parts.next().unwrap().to_owned();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        stream
            .read_exact(&mut body)
            .await
            .expect("the request body");
        Req {
            method,
            path,
            headers,
            body,
        }
    })
    .await
    .expect("the agent sent no request in time")
}

async fn reply<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!("HTTP/1.1 {status} Status\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.flush().await.unwrap();
    let _ = stream.shutdown().await;
}

async fn json_reply<S: AsyncWrite + Unpin>(stream: &mut S, status: u16, body: &str) {
    reply(
        stream,
        status,
        &[("Content-Type", "application/json")],
        body.as_bytes(),
    )
    .await;
}

fn challenge_body(challenge: &[u8; 32]) -> String {
    format!(r#"{{"challenge":"{}"}}"#, STANDARD.encode(challenge))
}

/// A fresh 32-byte value in padded base64: a token, or a challenge's text.
fn token_text() -> String {
    STANDARD.encode(shared_crypto::random_32().unwrap())
}

fn token_body(token: &str) -> String {
    format!(r#"{{"token":"{token}","expiresInSecs":3600}}"#)
}

/// A JSON answer to the session request `session` that carries the server's proof of it, which
/// is returned.
async fn proved_reply<S: AsyncWrite + Unpin>(
    prover: &TestProver,
    stream: &mut S,
    session: &Session,
    status: u16,
    body: &str,
) -> String {
    let proof = prover.proof_of_request(
        "POST",
        SESSION_PATH,
        None,
        &session.raw,
        status,
        body.as_bytes(),
    );
    reply(
        stream,
        status,
        &[
            ("Content-Type", "application/json"),
            ("Ngr-Server-Proof", &proof),
        ],
        body.as_bytes(),
    )
    .await;
    proof
}

/// The proof of the 101 for the upgrade request `request`, which carries the agent's nonce.
fn upgrade_proof(prover: &TestProver, request: &Request) -> String {
    let nonce = request
        .headers()
        .get("ngr-nonce")
        .expect("the upgrade carries a nonce")
        .to_str()
        .unwrap();
    prover.proof_of_request(
        "GET",
        request.uri().path_and_query().unwrap().as_str(),
        Some(nonce),
        &[],
        101,
        &[],
    )
}

// ---------------------------------------------------------------------------------------------
// The fake server: WebSocket

async fn accept_ws<S>(stream: S, seen: Arc<Mutex<Seen>>, prover: &TestProver) -> WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    accept_ws_with(stream, seen, |request| vec![upgrade_proof(prover, request)]).await
}

/// Accepts the handshake with the `Ngr-Server-Proof` values `proofs` gives for the request.
async fn accept_ws_with<S>(
    stream: S,
    seen: Arc<Mutex<Seen>>,
    proofs: impl FnOnce(&Request) -> Vec<String> + Unpin,
) -> WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    #[expect(
        clippy::result_large_err,
        reason = "the handshake callback's error type is the stack's"
    )]
    let callback =
        move |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
            let proofs = proofs(request);
            *seen.lock().unwrap() = Seen {
                path: request.uri().path().to_owned(),
                headers: request
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_ascii_lowercase(),
                            value.to_str().unwrap_or("").to_owned(),
                        )
                    })
                    .collect(),
                proofs: proofs.clone(),
            };
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(CONTROL_SUBPROTOCOL),
            );
            for proof in proofs {
                response
                    .headers_mut()
                    .append("Ngr-Server-Proof", HeaderValue::from_str(&proof).unwrap());
            }
            Ok(response)
        };
    tokio::time::timeout(
        DEADLINE,
        tokio_tungstenite::accept_hdr_async_with_config(stream, callback, None),
    )
    .await
    .expect("the handshake did not finish in time")
    .expect("the handshake")
}

async fn send(ws: &mut Ws, text: &str) {
    ws.send(Message::Text(text.into())).await.unwrap();
}

fn hello(secs: u32) -> String {
    format!(r#"{{"type":"hello","heartbeatSecs":{secs}}}"#)
}

/// The text of a `jobState` event with number `seq`, as a producer builds it.
fn event_text(seq: u64, state: &str) -> String {
    AgentMessage::AgentEvent(shared_proto::AgentEventMessage {
        seq: Some(seq),
        occurred_at_agent: None,
        event: shared_proto::AgentEventKind::JobState {
            job_id: JobId(JOB_ID.to_owned()),
            state: state.to_owned(),
            failure_code: None,
            procedure_code: None,
            detail: None,
        },
    })
    .encode()
    .unwrap()
}

/// Appends a `jobState` event to `outbox`; returns its number.
async fn append_event(outbox: &SharedOutbox, state: &'static str) -> u64 {
    outbox
        .append(Kind::Other, move |seq| event_text(seq, state))
        .await
        .unwrap()
}

/// The next message from the agent must be an event: its number and its state's name.
async fn event(ws: &mut Ws) -> (Instant, u64, String) {
    let (at, message) = got(ws).await;
    let Got::Text(text) = message else {
        panic!("an event is next, got {message:?}");
    };
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["type"], "agentEvent", "{text}");
    (
        at,
        value["seq"].as_u64().unwrap(),
        value["state"].as_str().unwrap().to_owned(),
    )
}

/// The next `count` messages must be events; returns their numbers.
async fn events(ws: &mut Ws, count: usize) -> Vec<u64> {
    let mut seqs = Vec::new();
    for _ in 0..count {
        seqs.push(event(ws).await.1);
    }
    seqs
}

fn ack(seq: u64) -> String {
    format!(r#"{{"type":"eventAck","seq":{seq}}}"#)
}

fn job_command(id: &str) -> String {
    format!(r#"{{"type":"jobCommand","commandId":"{id}","signedJob":"c2lnbmVk"}}"#)
}

/// How a signed command is spoiled.
#[derive(Clone, Copy)]
enum Tamper {
    None,
    /// Cut to a length no envelope has.
    Truncate,
    /// Sealed by a key the agent does not trust.
    ForeignKey,
    /// Sealed by a key the agent does not trust, for an operator who is not the owner.
    ForeignKeyOtherOperator,
    /// A payload byte changed after signing.
    FlipPayload,
    /// A payload byte changed after signing, in a body naming an operator who is not the owner.
    FlipPayloadOtherOperator,
    /// An unknown envelope format byte.
    Format,
    /// The body names another agent.
    OtherAgent,
    /// The body names an operator who is not the owner (the signature is good).
    OtherOperator,
    /// The body names another agent and an operator who is not the owner.
    OtherAgentAndOperator,
}

/// A `jobCommand` text and the envelope inside it.
struct Signed {
    text: String,
    envelope: Vec<u8>,
}

/// A job command the record's instruction key signed for `agent`, spoiled as `tamper` says.
fn signed_command(fx: &Fixture, id: &str, agent: &str, tamper: Tamper) -> Signed {
    signed_command_at(fx, id, agent, tamper, (1_000, 2_000))
}

/// [`signed_command`] with the instruction's issue time and start deadline (Unix seconds).
fn signed_command_at(
    fx: &Fixture,
    id: &str,
    agent: &str,
    tamper: Tamper,
    times: (u64, u64),
) -> Signed {
    signed_job_at(fx, id, (JOB_ID, GENERATION), agent, tamper, times)
}

/// The ownership generation every fixture signs unless a test names another.
const GENERATION: u64 = 7;

/// A job ID other than [`JOB_ID`], one per `n` (a canonical UUID).
fn job_n(n: u32) -> String {
    format!("0194f0a2-7c3e-7d11-8a52-{n:012x}")
}

/// A command for the job `job_id` at `generation`, signed with the instruction key and otherwise
/// as [`signed_command`] makes it.
fn signed_job(fx: &Fixture, id: &str, job_id: &str, generation: u64) -> Signed {
    signed_job_at(
        fx,
        id,
        (job_id, generation),
        AGENT_ID,
        Tamper::None,
        (1_000, 2_000),
    )
}

/// The general form: the job ID and generation, the agent, the tamper, the times.
fn signed_job_at(
    fx: &Fixture,
    id: &str,
    (job_id, generation): (&str, u64),
    agent: &str,
    tamper: Tamper,
    (issued_at, start_deadline): (u64, u64),
) -> Signed {
    use shared_crypto::instruction as envelope;
    let body = JobInstruction {
        version: INSTRUCTION_VERSION,
        job_id: JobId(job_id.to_owned()),
        ownership_generation: generation,
        agent_id: AgentId(match tamper {
            Tamper::OtherAgent | Tamper::OtherAgentAndOperator => "other-agent".to_owned(),
            _ => agent.to_owned(),
        }),
        operator_id: match tamper {
            Tamper::OtherOperator
            | Tamper::OtherAgentAndOperator
            | Tamper::ForeignKeyOtherOperator
            | Tamper::FlipPayloadOtherOperator => OTHER_OPERATOR.to_owned(),
            _ => OWNER_ID.to_owned(),
        },
        kind: JobKind::RunSequence,
        confirmation_level: shared_proto::ConfirmationLevel::GracePeriod,
        vci: VciId("vci-a".to_owned()),
        vin: Some(Vin("VIN-UNDER-TEST".to_owned())),
        document_hashes: vec![],
        artifact_hash: None,
        intended_software_version: None,
        plan_hash: None,
        issued_at,
        start_deadline,
    };
    let payload = body.encode().unwrap();
    let foreign;
    let key = match tamper {
        Tamper::ForeignKey | Tamper::ForeignKeyOtherOperator => {
            foreign = SigningKey::generate().unwrap();
            &foreign
        }
        _ => &*fx.instruction,
    };
    let mut bytes = envelope::seal(key, &payload).unwrap();
    match tamper {
        Tamper::Truncate => bytes.truncate(5),
        Tamper::FlipPayload | Tamper::FlipPayloadOtherOperator => *bytes.last_mut().unwrap() ^= 1,
        Tamper::Format => bytes[0] = bytes[0].wrapping_add(1),
        Tamper::None
        | Tamper::ForeignKey
        | Tamper::ForeignKeyOtherOperator
        | Tamper::OtherAgent
        | Tamper::OtherOperator
        | Tamper::OtherAgentAndOperator => {}
    }
    let text = format!(
        r#"{{"type":"jobCommand","commandId":"{id}","signedJob":"{}"}}"#,
        STANDARD.encode(&bytes)
    );
    Signed {
        text,
        envelope: bytes,
    }
}

/// The next message from the agent, which must be an answer to a job command.
async fn answer(ws: &mut Ws) -> (Instant, serde_json::Value) {
    let (at, message) = got(ws).await;
    let Got::Text(text) = message else {
        panic!("an answer is next, got {message:?}");
    };
    // It is a message of the agent's protocol, too.
    AgentMessage::decode(&text).unwrap();
    (at, serde_json::from_str(&text).unwrap())
}

/// What the agent sent, as the fake server reads it.
#[derive(Debug, PartialEq, Eq)]
enum Got {
    Text(String),
    Binary,
    Ping,
    Pong,
    Close(Option<u16>),
    Eof,
}

/// The next message from the agent, past the `reconcile` it sends once per connection (ADR-520
/// item 3), which the tests of the reconciliation read with [`got_any`].
async fn got<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> (Instant, Got) {
    loop {
        let (at, got) = got_any(ws).await;
        match &got {
            Got::Text(text) if text.starts_with(r#"{"type":"reconcile""#) => {}
            _ => return (at, got),
        }
    }
}

/// The next message from the agent, whatever it is.
async fn got_any<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> (Instant, Got) {
    let next = tokio::time::timeout(DEADLINE, ws.next())
        .await
        .expect("the agent sent nothing in time");
    let got = match next {
        None | Some(Err(_)) => Got::Eof,
        Some(Ok(Message::Text(text))) => Got::Text(text.as_str().to_owned()),
        Some(Ok(Message::Binary(_))) => Got::Binary,
        Some(Ok(Message::Ping(_))) => Got::Ping,
        Some(Ok(Message::Pong(_))) => Got::Pong,
        Some(Ok(Message::Close(frame))) => Got::Close(frame.map(|frame| u16::from(frame.code))),
        Some(Ok(Message::Frame(_))) => unreachable!("the stack never returns a raw frame"),
    };
    (Instant::now(), got)
}

/// The next message must be the agent's heartbeat.
async fn heartbeat(ws: &mut Ws) -> Instant {
    let (at, message) = got(ws).await;
    assert_eq!(
        message,
        Got::Text(HEARTBEAT.to_owned()),
        "a heartbeat is next"
    );
    at
}

/// The next message must be a Close with `code`; `reply` answers it, as a server's stack does.
async fn close_of(ws: &mut Ws, code: u16, reply: bool) -> Instant {
    let (at, message) = got(ws).await;
    assert_eq!(message, Got::Close(Some(code)), "a close is next");
    if reply {
        let _ = ws.flush().await;
    }
    at
}

/// Reads until the agent's Close, skipping its heartbeats; returns its code and when it came.
async fn close_after_heartbeats(ws: &mut Ws, reply: bool) -> (Instant, Option<u16>) {
    loop {
        let (at, message) = got(ws).await;
        match message {
            Got::Text(text) if text == HEARTBEAT => {}
            Got::Close(code) => {
                if reply {
                    let _ = ws.flush().await;
                }
                return (at, code);
            }
            other => panic!("unexpected from the agent: {other:?}"),
        }
    }
}

fn close_frame(code: Option<u16>) -> Message {
    Message::Close(code.map(|code| CloseFrame {
        code: CloseCode::from(code),
        // The agent must never log this text.
        reason: "reason-text-that-must-not-be-logged".into(),
    }))
}

/// Writes bytes the stack would not write: they go to the pipe as they are.
async fn raw(ws: &mut Ws, bytes: &[u8]) {
    ws.flush().await.unwrap();
    ws.get_mut().write_all(bytes).await.unwrap();
    ws.get_mut().flush().await.unwrap();
}

/// An unmasked frame with the given first byte (FIN, reserved bits, opcode).
fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    match payload.len() {
        len if len < 126 => out.push(u8::try_from(len).unwrap()),
        len if len <= 0xFFFF => {
            out.push(126);
            out.extend_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
        }
        len => {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

/// A server frame that breaks a rule of the protocol, and the code the agent closes with.
#[derive(Clone, Copy, Debug)]
enum Fault {
    TooBig,
    BadUtf8,
    Masked,
    ReservedBits,
    BadOpcode,
}

const FAULTS: [Fault; 5] = [
    Fault::TooBig,
    Fault::BadUtf8,
    Fault::Masked,
    Fault::ReservedBits,
    Fault::BadOpcode,
];

async fn inject(ws: &mut Ws, fault: Fault) -> u16 {
    match fault {
        Fault::TooBig => {
            let text = "x".repeat(MAX_CONTROL_MESSAGE_LEN + 1);
            ws.send(Message::Text(text.into())).await.unwrap();
            1009
        }
        Fault::BadUtf8 => {
            raw(ws, &frame(0x81, &[0xff, 0xfe, 0xfd])).await;
            1002
        }
        Fault::Masked => {
            let mut bytes = vec![0x81, 0x80 | 2, 1, 2, 3, 4];
            bytes.extend_from_slice(&[b'{' ^ 1, b'}' ^ 2]);
            raw(ws, &bytes).await;
            1002
        }
        Fault::ReservedBits => {
            raw(ws, &frame(0xC1, b"{}")).await;
            1002
        }
        Fault::BadOpcode => {
            raw(ws, &frame(0x83, b"x")).await;
            1002
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Time

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// `at` is `want` seconds after `base`, give or take the clock's rounding.
fn assert_after(base: Instant, at: Instant, want: u64, what: &str) {
    let got = at.saturating_duration_since(base);
    assert!(
        got >= secs(want) && got < secs(want) + TOL,
        "{what}: wanted {want} s after the base, got {got:?}"
    );
}

/// The whole seconds between consecutive instants.
fn gaps(times: &[Instant]) -> Vec<u64> {
    times
        .windows(2)
        .map(|pair| (pair[1] - pair[0] + Duration::from_millis(500)).as_secs())
        .collect()
}

/// The delays the waits use after each failed attempt of an unbroken run of failures that take no
/// time: 1, 2, 4 and so on up to 60 seconds.
fn ord_delays(count: usize) -> Vec<u64> {
    (0..count).map(|k| (1u64 << k.min(6)).min(60)).collect()
}

/// Sleeps until `at`: a paused clock moves to it when everything else waits.
async fn until(at: Instant) {
    tokio::time::sleep_until(at).await;
}

// ---------------------------------------------------------------------------------------------
// A. Start

#[test]
fn a1_a_held_connection_lock_is_already_running_and_the_registration_lock_is_not_tried() {
    let fx = Fixture::new();
    let _connection = WriterLock::at(&fx.connection_lock()).unwrap();
    // Held too: were it tried, the answer would be RegistrationRunning.
    let _registration = WriterLock::at(&fx.registration_lock()).unwrap();
    assert!(matches!(fx.open(), Err(ControlError::AlreadyRunning)));
}

#[test]
fn a2_lock_io_failure_is_lock() {
    let fx = Fixture::new();
    std::fs::remove_dir(fx.control_dir()).unwrap();
    let error = fx.open().unwrap_err();
    assert!(matches!(error, ControlError::Lock(_)));
    assert!(
        !error.to_string().contains(fx.dir.path().to_str().unwrap()),
        "the text names no path"
    );
    // The registration lock's directory too.
    let fx = Fixture::new();
    std::fs::remove_dir_all(fx.registration_dir()).unwrap();
    assert!(matches!(fx.open(), Err(ControlError::Lock(_))));
    // The connection lock taken before it is released.
    WriterLock::at(&fx.connection_lock()).unwrap();
}

#[test]
fn a3_a_held_registration_lock_is_registration_running_and_the_connection_lock_is_released() {
    let fx = Fixture::new();
    let _registration = WriterLock::at(&fx.registration_lock()).unwrap();
    assert!(matches!(fx.open(), Err(ControlError::RegistrationRunning)));
    assert!(
        WriterLock::at(&fx.connection_lock()).is_ok(),
        "the connection lock was released"
    );
}

#[test]
fn a4_no_record_is_not_registered() {
    let fx = Fixture::new();
    std::fs::remove_file(fx.record_path()).unwrap();
    assert!(matches!(fx.open(), Err(ControlError::NotRegistered)));
    assert!(fx.locks_are_free());
}

#[test]
fn a5_a_record_that_cannot_be_used_is_record_and_names_nothing() {
    let fx = Fixture::new();
    let good = serde_json::to_value(record_for(&fx.key.public_key(), ORIGIN)).unwrap();
    let with = |change: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
        let mut object = good.as_object().unwrap().clone();
        change(&mut object);
        serde_json::to_vec(&object).unwrap()
    };
    let path = fx.record_path();
    let reset = || {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&path);
    };
    let check = |name: &str| {
        let error = fx.open().unwrap_err();
        assert!(matches!(error, ControlError::Record(_)), "{name}");
        let text = format!("{error} {error:?}");
        assert!(
            !text.contains(fx.dir.path().to_str().unwrap()),
            "{name}: the error names the path"
        );
        assert!(fx.locks_are_free(), "{name}: the locks are released");
    };
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("not JSON", b"{ not json".to_vec()),
        ("over 16 KiB", vec![b' '; 16 * 1024 + 1]),
        (
            "an unknown field",
            with(&|o| {
                o.insert("extra".into(), true.into());
            }),
        ),
        (
            "a missing field",
            with(&|o| {
                o.remove("owner_id");
            }),
        ),
        (
            "a bad field",
            with(&|o| {
                o.insert("agent_id".into(), "not-a-uuid".into());
            }),
        ),
    ];
    for (name, bytes) in &files {
        reset();
        std::fs::write(&path, bytes).unwrap();
        check(name);
    }
    reset();
    std::fs::create_dir(&path).unwrap();
    check("a directory");
    #[cfg(unix)]
    {
        reset();
        let target = fx.dir.path().join("elsewhere.json");
        std::fs::write(&target, with(&|_| {})).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        check("a symbolic link");
    }
}

#[test]
fn a6_only_the_loopback_origin_in_canonical_form_is_accepted() {
    let fx = Fixture::new();
    let public = fx.key.public_key();
    for bad in [
        "http://localhost:8080",
        "https://127.0.0.1:8080",
        "http://127.0.0.1:80",
        "http://127.0.0.1:8080/",
        "http://127.0.0.1:8080/x",
        "http://127.0.0.2:8080",
        "http://[::1]:8080",
        "HTTP://127.0.0.1:8080",
        "http://127.0.0.1:08080",
        "http://127.0.0.1:99999",
        "http://user@127.0.0.1:8080",
        "http://127.0.0.1:",
        "",
    ] {
        fx.write(&record_for(&public, bad));
        assert!(
            matches!(
                fx.open(),
                Err(ControlError::Record(RecordError::Field("server_origin")))
            ),
            "{bad:?}"
        );
    }
    for good in ["http://127.0.0.1", "http://127.0.0.1:8080"] {
        fx.write(&record_for(&public, good));
        assert!(fx.open().is_ok(), "{good}");
    }
}

/// H3 (ADR-494): a record for another server than the installation file names ends `open` before
/// anything else, with both locks released; the comparison is of the canonical text, so the
/// spellings the origin parser unifies match, and the record's own validity is judged first.
#[test]
fn h3_a_record_for_another_server_is_a_server_mismatch() {
    let fx = Fixture::new();
    let installed = |text: &str| ServerOrigin::parse(text).unwrap();
    // The record names ORIGIN (port 8080).
    fx.open_installed(&installed(ORIGIN)).unwrap();
    fx.open_installed(&installed("HTTP://127.0.0.1:8080/"))
        .unwrap();
    for other in [
        "http://127.0.0.1:8081",
        "http://127.0.0.1",
        "http://127.0.0.1:1",
    ] {
        let error = fx.open_installed(&installed(other)).unwrap_err();
        assert!(
            matches!(error, ControlError::ServerMismatch),
            "{other}: {error}"
        );
        assert!(fx.locks_are_free(), "both locks are released: {other}");
    }
    // The default port in either spelling is the same origin.
    fx.write(&record_for(&fx.key.public_key(), "http://127.0.0.1"));
    fx.open_installed(&installed("http://127.0.0.1:80"))
        .unwrap();
    // A missing or an invalid record is reported as such, not as a mismatch.
    fx.write(&record_for(&fx.key.public_key(), "http://localhost:1"));
    assert!(matches!(
        fx.open_installed(&installed("http://127.0.0.1:2")),
        Err(ControlError::Record(RecordError::Field("server_origin")))
    ));
    std::fs::remove_file(fx.record_path()).unwrap();
    assert!(matches!(
        fx.open_installed(&installed("http://127.0.0.1:2")),
        Err(ControlError::NotRegistered)
    ));
}

#[tokio::test(start_paused = true)]
async fn a7_a_key_with_another_fingerprint_is_a_key_mismatch() {
    let fx = Fixture::new();
    let other = SigningKey::generate().unwrap().public_key();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let seams = Seams {
        dial: Arc::new(FakeDial {
            conns: tx,
            refuse: AtomicBool::new(false),
            hang: AtomicBool::new(false),
            flags: Arc::new(Flags::default()),
        }),
        signer: Arc::<SigningKey>::clone(&fx.key),
        random: shared_crypto::random_32,
        jitter: || u32::MAX,
        intake: Arc::new(LogIntake),
        outbox: open_outbox(&fx, None),
        marks: open_marks(&fx, None),
        clock: TestClock::at(DEVICE_NOW),
        ledger: open_ledger(&fx, None),
        outcomes: open_outcomes(&fx),
        log_uploads: Arc::new(NoLogUploads),
        offline_kits: Arc::new(NoOfflineKits),
        capabilities: Reporter::fixed(None),
    };
    let error = fx.open().unwrap().start_with(&other, seams).unwrap_err();
    assert!(matches!(error, ControlError::KeyMismatch));
    assert!(fx.locks_are_free(), "both locks are released");
    assert!(rx.try_recv().is_err(), "nothing was dialled");
}

#[tokio::test(start_paused = true)]
async fn a9_when_everything_passes_the_first_exchange_starts_at_once_with_delay_1() {
    let mut env = Env::new();
    let (at, _, req) = env.request().await;
    assert_after(env.started, at, 0, "the first dial");
    assert!(req.is_post(CHALLENGE_PATH));
    let status = env.status();
    assert_eq!(status.next_delay, secs(1));
    assert_eq!(status.phase, Phase::Exchange);
    assert_eq!(
        (status.commands_acknowledged, status.commands_rejected),
        (0, 0)
    );
}

#[tokio::test(start_paused = true)]
async fn a10_register_during_a_session_exits_3_and_names_the_session() {
    let env = Env::new();
    let key = agent_key_for(&SigningKey::generate().unwrap());
    for replace in [false, true] {
        let request = RegisterRequest {
            mode: OperatingMode::User,
            server: ServerOrigin::parse(ORIGIN).unwrap(),
            server_key: shared_crypto::random_32().unwrap(),
            replace,
            local_port: 8099,
        };
        let code = RegistrationCode::generate().unwrap();
        let error = register_in(
            &request,
            &key,
            &code,
            &env.fx.registration_dir(),
            Timeouts::default(),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), 3);
        assert!(
            error.to_string().contains("control channel session"),
            "the message names a running session"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a11_a_second_open_in_the_same_process_is_already_running() {
    let fx = Fixture::new();
    let first = fx.open().unwrap();
    assert!(matches!(fx.open(), Err(ControlError::AlreadyRunning)));
    // And while the session runs.
    let (tx, _rx) = mpsc::unbounded_channel();
    let seams = Seams {
        dial: Arc::new(FakeDial {
            conns: tx,
            refuse: AtomicBool::new(true),
            hang: AtomicBool::new(false),
            flags: Arc::new(Flags::default()),
        }),
        signer: Arc::<SigningKey>::clone(&fx.key),
        random: shared_crypto::random_32,
        jitter: || u32::MAX,
        intake: Arc::new(LogIntake),
        outbox: open_outbox(&fx, None),
        marks: open_marks(&fx, None),
        clock: TestClock::at(DEVICE_NOW),
        ledger: open_ledger(&fx, None),
        outcomes: open_outcomes(&fx),
        log_uploads: Arc::new(NoLogUploads),
        offline_kits: Arc::new(NoOfflineKits),
        capabilities: Reporter::fixed(None),
    };
    let handle = first.start_with(&fx.key.public_key(), seams).unwrap();
    assert!(matches!(fx.open(), Err(ControlError::AlreadyRunning)));
    handle.stop();
    handle.stopped().await;
    assert!(fx.open().is_ok(), "the lock is free after the session");
}

#[tokio::test(start_paused = true)]
async fn a12_stop_a_dropped_handle_and_a_panic_release_both_locks_and_delete_no_file() {
    // Stop: stopped() resolves after the release.
    let env = Env::new();
    env.handle.stop();
    env.handle.stopped().await;
    assert!(env.fx.locks_are_free(), "after stop");
    assert!(env.fx.connection_lock().exists() && env.fx.registration_lock().exists());
    assert_eq!(env.status().phase, Phase::Stopped);
    drop(env);

    // A dropped handle.
    let env = Env::new();
    let mut done = env.handle.done.clone();
    drop(env.handle);
    tokio::time::timeout(DEADLINE, done.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
    assert!(env.fx.locks_are_free(), "after a dropped handle");
    drop(env.fx);

    // A panic in the task.
    let mut env = Env::with(Opts {
        random: panicking_random,
        ..Opts::default()
    });
    let _ = env.challenge().await;
    env.handle.stopped().await;
    assert!(env.fx.locks_are_free(), "after a panic");
}

#[test]
fn a12_runtime_shutdown_and_an_unstarted_opened_release_both_locks() {
    let fx = Fixture::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let handle = runtime.block_on(async {
        let (tx, _rx) = mpsc::unbounded_channel();
        let seams = Seams {
            dial: Arc::new(FakeDial {
                conns: tx,
                refuse: AtomicBool::new(true),
                hang: AtomicBool::new(false),
                flags: Arc::new(Flags::default()),
            }),
            signer: Arc::<SigningKey>::clone(&fx.key),
            random: shared_crypto::random_32,
            jitter: || u32::MAX,
            intake: Arc::new(LogIntake),
            outbox: open_outbox(&fx, None),
            marks: open_marks(&fx, None),
            clock: TestClock::at(DEVICE_NOW),
            ledger: open_ledger(&fx, None),
            outcomes: open_outcomes(&fx),
            log_uploads: Arc::new(NoLogUploads),
            offline_kits: Arc::new(NoOfflineKits),
            capabilities: Reporter::fixed(None),
        };
        let handle = fx
            .open()
            .unwrap()
            .start_with(&fx.key.public_key(), seams)
            .unwrap();
        tokio::task::yield_now().await;
        handle
    });
    assert!(!fx.locks_are_free(), "held while the runtime lives");
    drop(runtime);
    assert!(fx.locks_are_free(), "after the runtime shut down");
    drop(handle);

    // An Opened dropped unstarted.
    let opened = fx.open().unwrap();
    assert!(!fx.locks_are_free());
    drop(opened);
    assert!(fx.locks_are_free(), "after an unstarted Opened");
    assert!(fx.connection_lock().exists() && fx.registration_lock().exists());
}

#[tokio::test(start_paused = true)]
async fn a13_a_record_edited_during_a_session_is_not_read_again() {
    let mut env = Env::new();
    env.fail_challenge(503, &[], b"").await;
    let mut edited = record_for(&env.fx.key.public_key(), ORIGIN);
    edited.agent_id = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d50".to_owned();
    env.fx.write(&edited);
    // The session request names the agent of the record as it was read at the start (`session`
    // checks the agent ID against the original).
    let _ = env.until_session().await;
}

// ---------------------------------------------------------------------------------------------
// B. The challenge route

#[tokio::test(start_paused = true)]
async fn b1_a_good_challenge_leads_to_the_session_request() {
    let mut env = Env::new();
    let (at, mut stream, req) = env.request().await;
    assert!(req.is_post(CHALLENGE_PATH));
    assert!(req.body.is_empty());
    assert!(req.header("host") == Some("127.0.0.1:8080"));
    assert!(req.header("origin").is_none());
    let challenge = shared_crypto::random_32().unwrap();
    json_reply(&mut stream, 200, &challenge_body(&challenge)).await;
    let (next, ..) = env.session(challenge).await;
    assert_after(at, next, 0, "the session request follows at once");
}

#[tokio::test(start_paused = true)]
async fn b2_an_answer_that_is_not_the_strict_challenge_is_an_ordinary_failure() {
    let mut env = Env::new();
    let good = STANDARD.encode(shared_crypto::random_32().unwrap());
    let object = |text: &str| format!(r#"{{"challenge":"{text}"}}"#);
    let mut padded = object(&good);
    padded.push_str(&" ".repeat(4097));
    let mut non_canonical = "A".repeat(42);
    non_canonical.push_str("B=");
    let cases: Vec<(&str, String, String)> = vec![
        ("text/plain", "text/plain".into(), object(&good)),
        ("over 4096 bytes", "application/json".into(), padded),
        (
            "an extra property",
            "application/json".into(),
            format!(r#"{{"challenge":"{good}","x":1}}"#),
        ),
        (
            "43 characters",
            "application/json".into(),
            object(&good[1..]),
        ),
        (
            "45 characters",
            "application/json".into(),
            object(&format!("{good}A")),
        ),
        (
            "another alphabet",
            "application/json".into(),
            object(&good.replace(|c: char| c.is_ascii_alphabetic(), "-")),
        ),
        (
            "trailing bits",
            "application/json".into(),
            object(&non_canonical),
        ),
        ("not an object", "application/json".into(), "[]".into()),
        ("not JSON", "application/json".into(), "{".into()),
        ("empty", "application/json".into(), String::new()),
    ];
    let mut times = Vec::new();
    for (_, content_type, body) in &cases {
        let at = env
            .fail_challenge(200, &[("Content-Type", content_type)], body.as_bytes())
            .await;
        times.push(at);
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(cases.len()));
    assert_eq!(
        env.log.warns("challenge-answer"),
        1,
        "one warning per class"
    );
}

#[tokio::test(start_paused = true)]
async fn b3_a_429_with_a_usable_retry_after_waits_the_longer_then_doubles() {
    let mut env = Env::new();
    let mut times = vec![env.fail_challenge(429, &[("Retry-After", "30")], b"").await];
    // The delay is 2 now: the next wait is the delay.
    times.push(env.fail_challenge(503, &[], b"").await);
    times.push(env.fail_challenge(503, &[], b"").await);
    // The delay is 8 now: a shorter Retry-After does not shorten the wait.
    times.push(env.fail_challenge(429, &[("Retry-After", "5")], b"").await);
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), vec![30, 2, 4, 8]);
    // 60 is the longest Retry-After.
    let mut env = Env::new();
    let first = env.fail_challenge(429, &[("Retry-After", "60")], b"").await;
    let (second, ..) = env.request().await;
    assert_eq!(gaps(&[first, second]), vec![60]);
}

#[tokio::test(start_paused = true)]
async fn b3_the_status_shows_the_wait_a_long_retry_after_sets() {
    let mut env = Env::new();
    let at = env.fail_challenge(429, &[("Retry-After", "30")], b"").await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.status().next_delay, secs(30));
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![30]);
    // The wait is over: the delay it doubled to is shown.
    assert_eq!(env.status().next_delay, secs(2));
}

#[tokio::test(start_paused = true)]
async fn b3_the_wait_takes_its_jitter_and_never_shortens_a_retry_after() {
    // The smallest draw: each wait is half the delay (ADR-520 item 5).
    let mut env = Env::with(Opts {
        jitter: || 0,
        ..Opts::default()
    });
    let mut times = vec![env.fail_challenge(503, &[], b"").await];
    times.push(env.fail_challenge(503, &[], b"").await);
    times.push(env.fail_challenge(503, &[], b"").await);
    times.push(env.fail_challenge(429, &[("Retry-After", "3")], b"").await);
    env.wait_phase(Phase::Waiting).await;
    // The delay is 8: half of it is 4, which the Retry-After of 3 does not lengthen.
    assert_eq!(env.status().next_delay, secs(4));
    times.push(env.request().await.0);
    let gaps_ms: Vec<u128> = times
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_millis())
        .collect();
    assert_eq!(gaps_ms, vec![500, 1_000, 2_000, 4_000]);
    // A Retry-After longer than the jittered delay is waited in full.
    let mut env = Env::with(Opts {
        jitter: || 0,
        ..Opts::default()
    });
    let first = env.fail_challenge(429, &[("Retry-After", "30")], b"").await;
    let (second, ..) = env.request().await;
    assert_eq!(gaps(&[first, second]), vec![30]);
}

#[test]
fn i_the_jitter_spreads_the_wait_over_the_upper_half_of_the_delay() {
    assert_eq!(backoff::jittered(secs(8), 0), secs(4));
    assert_eq!(backoff::jittered(secs(8), u32::MAX), secs(8));
    let middle = backoff::jittered(secs(8), u32::MAX / 2);
    assert!(
        middle > Duration::from_millis(5_999) && middle < Duration::from_millis(6_001),
        "{middle:?}"
    );
    assert_eq!(backoff::jittered(backoff::CAP, 0), secs(30));
    assert_eq!(backoff::jittered(Duration::ZERO, 12_345), Duration::ZERO);
    let delay = Backoff::new();
    assert_eq!(delay.wait_jittered(None, 0), Duration::from_millis(500));
    assert_eq!(delay.wait_jittered(Some(2), 0), secs(2));
    assert_eq!(delay.wait_jittered(None, u32::MAX), secs(1));
}

#[tokio::test(start_paused = true)]
async fn b4_a_429_without_a_usable_retry_after_is_an_ordinary_failure() {
    let mut env = Env::new();
    let variants: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("Retry-After", "0")],
        vec![("Retry-After", "61")],
        vec![("Retry-After", "abc")],
        vec![("Retry-After", "1.5")],
        vec![("Retry-After", "-3")],
        vec![("Retry-After", "")],
        vec![("Retry-After", "17"), ("Retry-After", "17")],
    ];
    let mut times = Vec::new();
    for headers in &variants {
        times.push(env.fail_challenge(429, headers, b"").await);
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(variants.len()));
}

#[tokio::test(start_paused = true)]
async fn b5_any_other_status_is_an_ordinary_failure_with_the_status_logged() {
    let mut env = Env::new();
    let mut times = Vec::new();
    for (status, headers) in [
        (503u16, vec![]),
        (500, vec![]),
        (404, vec![]),
        (302, vec![("Location", "http://127.0.0.1:9/elsewhere")]),
        (204, vec![]),
    ] {
        times.push(env.fail_challenge(status, &headers, b"").await);
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(5));
    for status in [503, 500, 404, 302, 204] {
        assert!(
            env.log.contains(&format!("status=Some({status})")),
            "the status {status} is logged"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn b6_a_transport_failure_or_a_broken_answer_is_an_ordinary_failure() {
    let mut env = Env::new();
    let mut times = Vec::new();
    // The time each failure takes before it is decided, in whole seconds.
    let mut took = Vec::new();
    let mut held = Vec::new();

    // The server closes without an answer.
    let (at, stream) = env.conn().await;
    times.push(at);
    took.push(0);
    drop(stream);
    // The server never answers: the whole call is bound at 30 s.
    let (at, mut stream) = env.conn().await;
    times.push(at);
    took.push(30);
    let _ = read_req(&mut stream).await;
    held.push(stream);
    // A head over the limits.
    let (at, mut stream, _) = env.request().await;
    times.push(at);
    took.push(0);
    let long = format!("HTTP/1.1 200 OK\r\nX-Pad: {}\r\n\r\n", "a".repeat(20_000));
    let _ = stream.write_all(long.as_bytes()).await;
    held.push(stream);
    // An answer that is not HTTP.
    let (at, mut stream, _) = env.request().await;
    times.push(at);
    took.push(0);
    stream.write_all(b"this is not http\r\n\r\n").await.unwrap();
    held.push(stream);
    // A body that is cut.
    let (at, mut stream, _) = env.request().await;
    times.push(at);
    took.push(0);
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 44\r\n\r\n{\"chal",
        )
        .await
        .unwrap();
    drop(stream);
    // A refused connection.
    env.dial.refuse.store(true, Ordering::SeqCst);
    let (at, none) = env.dialed().await;
    assert!(none.is_none());
    times.push(at);
    took.push(0);
    env.dial.refuse.store(false, Ordering::SeqCst);
    // A connect that does not finish: the connect is bound at 5 s.
    env.dial.hang.store(true, Ordering::SeqCst);
    let (at, none) = env.dialed().await;
    assert!(none.is_none());
    times.push(at);
    took.push(5);
    env.dial.hang.store(false, Ordering::SeqCst);

    times.push(env.request().await.0);
    let want: Vec<u64> = ord_delays(took.len())
        .iter()
        .zip(&took)
        .map(|(delay, took)| delay + took)
        .collect();
    assert_eq!(gaps(&times), want);
    drop(held);
}

// ---------------------------------------------------------------------------------------------
// C. The session route

#[tokio::test(start_paused = true)]
async fn c1_a_valid_token_leads_to_the_upgrade_and_clears_the_refusal_flag() {
    let mut env = Env::new();
    // A refusal warns once and sets the flag.
    let (first, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 403, "{}").await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.log.warns("control channel refused"), 1);
    // A valid answer: the upgrade follows at once, and nothing is scheduled by `expiresInSecs`.
    let (second, mut stream, session) = env.until_session().await;
    assert_after(first, second, 60, "after the refusal's cap");
    env.proved_reply(&mut stream, &session, 200, &token_body(&token_text()))
        .await;
    let (third, mut stream, req) = env.request().await;
    assert_after(second, third, 0, "the upgrade follows at once");
    assert_eq!(req.method, "GET");
    reply(&mut stream, 400, &[], b"").await;
    // The flag was cleared by the token: the next refusal warns again.
    let (_, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 403, "{}").await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.log.warns("control channel refused"), 2);
}

#[tokio::test(start_paused = true)]
async fn c2_an_invalid_session_answer_is_an_ordinary_failure_and_the_token_is_not_logged() {
    let mut env = Env::new();
    let good = token_text();
    let json = "application/json";
    let cases: Vec<(&str, String, String)> = vec![
        ("text/plain", "text/plain".into(), token_body(&good)),
        (
            "an extra property",
            json.into(),
            format!(r#"{{"token":"{good}","expiresInSecs":5,"x":1}}"#),
        ),
        ("no expiry", json.into(), format!(r#"{{"token":"{good}"}}"#)),
        (
            "a short token",
            json.into(),
            format!(r#"{{"token":"{}","expiresInSecs":5}}"#, &good[1..]),
        ),
        (
            "a token of another alphabet",
            json.into(),
            format!(r#"{{"token":"{}","expiresInSecs":5}}"#, "-".repeat(44)),
        ),
        (
            "expiry 0",
            json.into(),
            format!(r#"{{"token":"{good}","expiresInSecs":0}}"#),
        ),
        (
            "expiry as text",
            json.into(),
            format!(r#"{{"token":"{good}","expiresInSecs":"5"}}"#),
        ),
        (
            "negative expiry",
            json.into(),
            format!(r#"{{"token":"{good}","expiresInSecs":-1}}"#),
        ),
        (
            "fractional expiry",
            json.into(),
            format!(r#"{{"token":"{good}","expiresInSecs":1.5}}"#),
        ),
        ("not JSON", json.into(), "{".into()),
    ];
    let mut times = Vec::new();
    for (_, content_type, body) in &cases {
        let (at, mut stream, session) = env.until_session().await;
        times.push(at);
        let proof = env.fx.prover().proof_of_request(
            "POST",
            SESSION_PATH,
            None,
            &session.raw,
            200,
            body.as_bytes(),
        );
        reply(
            &mut stream,
            200,
            &[("Content-Type", content_type), ("Ngr-Server-Proof", &proof)],
            body.as_bytes(),
        )
        .await;
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(cases.len()));
    assert!(!env.log.contains(&good), "the token is not logged");
    assert_eq!(env.log.warns("session-answer"), 1);
}

#[tokio::test(start_paused = true)]
async fn c3_the_first_401_gets_a_new_challenge_nonce_and_proof_at_once() {
    let mut env = Env::new();
    let (first_at, mut stream, first) = env.until_session().await;
    reply(
        &mut stream,
        401,
        &[("Content-Type", "application/json")],
        b"{}",
    )
    .await;
    let (again, challenge) = env.challenge().await;
    assert_after(first_at, again, 0, "the new challenge comes at once");
    let (_, mut stream, second) = env.session(challenge).await;
    assert!(first["nonce"] != second["nonce"], "a new nonce");
    assert!(first["challenge"] != second["challenge"], "a new challenge");
    assert!(first["proof"] != second["proof"], "a new proof");
    assert_eq!(env.status().next_delay, secs(1), "the delay is untouched");
    env.proved_reply(&mut stream, &second, 200, &token_body(&token_text()))
        .await;
    let (_, _, req) = env.request().await;
    assert_eq!(req.method, "GET");
}

#[tokio::test(start_paused = true)]
async fn c4_a_second_401_is_an_ordinary_failure() {
    let mut env = Env::new();
    let (first_at, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 401, "{}").await;
    let (_, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 401, "{}").await;
    // No further request at once: the next attempt comes after the delay.
    let (next, mut stream, req) = env.request().await;
    assert!(req.is_post(CHALLENGE_PATH));
    assert_eq!(gaps(&[first_at, next]), vec![1]);
    reply(&mut stream, 503, &[], b"").await;
    let (after, ..) = env.request().await;
    assert_eq!(gaps(&[next, after]), vec![2]);
}

#[tokio::test(start_paused = true)]
async fn c5_a_403_backs_off_to_the_cap_with_one_warning() {
    let mut env = Env::new();
    let mut times = Vec::new();
    for _ in 0..3 {
        let (at, mut stream, _) = env.until_session().await;
        times.push(at);
        json_reply(&mut stream, 403, "{}").await;
        if times.len() == 1 {
            env.wait_phase(Phase::Waiting).await;
            assert_eq!(env.status().next_delay, secs(60));
        }
    }
    assert_eq!(gaps(&times), vec![60, 60]);
    assert_eq!(env.log.warns("control channel refused"), 1, "one warning");
    assert!(env.fx.record_path().exists(), "nothing is erased");
}

#[tokio::test(start_paused = true)]
async fn c6_a_429_on_the_session_route_is_as_a_403() {
    let mut env = Env::new();
    let mut times = Vec::new();
    let (at, mut stream, _) = env.until_session().await;
    times.push(at);
    json_reply(&mut stream, 403, "{}").await;
    let (at, mut stream, _) = env.until_session().await;
    times.push(at);
    // A Retry-After is not used on this route.
    reply(&mut stream, 429, &[("Retry-After", "1")], b"").await;
    let (at, ..) = env.until_session().await;
    times.push(at);
    assert_eq!(gaps(&times), vec![60, 60]);
    assert_eq!(env.log.warns("control channel refused"), 1, "one warning");
}

#[tokio::test(start_paused = true)]
async fn c7_a_400_is_an_ordinary_failure_with_a_warning() {
    let mut env = Env::new();
    let (first, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 400, "{}").await;
    let (second, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 400, "{}").await;
    let (third, ..) = env.request().await;
    assert_eq!(gaps(&[first, second, third]), vec![1, 2]);
    assert_eq!(env.log.warns("session-bad-request"), 1);
}

#[tokio::test(start_paused = true)]
async fn c8_any_other_status_or_a_transport_failure_is_an_ordinary_failure() {
    let mut env = Env::new();
    let mut times = Vec::new();
    for status in [500u16, 404, 302] {
        let (at, mut stream, _) = env.until_session().await;
        times.push(at);
        reply(&mut stream, status, &[], b"").await;
    }
    // The connection is closed before an answer.
    let (at, stream, _) = env.until_session().await;
    times.push(at);
    drop(stream);
    // The session call is refused at the dial.
    let dial = Arc::clone(&env.dial);
    times.push(env.challenge_then(&dial.refuse).await);
    let (_, none) = env.dialed().await;
    assert!(none.is_none());
    env.dial.refuse.store(false, Ordering::SeqCst);
    // Every attempt begins at the challenge route (`challenge` asserts it): the old challenge
    // is never presented again.
    times.push(env.challenge().await.0);
    assert_eq!(gaps(&times), ord_delays(5));
}

#[tokio::test(start_paused = true)]
async fn c9_a_failure_to_make_a_nonce_or_a_proof_sends_nothing() {
    for random_fails in [true, false] {
        let mut env = Env::with(Opts {
            random: if random_fails {
                failing_random
            } else {
                shared_crypto::random_32
            },
            broken_signer: !random_fails,
            ..Opts::default()
        });
        let (first, _) = env.challenge().await;
        // No session request follows: the next dial is the next attempt's challenge.
        let (second, _) = env.challenge().await;
        assert_eq!(gaps(&[first, second]), vec![1]);
        assert_eq!(
            env.log
                .warns(if random_fails { "random" } else { "signing" }),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn c10_a_failed_second_challenge_is_judged_as_the_first_one_is() {
    let mut env = Env::new();
    let mut times = Vec::new();
    // 401, then a challenge that fails with 503: an ordinary failure.
    let (at, mut stream, _) = env.until_session().await;
    times.push(at);
    json_reply(&mut stream, 401, "{}").await;
    env.fail_challenge(503, &[], b"").await;
    // 401, then a 429 with Retry-After: the wait is the longer one.
    let (at, mut stream, _) = env.until_session().await;
    times.push(at);
    json_reply(&mut stream, 401, "{}").await;
    env.fail_challenge(429, &[("Retry-After", "20")], b"").await;
    // 401, then a transport failure.
    let (at, mut stream, _) = env.until_session().await;
    times.push(at);
    json_reply(&mut stream, 401, "{}").await;
    let (_, stream) = env.conn().await;
    drop(stream);
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), vec![1, 20, 4]);
}

// ---------------------------------------------------------------------------------------------
// D. The upgrade

#[tokio::test(start_paused = true)]
async fn d1_a_101_with_the_subprotocol_leads_to_hello() {
    let mut env = Env::new();
    let exchanged = env.exchange().await;
    let (_, mut ws, seen) = env.upgrade().await;
    assert_eq!(seen.path, channel::CONTROL_PATH);
    assert!(seen.header("host") == Some("127.0.0.1:8080"));
    let bearer = format!("Bearer {}", exchanged.token);
    assert!(
        seen.header("authorization") == Some(bearer.as_str()),
        "the bearer token"
    );
    assert!(seen.header("sec-websocket-protocol") == Some(CONTROL_SUBPROTOCOL));
    assert!(seen.header("origin").is_none(), "no Origin");
    assert!(
        seen.header("sec-websocket-extensions").is_none(),
        "no extensions"
    );
    env.wait_phase(Phase::Hello).await;
    send(&mut ws, &hello(20)).await;
    env.wait_phase(Phase::Connected).await;

    // Port 80 has no port in Host.
    let mut env = Env::with(Opts {
        origin: "http://127.0.0.1",
        ..Opts::default()
    });
    let (_, mut stream, req) = env.request().await;
    assert!(req.header("host") == Some("127.0.0.1"));
    json_reply(&mut stream, 503, "{}").await;
}

/// A 101 the fake server writes by hand: the accept key and the subprotocol are the test's choice.
async fn raw_101(
    stream: &mut DuplexStream,
    request: &Req,
    accept: Option<&str>,
    protocol: Option<&str>,
) {
    let key = request.header("sec-websocket-key").expect("a key");
    let accept = accept
        .map(str::to_owned)
        .unwrap_or_else(|| tungstenite::handshake::derive_accept_key(key.as_bytes()));
    let mut head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n"
    );
    if let Some(protocol) = protocol {
        head.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

/// The agent has dropped its end: the server reads the end of the stream.
async fn assert_dropped(stream: &mut DuplexStream) {
    let mut buf = [0u8; 16];
    let read = tokio::time::timeout(DEADLINE, stream.read(&mut buf))
        .await
        .expect("the agent did not drop the connection");
    assert!(matches!(read, Ok(0) | Err(_)), "the connection is dropped");
}

#[tokio::test(start_paused = true)]
async fn d2_a_handshake_the_stack_refuses_is_dropped_with_a_warning() {
    let mut env = Env::new();
    let mut times = Vec::new();
    for variant in 0..3 {
        let _ = env.exchange().await;
        let (at, mut stream, request) = env.request().await;
        times.push(at);
        match variant {
            0 => raw_101(&mut stream, &request, None, None).await,
            1 => raw_101(&mut stream, &request, None, Some("other.v1")).await,
            _ => {
                raw_101(
                    &mut stream,
                    &request,
                    Some("AAAAAAAAAAAAAAAAAAAAAAAAAAA="),
                    Some(CONTROL_SUBPROTOCOL),
                )
                .await
            }
        }
        assert_dropped(&mut stream).await;
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(3));
    assert_eq!(env.log.warns("upgrade-handshake"), 1);
}

/// An exchange, then the upgrade request, which the test answers by hand.
async fn to_upgrade(env: &mut Env) -> (Instant, DuplexStream, Req) {
    let _ = env.exchange().await;
    env.request().await
}

#[tokio::test(start_paused = true)]
async fn d4_a_400_is_an_ordinary_failure_with_a_warning() {
    let mut env = Env::new();
    let (first, mut stream, _) = to_upgrade(&mut env).await;
    reply(&mut stream, 400, &[], b"").await;
    let (second, ..) = env.request().await;
    assert_eq!(gaps(&[first, second]), vec![1]);
    assert_eq!(env.log.warns("upgrade-bad-request"), 1);
}

#[tokio::test(start_paused = true)]
async fn d5_a_401_is_an_ordinary_failure_with_no_immediate_exchange() {
    let mut env = Env::new();
    let (first, mut stream, _) = to_upgrade(&mut env).await;
    reply(&mut stream, 401, &[], b"").await;
    let (second, mut stream, req) = env.request().await;
    assert!(req.is_post(CHALLENGE_PATH));
    assert_eq!(gaps(&[first, second]), vec![1]);
    reply(&mut stream, 503, &[], b"").await;
}

#[tokio::test(start_paused = true)]
async fn d6_a_redirect_is_not_followed() {
    let mut env = Env::new();
    let (first, mut stream, _) = to_upgrade(&mut env).await;
    reply(
        &mut stream,
        302,
        &[("Location", "http://127.0.0.1:9/elsewhere")],
        b"",
    )
    .await;
    // The next dial is the next attempt's challenge: nothing was dialled for the location.
    let (second, mut stream, req) = env.request().await;
    assert!(req.is_post(CHALLENGE_PATH));
    assert_eq!(gaps(&[first, second]), vec![1]);
    reply(&mut stream, 503, &[], b"").await;
}

#[tokio::test(start_paused = true)]
async fn d7_any_other_status_is_an_ordinary_failure() {
    let mut env = Env::new();
    let mut times = Vec::new();
    for status in [500u16, 404, 200] {
        let (at, mut stream, _) = to_upgrade(&mut env).await;
        times.push(at);
        reply(&mut stream, status, &[], b"not an upgrade").await;
    }
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), ord_delays(3));
}

#[tokio::test(start_paused = true)]
async fn d8_a_transport_failure_is_an_ordinary_failure() {
    let mut env = Env::new();
    let mut times = Vec::new();
    // The connection ends before an answer.
    let (at, stream, _) = to_upgrade(&mut env).await;
    times.push(at);
    drop(stream);
    // The dial is refused.
    let dial = Arc::clone(&env.dial);
    times.push(env.exchange_then(&dial.refuse).await);
    let (_, none) = env.dialed().await;
    assert!(none.is_none());
    env.dial.refuse.store(false, Ordering::SeqCst);
    // The connect does not finish: bound at 5 s.
    times.push(env.exchange_then(&dial.hang).await);
    let (_, none) = env.dialed().await;
    assert!(none.is_none());
    env.dial.hang.store(false, Ordering::SeqCst);
    times.push(env.request().await.0);
    assert_eq!(gaps(&times), vec![1, 2, 4 + 5]);
}

impl Env {
    /// A challenge answered after `flag` was set: the dial that follows meets the fault.
    async fn challenge_then(&mut self, flag: &AtomicBool) -> Instant {
        let (at, mut stream, req) = self.request().await;
        assert!(req.is_post(CHALLENGE_PATH));
        flag.store(true, Ordering::SeqCst);
        let challenge = shared_crypto::random_32().unwrap();
        json_reply(&mut stream, 200, &challenge_body(&challenge)).await;
        at
    }

    /// An exchange whose token is given after `flag` was set.
    async fn exchange_then(&mut self, flag: &AtomicBool) -> Instant {
        let (at, challenge) = self.challenge().await;
        let (_, mut stream, session) = self.session(challenge).await;
        flag.store(true, Ordering::SeqCst);
        self.proved_reply(&mut stream, &session, 200, &token_body(&token_text()))
            .await;
        at
    }
}

#[tokio::test(start_paused = true)]
async fn d9_a_token_serves_one_request_and_every_attempt_starts_at_the_challenge() {
    let mut env = Env::new();
    let first = env.exchange().await;
    let (_, mut stream, req) = env.request().await;
    let bearer = format!("Bearer {}", first.token);
    assert!(req.header("authorization") == Some(bearer.as_str()));
    reply(&mut stream, 500, &[], b"").await;
    // The next attempt does not present the token again: it begins at the challenge, and its own
    // token is another.
    let second = env.exchange().await;
    assert!(first.token != second.token, "a new token");
    let (_, _, seen) = env.upgrade().await;
    let bearer = format!("Bearer {}", second.token);
    assert!(seen.header("authorization") == Some(bearer.as_str()));
}

// ---------------------------------------------------------------------------------------------
// E. Between the 101 and hello

#[tokio::test(start_paused = true)]
async fn e1_a_valid_hello_connects_and_ticks_fall_on_the_interval() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    let status = env.status();
    assert_eq!(status.phase, Phase::Connected);
    assert_eq!(status.heartbeat, Some(secs(60)));
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "the first tick");
    assert_after(hello_at, heartbeat(&mut ws).await, 120, "the second tick");
    assert_eq!(
        env.log
            .lines("INFO")
            .iter()
            .filter(|l| l.contains("control channel connected"))
            .count(),
        1
    );
    assert_eq!(env.log.warns(""), 0);
}

#[tokio::test(start_paused = true)]
async fn e2_no_hello_by_the_deadline_closes_with_1002() {
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    let upgraded_at = Instant::now();
    let at = close_of(&mut ws, 1002, true).await;
    assert_after(upgraded_at, at, 10, "the hello deadline");
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
}

#[tokio::test(start_paused = true)]
async fn e3_text_that_does_not_decode_closes_with_1002() {
    let mut env = Env::new();
    let texts = [
        "not json".to_owned(),
        r#"{"type":"nope"}"#.to_owned(),
        hello(0),
        hello(61),
        r#"{"type":"hello","heartbeatSecs":20,"extra":1}"#.to_owned(),
    ];
    for text in &texts {
        let (_, mut ws) = env.upgraded().await;
        send(&mut ws, text).await;
        close_of(&mut ws, 1002, true).await;
    }
    assert!(env.status().heartbeat.is_none(), "never connected");
}

#[tokio::test(start_paused = true)]
async fn e4_a_valid_message_that_is_not_hello_closes_with_1002_and_counts_nothing() {
    let mut env = Env::new();
    let texts = [
        r#"{"type":"heartbeat"}"#.to_owned(),
        job_command("cmd-1"),
        r#"{"type":"eventAck","seq":1}"#.to_owned(),
    ];
    for text in &texts {
        let (_, mut ws) = env.upgraded().await;
        send(&mut ws, text).await;
        close_of(&mut ws, 1002, true).await;
    }
    assert_eq!(env.counts(), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn e5_a_binary_frame_closes_with_1003() {
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    ws.send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    close_of(&mut ws, 1003, true).await;
}

#[tokio::test(start_paused = true)]
async fn e6_a_frame_the_stack_refuses_gets_its_close_and_the_agent_waits_without_reading() {
    let mut env = Env::new();
    // The fault's instant and the least time the next attempt waits (the linger or the delay).
    let mut earlier: Option<(Instant, u64)> = None;
    for (k, fault) in FAULTS.into_iter().enumerate() {
        let (started, mut ws) = env.upgraded().await;
        if let Some((at, want)) = earlier {
            assert_after(at, started, want, "the linger or the delay");
        }
        let code = inject(&mut ws, fault).await;
        earlier = Some((Instant::now(), 5u64.max(1u64 << k.min(6))));
        // The server does not answer: the agent keeps the connection for 5 s without reading.
        let closed = close_of(&mut ws, code, false).await;
        assert_after(earlier.unwrap().0, closed, 0, "the close comes at once");
    }
}

#[tokio::test(start_paused = true)]
async fn e7_a_ping_is_answered_by_the_stack_and_does_not_extend_the_hello_deadline() {
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    let upgraded_at = Instant::now();
    tokio::time::sleep(secs(3)).await;
    ws.send(Message::Ping(vec![9].into())).await.unwrap();
    // The pong comes without the agent writing anything else.
    let (at, message) = got(&mut ws).await;
    assert_eq!(message, Got::Pong);
    assert_after(upgraded_at, at, 3, "the pong");
    tokio::time::sleep(secs(2)).await;
    ws.send(Message::Pong(Vec::<u8>::new().into()))
        .await
        .unwrap();
    let at = close_of(&mut ws, 1002, true).await;
    assert_after(upgraded_at, at, 10, "the deadline is not extended");
}

#[tokio::test(start_paused = true)]
async fn e8_a_server_close_is_answered_and_an_eof_is_dropped() {
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    ws.send(close_frame(Some(1000))).await.unwrap();
    let at = Instant::now();
    // The stack answers the server's close.
    let (_, message) = got(&mut ws).await;
    assert!(matches!(message, Got::Close(_)));
    // The server ends the TCP connection after the answer, as the real one does.
    drop(ws);
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
    // An end of stream before hello.
    let mut env = Env::new();
    let (_, ws) = env.upgraded().await;
    let at = Instant::now();
    drop(ws);
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
}

#[tokio::test(start_paused = true)]
async fn e9_stop_before_hello_closes_with_1001() {
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    env.wait_phase(Phase::Hello).await;
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert!(
        env.conns.try_recv().is_err(),
        "nothing is dialled after the stop"
    );
}

// ---------------------------------------------------------------------------------------------
// F. Connected

#[tokio::test(start_paused = true)]
async fn f1_a_heartbeat_from_the_server_sends_nothing_and_extends_the_idle_deadline() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    // Unsolicited, between ticks.
    until(hello_at + secs(25)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    // Nothing is sent in answer: the next message is the tick.
    assert_after(hello_at, heartbeat(&mut ws).await, 30, "tick 3");
    // An echo of that tick, a second later.
    until(hello_at + secs(31)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 40, "tick 4");
    assert_after(hello_at, heartbeat(&mut ws).await, 50, "tick 5");
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick 6");
    // The last frame was at 31: idle after three intervals more.
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 61, "the idle close");
}

#[test]
fn f2_the_heartbeat_text_is_what_the_message_encodes_to() {
    assert_eq!(AgentMessage::Heartbeat.encode().unwrap(), HEARTBEAT);
}

#[tokio::test(start_paused = true)]
async fn f2_a_tick_sends_a_heartbeat_and_leaves_the_last_frame_alone() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(20).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 40, "tick 2");
    // The agent's own heartbeats did not count as frames received: the idle close is at 3
    // intervals from hello.
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 60, "idle");
}

#[tokio::test(start_paused = true)]
async fn f3_a_write_that_fails_or_takes_over_10_seconds_drops_the_connection() {
    let mut env = Env::new();
    // A write that fails at the tick: no frame, the connection is dropped.
    let (hello_at, mut ws) = env.connected(20).await;
    env.dial.flags.fail_write.store(true, Ordering::SeqCst);
    env.wait_phase(Phase::Waiting).await;
    assert_after(hello_at, Instant::now(), 20, "the failed write");
    env.dial.flags.fail_write.store(false, Ordering::SeqCst);
    assert_eq!(got(&mut ws).await.1, Got::Eof, "nothing was written");
    // A write that does not finish: the bound is 10 s.
    let (hello_at, mut ws) = env.connected(20).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    env.wait_phase(Phase::Waiting).await;
    assert_after(
        hello_at,
        Instant::now(),
        30,
        "the stalled write ends 10 s after the tick",
    );
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    assert_eq!(got(&mut ws).await.1, Got::Eof, "nothing was written");
}

/// F3b: a job command that is the first frame at 60 s or later after `hello` makes the connection
/// one that lived, so the failure of its answer's write resets the delay (1 s, then the ordinary
/// doubling), though the loop's earlier last frame was `hello` itself.
async fn job_command_at_60_s_then_the_answer_write_goes_wrong(stall: bool) {
    let mut env = Env::new();
    // Three failures: the delay would be 8 s afterwards.
    for _ in 0..3 {
        env.fail_challenge(503, &[], b"").await;
    }
    // The command is the first frame received after `hello` and comes at 61 s, after the tick at
    // 60 s (an answer is not a frame, so the last frame is the command's).
    let (hello_at, mut ws) = env.connected(60).await;
    until(hello_at + secs(61)).await;
    let flag = if stall {
        &env.dial.flags.stall_write
    } else {
        &env.dial.flags.fail_write
    };
    flag.store(true, Ordering::SeqCst);
    send(
        &mut ws,
        &signed_command(&env.fx, "c", AGENT_ID, Tamper::None).text,
    )
    .await;
    env.wait_phase(Phase::Waiting).await;
    let ended = Instant::now();
    assert_after(
        hello_at,
        ended,
        if stall { 71 } else { 61 },
        "the answer's write",
    );
    env.dial.flags.fail_write.store(false, Ordering::SeqCst);
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    // RST: the delay is 1 s, not 8; then ORD: the next failure doubles it.
    let (next, mut stream, _) = env.request().await;
    assert_eq!(gaps(&[ended, next]), vec![1], "reset to 1 s, not 8");
    reply(&mut stream, 503, &[], b"").await;
    let (after, ..) = env.request().await;
    assert_eq!(gaps(&[next, after]), vec![2]);
}

#[tokio::test(start_paused = true)]
async fn f3b_a_job_command_at_60_s_whose_answer_write_fails_resets_the_delay() {
    job_command_at_60_s_then_the_answer_write_goes_wrong(false).await;
}

#[tokio::test(start_paused = true)]
async fn f3b_a_job_command_at_60_s_whose_answer_write_stalls_resets_the_delay() {
    job_command_at_60_s_then_the_answer_write_goes_wrong(true).await;
}

#[tokio::test(start_paused = true)]
async fn f4_no_frame_for_three_intervals_closes_with_4003() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(20).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "hb");
    assert_after(hello_at, heartbeat(&mut ws).await, 40, "2hb");
    // No heartbeat at 3hb: the idle deadline comes first.
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 60, "the idle close");
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
}

#[tokio::test(start_paused = true)]
async fn f5_a_ping_or_a_pong_counts_as_a_frame() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    until(hello_at + secs(25)).await;
    ws.send(Message::Ping(vec![1].into())).await.unwrap();
    // The pong is flushed without any other write by the agent.
    let (at, message) = got(&mut ws).await;
    assert_eq!(message, Got::Pong);
    assert_after(hello_at, at, 25, "the pong");
    assert_after(hello_at, heartbeat(&mut ws).await, 30, "tick 3");
    until(hello_at + secs(32)).await;
    ws.send(Message::Pong(Vec::<u8>::new().into()))
        .await
        .unwrap();
    for tick in [40, 50, 60] {
        assert_after(hello_at, heartbeat(&mut ws).await, tick, "a tick");
    }
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 62, "idle 3 intervals after the pong");
}

#[tokio::test(start_paused = true)]
async fn f6_a_partial_frame_counts_as_nothing() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    until(hello_at + secs(25)).await;
    // The head of a frame, and no payload.
    raw(&mut ws, &[0x81, 20]).await;
    let at = close_of(&mut ws, 4003, false).await;
    assert_after(hello_at, at, 30, "idle, counted from hello");
}

#[tokio::test(start_paused = true)]
async fn f7_a_second_hello_closes_with_1002() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    send(&mut ws, &hello(10)).await;
    close_of(&mut ws, 1002, true).await;
}

#[tokio::test(start_paused = true)]
async fn f8_a_verified_job_command_is_answered_with_an_ack_and_the_answer_is_no_frame() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    until(hello_at + secs(25)).await;
    let first = signed_command(&env.fx, "cmd-1", AGENT_ID, Tamper::None);
    let second_job = job_n(2);
    let second = signed_job(&env.fx, "cmd-2", &second_job, GENERATION);
    send(&mut ws, &first.text).await;
    send(&mut ws, &second.text).await;
    // Each ack is followed by its `received` event (numbers 1 and 2), the second ack may come
    // before the first event.
    let mut acks = Vec::new();
    let mut seqs = Vec::new();
    let mut order = Vec::new();
    for _ in 0..4 {
        let (at, message) = got(&mut ws).await;
        assert_after(hello_at, at, 25, "the answers come at once");
        let Got::Text(text) = message else {
            panic!("an answer or an event is next, got {message:?}");
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        if value["type"] == "commandAck" {
            acks.push(value["commandId"].as_str().unwrap().to_owned());
            order.push(format!("ack{}", acks.len()));
        } else {
            assert_eq!(value["state"], "received");
            seqs.push(value["seq"].as_u64().unwrap());
            order.push(format!("event{}", seqs.len()));
        }
    }
    assert_eq!(acks, ["cmd-1", "cmd-2"]);
    assert_eq!(seqs, [1, 2]);
    for n in 1..=2 {
        let at = |what: String| order.iter().position(|o| *o == what).unwrap();
        assert!(at(format!("ack{n}")) < at(format!("event{n}")), "{order:?}");
    }
    assert_eq!(env.counts(), (2, 0));
    // The intake had both, byte for byte, before the acks.
    assert_eq!(
        *env.intake.taken.lock().unwrap(),
        vec![
            (JOB_ID.to_owned(), first.envelope),
            (second_job, second.envelope)
        ]
    );
    // The answers did not reset the idle deadline, and the next message is the tick at 30. The
    // last frame received was at 25: the idle close is at 55.
    assert_after(hello_at, heartbeat(&mut ws).await, 30, "tick");
    assert_after(hello_at, heartbeat(&mut ws).await, 40, "tick");
    assert_after(hello_at, heartbeat(&mut ws).await, 50, "tick");
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 55, "idle from the job command");
    // No refusal: no end-of-connection line.
    assert!(!env.log.contains("refused on this connection"));
}

/// Every reason the gate has is answered `commandRejected` with the command's ID and logged
/// once, without a field of the payload.
#[tokio::test(start_paused = true)]
async fn f9_every_refusal_reason_is_answered_with_a_rejection_and_logged() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let cases = [
        ("malformed", "Malformed", Tamper::Truncate),
        ("unknownKey", "UnknownKey", Tamper::ForeignKey),
        ("badSignature", "BadSignature", Tamper::FlipPayload),
        ("unsupportedVersion", "UnsupportedVersion", Tamper::Format),
        ("notForThisAgent", "NotForThisAgent", Tamper::OtherAgent),
    ];
    for (k, (wire, word, tamper)) in cases.iter().enumerate() {
        let id = format!("cmd-{wire}");
        send(
            &mut ws,
            &signed_command(&env.fx, &id, AGENT_ID, *tamper).text,
        )
        .await;
        let (_, got) = answer(&mut ws).await;
        assert_eq!(
            got,
            serde_json::json!({"type": "commandRejected", "commandId": id, "reason": wire})
        );
        assert_eq!(env.counts(), (0, k as u64 + 1));
        assert_eq!(env.log.warns("job instruction refused"), k + 1);
        assert!(
            env.log
                .lines("WARN")
                .iter()
                .any(|line| line.contains(&format!("reason=\"{word}\""))),
            "{word}"
        );
    }
    assert!(
        env.intake.taken.lock().unwrap().is_empty(),
        "nothing was taken"
    );
    assert_eq!(env.status().phase, Phase::Connected);
    // The unknown key's entry names the fingerprint it offered, which is a hash.
    assert!(env.log.contains("offered_key="));
    let text = env.log.text();
    for forbidden in [
        "cmd-",
        JOB_ID,
        "other-agent",
        OWNER_ID,
        OTHER_OPERATOR,
        "VIN-UNDER-TEST",
    ] {
        assert!(!text.contains(forbidden), "{forbidden} in the log");
    }
}

#[tokio::test(start_paused = true)]
async fn f9_a_job_command_without_a_job_is_answered_malformed() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let texts = [
        r#"{"type":"jobCommand","commandId":"c1"}"#,
        r#"{"type":"jobCommand","commandId":"c2","signedJob":7}"#,
        r#"{"type":"jobCommand","commandId":"c3","signedJob":null}"#,
        // Text that is not base64 is the same refusal.
        r#"{"type":"jobCommand","commandId":"c4","signedJob":"not base64!"}"#,
    ];
    for (k, text) in texts.iter().enumerate() {
        send(&mut ws, text).await;
        let (_, got) = answer(&mut ws).await;
        assert_eq!(
            got,
            serde_json::json!({
                "type": "commandRejected",
                "commandId": format!("c{}", k + 1),
                "reason": "malformed"
            })
        );
    }
    assert_eq!(env.counts(), (0, 4));
    assert_eq!(env.log.warns("job instruction refused"), 1);
    assert_eq!(env.status().phase, Phase::Connected);
}

/// A flood of forged commands writes one warning per reason on the connection, and the end of the
/// connection one line with the counts; the next connection starts again.
#[tokio::test(start_paused = true)]
async fn f9_a_flood_of_forged_commands_logs_once_per_reason_and_counts_at_the_end() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    for k in 0..20 {
        let id = format!("forged-{k}");
        send(
            &mut ws,
            &signed_command(&env.fx, &id, AGENT_ID, Tamper::ForeignKey).text,
        )
        .await;
        let _ = answer(&mut ws).await;
    }
    for k in 0..3 {
        let id = format!("bad-{k}");
        send(
            &mut ws,
            &signed_command(&env.fx, &id, AGENT_ID, Tamper::FlipPayload).text,
        )
        .await;
        let _ = answer(&mut ws).await;
    }
    assert_eq!(env.counts(), (0, 23));
    assert_eq!(env.log.warns("job instruction refused"), 2);
    let debug = env
        .log
        .lines("DEBUG")
        .iter()
        .filter(|line| line.contains("job instruction refused"))
        .count();
    assert_eq!(debug, 21);
    assert!(!env.log.contains("refused on this connection"));
    drop(ws);
    env.wait_phase(Phase::Waiting).await;
    let lines: Vec<String> = env
        .log
        .lines("INFO")
        .into_iter()
        .filter(|line| line.contains("refused on this connection"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for want in [
        "unknown_key=20",
        "bad_signature=3",
        "malformed=0",
        "unsupported_version=0",
        "not_for_this_agent=0",
    ] {
        assert!(lines[0].contains(want), "{want} in {}", lines[0]);
    }
    assert!(!env.log.contains("forged-") && !env.log.contains("bad-"));
    // A new connection warns again, and its counts are its own.
    let (_, mut ws) = env.connected(10).await;
    send(
        &mut ws,
        &signed_command(&env.fx, "again", AGENT_ID, Tamper::ForeignKey).text,
    )
    .await;
    let _ = answer(&mut ws).await;
    assert_eq!(env.log.warns("job instruction refused"), 3);
    assert_eq!(env.counts(), (0, 24));
}

#[tokio::test(start_paused = true)]
async fn f9_a_stalled_answer_is_dropped_after_10_seconds_and_counts_nothing() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    let at = Instant::now();
    send(
        &mut ws,
        &signed_command(&env.fx, "c", AGENT_ID, Tamper::None).text,
    )
    .await;
    env.wait_phase(Phase::Waiting).await;
    assert_after(at, Instant::now(), 10, "the write bound");
    assert!(Instant::now() < hello_at + secs(60));
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    assert_eq!(got(&mut ws).await.1, Got::Eof, "nothing was written");
    assert_eq!(env.counts(), (0, 0));
    // F8b: the intake took the instruction before the ack, which was lost.
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    // The server redelivers it under a new commandId; it is a duplicate (ADR-489): acknowledged,
    // not handed to the intake again. The first delivery's `received` event is in the outbox and
    // is sent first.
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(event(&mut ws).await.1, 1);
    send(
        &mut ws,
        &signed_command(&env.fx, "c-again", AGENT_ID, Tamper::None).text,
    )
    .await;
    let (_, got) = answer(&mut ws).await;
    assert_eq!(
        got,
        serde_json::json!({"type": "commandAck", "commandId": "c-again"})
    );
    // C14: the second delivery of the same job is acknowledged and adds no event: the next
    // message is the heartbeat, not a second `received`.
    heartbeat(&mut ws).await;
    assert_eq!(env.counts(), (1, 0));
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn f9_a_stop_during_a_stalled_answer_drops_the_connection_at_once() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    send(
        &mut ws,
        &signed_command(&env.fx, "c", AGENT_ID, Tamper::None).text,
    )
    .await;
    tokio::time::sleep(secs(2)).await;
    let at = Instant::now();
    env.handle.stop();
    tokio::time::timeout(DEADLINE, env.handle.stopped())
        .await
        .expect("the stop waited for the stalled write");
    assert_after(at, Instant::now(), 0, "no waiting");
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no answer and no Close");
    assert_eq!(env.counts(), (0, 0));
    // F8b: the intake took the instruction before the ack.
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn f9_a_command_that_comes_after_the_stop_is_not_answered() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    env.handle.stop();
    send(
        &mut ws,
        &signed_command(&env.fx, "late", AGENT_ID, Tamper::None).text,
    )
    .await;
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn f9_a_command_behind_the_peers_close_is_not_answered() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    ws.send(close_frame(Some(1000))).await.unwrap();
    // The stack may refuse a write after its Close; the command is behind it either way.
    let _ = ws
        .send(Message::Text(
            signed_command(&env.fx, "late", AGENT_ID, Tamper::None)
                .text
                .into(),
        ))
        .await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    while let (_, Got::Text(text)) = got(&mut ws).await {
        assert!(!text.contains("commandAck"), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn f10_a_job_command_without_a_usable_id_or_with_an_extra_property_closes_with_1002() {
    let mut env = Env::new();
    for text in [
        r#"{"type":"jobCommand","signedJob":"AA=="}"#,
        r#"{"type":"jobCommand","commandId":5,"signedJob":"AA=="}"#,
        r#"{"type":"jobCommand","commandId":"c","signedJob":"AA==","extra":1}"#,
    ] {
        let (_, mut ws) = env.connected(10).await;
        send(&mut ws, text).await;
        close_of(&mut ws, 1002, true).await;
    }
    assert_eq!(env.counts(), (0, 0));
}

/// F9c: a `commandId` whose longest possible answer (a `commandRejected` with the longest reason
/// word) cannot be encoded is not usable, as a missing one is not: the connection is closed with
/// 1002 before the gate, so nothing is taken, counted or logged by it. One byte less is still
/// answered.
#[tokio::test(start_paused = true)]
async fn f9c_a_command_id_whose_answer_cannot_be_encoded_closes_with_1002() {
    use shared_proto::{InstructionRejectReason, MAX_CONTROL_MESSAGE_LEN};
    let encodes = |len: usize, reason: InstructionRejectReason| {
        AgentMessage::CommandRejected {
            command_id: "x".repeat(len),
            reason,
        }
        .encode()
        .is_ok()
    };
    // The longest ID whose answer with the longest reason still encodes, found from the codec.
    let longest = (0..MAX_CONTROL_MESSAGE_LEN)
        .rev()
        .find(|len| encodes(*len, channel::LONGEST_REASON))
        .unwrap();
    assert!(!encodes(longest + 1, channel::LONGEST_REASON));
    // No other reason's answer is longer, so the check covers every answer.
    for reason in [
        InstructionRejectReason::Malformed,
        InstructionRejectReason::UnknownKey,
        InstructionRejectReason::BadSignature,
        InstructionRejectReason::UnsupportedVersion,
        InstructionRejectReason::NotForThisAgent,
    ] {
        assert!(encodes(longest, reason), "{reason:?}");
    }
    let command = |len: usize| {
        let text = format!(
            r#"{{"type":"jobCommand","commandId":"{}"}}"#,
            "x".repeat(len)
        );
        assert!(text.len() <= MAX_CONTROL_MESSAGE_LEN, "the command decodes");
        text
    };
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    send(&mut ws, &command(longest)).await;
    let (_, got) = answer(&mut ws).await;
    assert_eq!(got["type"], "commandRejected");
    assert_eq!(env.counts(), (0, 1));
    send(&mut ws, &command(longest + 1)).await;
    close_of(&mut ws, 1002, true).await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.counts(), (0, 1));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    // The gate saw the first command only.
    let summary = env.log.lines("refused on this connection");
    assert_eq!(summary.len(), 1, "{summary:?}");
    assert!(summary[0].contains("malformed=1"), "{summary:?}");
}

/// F-drain: a job command read while the agent drains its own Close (after 4003 or 1002) is
/// discarded: no answer and no intake.
#[tokio::test(start_paused = true)]
async fn f_drain_a_job_command_during_the_agents_own_close_is_discarded() {
    for second_hello in [false, true] {
        let mut env = Env::new();
        let (_, mut ws) = env.connected(10).await;
        let code = if second_hello {
            send(&mut ws, &hello(10)).await;
            1002
        } else {
            4003
        };
        // `finish` sets the phase before it writes the Close, and this end has not read the
        // Close yet, so the stack is still open for writing: the command goes to the pipe while
        // the agent drains.
        env.wait_phase(Phase::Closing).await;
        ws.send(Message::Text(
            signed_command(&env.fx, "late", AGENT_ID, Tamper::None)
                .text
                .into(),
        ))
        .await
        .expect("the command is written while the agent drains");
        let (_, got_code) = close_after_heartbeats(&mut ws, false).await;
        assert_eq!(got_code, Some(code));
        env.wait_phase(Phase::Waiting).await;
        assert_eq!(env.counts(), (0, 0));
        assert!(env.intake.taken.lock().unwrap().is_empty());
        // The stack stops reading at the agent's Close; whatever the agent wrote after it is
        // still in the pipe. There must be none: the command was not answered.
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(DEADLINE, ws.get_mut().read_to_end(&mut rest)).await;
        assert!(matches!(ended, Ok(Ok(_))), "the agent ended the connection");
        assert!(rest.is_empty(), "the agent wrote after its Close: {rest:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn f11_other_valid_messages_are_dropped_with_a_debug_line_and_count_as_frames() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    let texts = [
        format!(r#"{{"type":"hmiResponse","jobId":"{JOB_ID}","requestId":"r1"}}"#),
        format!(r#"{{"type":"seedKeyResponse","jobId":"{JOB_ID}","requestId":"r1","key":"AAAA"}}"#),
    ];
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    until(hello_at + secs(25)).await;
    for text in &texts {
        send(&mut ws, text).await;
    }
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        30,
        "tick: nothing was sent before it",
    );
    for tick in [40, 50] {
        assert_after(hello_at, heartbeat(&mut ws).await, tick, "tick");
    }
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 55, "idle from the last of them");
    assert_eq!(env.counts(), (0, 0));
    let debug = env
        .log
        .lines("DEBUG")
        .iter()
        .filter(|line| line.contains("not handled"))
        .count();
    assert_eq!(debug, texts.len());
}

/// Each `cancelCommand` is handed to the intake, a repeat included; nothing answers it and the
/// connection goes on, counted from it.
#[tokio::test(start_paused = true)]
async fn a_cancel_command_reaches_the_intake_and_is_not_answered() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    until(hello_at + secs(5)).await;
    let cancel = format!(r#"{{"type":"cancelCommand","jobId":"{JOB_ID}"}}"#);
    send(&mut ws, &cancel).await;
    send(&mut ws, &cancel).await;
    for tick in [10, 20, 30] {
        assert_after(hello_at, heartbeat(&mut ws).await, tick, "tick");
    }
    assert_eq!(*env.intake.cancelled.lock().unwrap(), [JOB_ID, JOB_ID]);
    assert_eq!(env.counts(), (0, 0));
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 35, "idle from the cancel");
}

#[tokio::test(start_paused = true)]
async fn f12_text_that_does_not_decode_closes_with_1002() {
    let mut env = Env::new();
    for text in [
        "not json".to_owned(),
        r#"{"type":"nope"}"#.to_owned(),
        r#"{"type":"heartbeat","extra":1}"#.to_owned(),
        r#"{"type":"eventAck"}"#.to_owned(),
    ] {
        let (_, mut ws) = env.connected(10).await;
        send(&mut ws, &text).await;
        close_of(&mut ws, 1002, true).await;
    }
}

#[test]
fn f13_a_decode_error_of_too_large_closes_with_1009() {
    // The stack's limit is the decoder's, so the stack refuses such a text first (F15); what
    // the loop does with the decoder's error is its close code.
    let text = "x".repeat(MAX_CONTROL_MESSAGE_LEN + 1);
    let error = ServerMessage::decode(&text).unwrap_err();
    assert_eq!(error.close_code(), CLOSE_CODE_TOO_BIG);
}

#[tokio::test(start_paused = true)]
async fn f14_a_binary_frame_closes_with_1003() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    ws.send(Message::Binary(vec![0].into())).await.unwrap();
    close_of(&mut ws, 1003, true).await;
}

#[tokio::test(start_paused = true)]
async fn f15_a_frame_over_the_limit_or_against_the_rules_gets_its_close() {
    let mut env = Env::new();
    // 131072 bytes pass.
    let (_, mut ws) = env.connected(10).await;
    let head = r#"{"type":"jobCommand","commandId":"c","signedJob":""#;
    let pad = MAX_CONTROL_MESSAGE_LEN - head.len() - 2;
    send(&mut ws, &format!("{head}{}\"}}", "A".repeat(pad))).await;
    env.wait_commands(1).await;
    assert_eq!(env.status().phase, Phase::Connected);
    drop(ws);
    env.wait_phase(Phase::Waiting).await;
    // 131073 do not, and the rest are against the rules: the agent waits without reading.
    for fault in FAULTS {
        let (_, mut ws) = env.connected(10).await;
        let code = inject(&mut ws, fault).await;
        let at = Instant::now();
        let closed = close_of(&mut ws, code, false).await;
        assert_after(at, closed, 0, "the close comes at once");
    }
}

#[tokio::test(start_paused = true)]
async fn f16_an_end_of_stream_or_an_io_error_drops_the_connection() {
    let mut env = Env::new();
    let (_, ws) = env.connected(10).await;
    let at = Instant::now();
    drop(ws);
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
    // An I/O error: the next read fails.
    let (_, mut ws) = env.connected(10).await;
    env.dial.flags.fail_read.store(true, Ordering::SeqCst);
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    env.wait_phase(Phase::Waiting).await;
    env.dial.flags.fail_read.store(false, Ordering::SeqCst);
    assert!(env.status().heartbeat.is_none());
}

#[tokio::test(start_paused = true)]
async fn f17_stop_closes_with_1001_and_the_task_ends() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(env.status().phase, Phase::Stopped);
    env.conns.try_recv().unwrap_err();
}

// ---------------------------------------------------------------------------------------------
// G. A close from the server

/// A connection with `hello` 10 that the server closes with `code`; returns when it did.
async fn server_closes(env: &mut Env, code: Option<u16>) -> Instant {
    let (_, mut ws) = env.connected(10).await;
    ws.send(close_frame(code)).await.unwrap();
    let at = Instant::now();
    // The stack answers: one more read of the agent lets it.
    let (_, message) = got(&mut ws).await;
    assert!(matches!(message, Got::Close(_)));
    at
}

#[tokio::test(start_paused = true)]
async fn g1_1001_is_an_end_with_an_info_line() {
    let mut env = Env::new();
    let at = server_closes(&mut env, Some(1001)).await;
    let (next, _) = env.challenge().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
    assert_eq!(env.log.lines("WARN").len(), 0);
    assert!(env.log.contains("code=Some(1001)"));
}

#[tokio::test(start_paused = true)]
async fn g2_1000_no_code_or_an_unknown_code_is_an_end_with_an_info_line() {
    let mut env = Env::new();
    for code in [Some(1000), None, Some(4999), Some(3000)] {
        let _ = server_closes(&mut env, code).await;
    }
    let _ = env.challenge().await;
    assert_eq!(env.log.lines("WARN").len(), 0);
    assert!(env.log.contains("code=None"));
    assert!(!env.log.contains("reason-text-that-must-not-be-logged"));
}

#[tokio::test(start_paused = true)]
async fn g3_1002_1003_and_1009_are_an_end_with_a_warning() {
    let mut env = Env::new();
    for code in [1002, 1003, 1009] {
        let _ = server_closes(&mut env, Some(code)).await;
    }
    let _ = env.challenge().await;
    for code in [1002, 1003, 1009] {
        assert!(env.log.contains(&format!("code=Some({code})")));
    }
    // Each connection warns once, since `hello` opened a new window.
    assert_eq!(env.log.warns("server-closed-protocol"), 3);
}

/// A connection that lived 65 seconds from `hello` to its last frame, then the server's close.
async fn lived_then_closed(env: &mut Env, code: u16) -> Instant {
    let (hello_at, mut ws) = env.connected(30).await;
    until(hello_at + secs(65)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    until(hello_at + secs(70)).await;
    ws.send(close_frame(Some(code))).await.unwrap();
    let at = Instant::now();
    let _ = close_after_heartbeats(&mut ws, true).await;
    at
}

#[tokio::test(start_paused = true)]
async fn g4_4001_backs_off_to_the_cap_even_when_the_connection_lived() {
    let mut env = Env::new();
    let at = lived_then_closed(&mut env, 4001).await;
    let (next, _) = env.challenge().await;
    assert_eq!(gaps(&[at, next]), vec![60]);
    assert_eq!(env.log.warns("replaced"), 1);
}

#[tokio::test(start_paused = true)]
async fn g5_4002_backs_off_to_the_cap_with_one_refusal_warning_and_erases_nothing() {
    let mut env = Env::new();
    let record = std::fs::read(env.fx.record_path()).unwrap();
    let at = lived_then_closed(&mut env, 4002).await;
    let (next, challenge) = env.challenge().await;
    assert_eq!(gaps(&[at, next]), vec![60]);
    assert_eq!(env.log.warns("control channel refused"), 1);
    // The agent keeps running; a 403 now is no new warning, since the flag is set.
    let (_, mut stream, _) = env.session(challenge).await;
    json_reply(&mut stream, 403, "{}").await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.log.warns("control channel refused"), 1);
    assert_ne!(env.status().phase, Phase::Stopped);
    assert!(
        std::fs::read(env.fx.record_path()).unwrap() == record,
        "the record is untouched"
    );
}

#[tokio::test(start_paused = true)]
async fn g6_4003_is_an_end_with_a_warning() {
    let mut env = Env::new();
    let at = server_closes(&mut env, Some(4003)).await;
    let (next, _) = env.challenge().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
    assert_eq!(env.log.warns("server-closed-idle"), 1);
}

#[tokio::test(start_paused = true)]
async fn g8_a_close_code_the_stack_rewrites_is_seen_as_1002() {
    // The stack replaces a received Close code it does not accept (here 2000) with 1002 before the
    // agent sees it, so the agent logs 1002 as a protocol close at warn. That is accepted: the
    // path is G3's, the delay is the ordinary one.
    let mut env = Env::new();
    let at = server_closes(&mut env, Some(2000)).await;
    let (next, _) = env.challenge().await;
    assert_eq!(gaps(&[at, next]), vec![1]);
    assert_eq!(env.log.warns("server-closed-protocol"), 1);
    assert!(env.log.contains("code=Some(1002)"));
    assert!(!env.log.contains("code=Some(2000)"));
}

#[tokio::test(start_paused = true)]
async fn g7_a_close_while_the_agent_drains_its_own_is_discarded() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    let at = close_of_after(&mut ws, hello_at).await;
    // The server answers with a Close of its own, 4001, by hand: the agent's decision stands.
    let mut bytes = vec![0x88, 2];
    bytes.extend_from_slice(&4001u16.to_be_bytes());
    raw(&mut ws, &bytes).await;
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[at, next]), vec![1], "an ordinary delay, not the cap");
}

/// The idle close of a server that is silent: skips the heartbeats.
async fn close_of_after(ws: &mut Ws, hello_at: Instant) -> Instant {
    let (at, code) = close_after_heartbeats(ws, false).await;
    assert_eq!(code, Some(4003));
    assert_after(hello_at, at, 30, "the idle close");
    at
}

// ---------------------------------------------------------------------------------------------
// H. Stop, by phase

#[tokio::test(start_paused = true)]
async fn h1_stop_while_waiting_returns_at_once() {
    let mut env = Env::new();
    env.fail_challenge(503, &[], b"").await;
    env.wait_phase(Phase::Waiting).await;
    let at = Instant::now();
    env.handle.stop();
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 0, "no waiting");
}

#[tokio::test(start_paused = true)]
async fn h2_stop_during_an_http_call_drops_the_call() {
    let mut env = Env::new();
    let (_, mut stream, _) = env.request().await;
    env.handle.stop();
    env.handle.stopped().await;
    assert_dropped(&mut stream).await;
}

#[tokio::test(start_paused = true)]
async fn h3_stop_during_the_upgrade_handshake_drops_the_connection() {
    let mut env = Env::new();
    let _ = env.exchange().await;
    let (_, mut stream, _) = env.request().await;
    env.handle.stop();
    env.handle.stopped().await;
    assert_dropped(&mut stream).await;
}

#[tokio::test(start_paused = true)]
async fn h4_stop_after_the_101_closes_with_1001_within_the_write_and_drain_bounds() {
    // The peer answers: the stop returns at once.
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let at = Instant::now();
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 0, "answered");

    // The peer does not answer: the drain is bound at 5 s.
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let at = Instant::now();
    env.handle.stop();
    close_of(&mut ws, 1001, false).await;
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 5, "the drain");

    // The write does not finish: bound at 10 s, and no drain after it.
    let mut env = Env::new();
    let (_, _ws) = env.connected(10).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    let at = Instant::now();
    env.handle.stop();
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 10, "the write");
}

#[tokio::test(start_paused = true)]
async fn h5_stop_during_the_agents_own_drain_or_linger_ends_it() {
    // A drain: the idle close is written, the server does not answer, a stop comes.
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    let at = close_of_after(&mut ws, hello_at).await;
    tokio::time::sleep(secs(2)).await;
    env.handle.stop();
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 2, "the drain was cut short");

    // A linger.
    let mut env = Env::new();
    let (_, mut ws) = env.upgraded().await;
    let code = inject(&mut ws, Fault::BadUtf8).await;
    let at = close_of(&mut ws, code, false).await;
    tokio::time::sleep(secs(2)).await;
    env.handle.stop();
    env.handle.stopped().await;
    assert_after(at, Instant::now(), 2, "the linger was cut short");
}

#[tokio::test(start_paused = true)]
async fn h5_stop_during_a_stalled_heartbeat_write_drops_the_connection_at_once() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    // The first tick starts a write that never finishes; the stop comes 2 s into it.
    until(hello_at + secs(12)).await;
    let at = Instant::now();
    env.handle.stop();
    tokio::time::timeout(DEADLINE, env.handle.stopped())
        .await
        .expect("the stop waited for the stalled write");
    // Neither the 10 s write bound nor a Close's own write and drain.
    assert_after(at, Instant::now(), 0, "no waiting");
    assert!(env.fx.locks_are_free(), "both locks are released");
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    // No Close frame was sent: the connection was dropped.
    let (_, next) = got(&mut ws).await;
    assert_eq!(next, Got::Eof);
}

#[tokio::test(start_paused = true)]
async fn h5_a_heartbeat_write_that_completes_as_the_stop_comes_is_followed_by_close_1001() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    until(hello_at + secs(12)).await;
    // The transport can write again, and the stop is what wakes the session: the write is
    // polled before the stop, so it completes and the stop then sends Close 1001.
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    env.handle.stop();
    let (_, first) = got(&mut ws).await;
    assert_eq!(first, Got::Text(r#"{"type":"heartbeat"}"#.to_owned()));
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(env.status().phase, Phase::Stopped);
}

#[tokio::test(start_paused = true)]
async fn h7_a_stopped_session_shows_no_heartbeat_interval() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    assert_eq!(env.status().heartbeat, Some(secs(10)));
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    let status = env.status();
    assert_eq!(status.phase, Phase::Stopped);
    assert!(status.heartbeat.is_none());
}

#[tokio::test(start_paused = true)]
async fn h6_a_dropped_handle_or_a_second_stop_is_one_stop() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    env.handle.stop();
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    let (_, next) = got(&mut ws).await;
    assert_eq!(next, Got::Eof, "one close only");

    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let mut done = env.handle.done.clone();
    drop(env.handle);
    close_of(&mut ws, 1001, true).await;
    tokio::time::timeout(DEADLINE, done.wait_for(|done| *done))
        .await
        .unwrap()
        .unwrap();
}

// ---------------------------------------------------------------------------------------------
// I. Writers, and the delay's rules

#[test]
fn i_the_delay_doubles_to_the_cap_resets_and_a_retry_after_only_lengthens() {
    let mut delay = Backoff::new();
    assert_eq!(delay.delay(), secs(1));
    let mut seen = Vec::new();
    for _ in 0..8 {
        seen.push(delay.delay().as_secs());
        delay.after_wait();
    }
    assert_eq!(seen, vec![1, 2, 4, 8, 16, 32, 60, 60]);
    delay.reset();
    assert_eq!(delay.delay(), backoff::INITIAL);
    delay.cap();
    assert_eq!(delay.delay(), backoff::CAP);
    let mut delay = Backoff::new();
    assert_eq!(delay.wait(Some(30)), secs(30));
    assert_eq!(delay.wait(Some(1)), secs(1));
    delay.after_wait();
    delay.after_wait();
    assert_eq!(delay.wait(Some(3)), secs(4));
    assert_eq!(delay.wait(None), secs(4));
    let base = Instant::now();
    assert!(!backoff::lived(base, base + Duration::from_millis(59_999)));
    assert!(backoff::lived(base, base + secs(60)));
}

#[tokio::test(start_paused = true)]
async fn i_the_delay_resets_only_when_the_connection_lived_from_hello_to_its_last_frame() {
    let mut env = Env::new();
    // Three failures: the delay is 8 afterwards.
    for _ in 0..3 {
        env.fail_challenge(503, &[], b"").await;
    }
    // Lived: the last frame 65 s after hello; the idle close follows 90 s later.
    let (hello_at, mut ws) = env.connected(30).await;
    until(hello_at + secs(65)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    let (closed, code) = close_after_heartbeats(&mut ws, true).await;
    assert_eq!(code, Some(4003));
    assert_after(hello_at, closed, 155, "the idle close");
    let (next, mut stream, _) = env.request().await;
    assert_eq!(gaps(&[closed, next]), vec![1], "reset to 1 s, not 8");
    // This attempt fails with 503: its wait is 2 s, and the delay is 4 afterwards.
    reply(&mut stream, 503, &[], b"").await;
    // The last frame of this connection was at 55 s: it did not live, though it lasted 145 s.
    let (hello_at, mut ws) = env.connected(30).await;
    until(hello_at + secs(55)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    let (closed, _) = close_after_heartbeats(&mut ws, true).await;
    assert_after(hello_at, closed, 145, "the idle close");
    let (next, mut stream, _) = env.request().await;
    assert_eq!(
        gaps(&[closed, next]),
        vec![4],
        "not reset: the delay stays doubled"
    );
    // This attempt fails too: 8 s wait, then 16.
    reply(&mut stream, 503, &[], b"").await;
    // Exactly 60 s lives.
    let (hello_at, mut ws) = env.connected(40).await;
    until(hello_at + secs(60)).await;
    send(&mut ws, r#"{"type":"heartbeat"}"#).await;
    let (closed, _) = close_after_heartbeats(&mut ws, true).await;
    let (next, ..) = env.request().await;
    assert_eq!(gaps(&[closed, next]), vec![1], "60 s lived is enough");
}

// ---------------------------------------------------------------------------------------------
// J. Clocks

/// The full paths the tree of one `use` declaration imports, however it is braced.
fn imported(prefix: &str, tree: &str, paths: &mut Vec<String>) {
    let tree = tree.trim();
    let Some(open) = tree.find('{') else {
        // Without its `as` alias.
        let path = tree.split_whitespace().next().unwrap_or_default();
        if !path.is_empty() {
            paths.push(format!("{prefix}{path}"));
        }
        return;
    };
    let prefix = format!("{prefix}{}", tree[..open].trim());
    let inner = &tree[open + 1..];
    let inner = &inner[..inner.rfind('}').unwrap_or(inner.len())];
    let (mut depth, mut start) = (0_u32, 0);
    for (at, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                imported(&prefix, &inner[start..at], paths);
                start = at + 1;
            }
            _ => {}
        }
    }
    imported(&prefix, &inner[start..], paths);
}

/// Whether `code` has `word` with no identifier character on either side.
fn has_word(code: &str, word: &str) -> bool {
    let in_identifier = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(word).any(|(at, _)| {
        !code[..at].ends_with(in_identifier) && !code[at + word.len()..].starts_with(in_identifier)
    })
}

/// The clocks that a paused runtime does not drive which `source` reaches, each named once:
/// the wall clock, or `std`'s `Instant`, by its path or through any `use` of it, or
/// `std::time` imported as a whole. Comment lines are not looked at.
fn clock_uses(source: &str) -> Vec<&'static str> {
    let code = source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut found: std::collections::BTreeSet<&'static str> =
        ["SystemTime", "UNIX_EPOCH", "std::time::Instant"]
            .into_iter()
            .filter(|word| code.contains(word))
            .collect();
    if has_word(&code, "chrono") {
        found.insert("chrono");
    }
    for (at, keyword) in code.match_indices("use ") {
        if code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let tree = code[at + keyword.len()..].split(';').next().unwrap_or("");
        let mut paths = Vec::new();
        imported("", tree, &mut paths);
        for path in paths {
            match path.trim_start_matches("::") {
                "std::time::Instant" => found.insert("std::time::Instant"),
                "std::time" | "std::time::self" | "std::time::*" => found.insert("std::time"),
                _ => false,
            };
        }
    }
    found.into_iter().collect()
}

/// The `.rs` files under `dir` that are not test modules.
fn session_sources(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            session_sources(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
            files.push(path);
        }
    }
}

#[test]
fn j_the_session_reads_no_wall_clock() {
    // The search itself sees the forms an import can take.
    for source in [
        "use std::time::Instant;",
        "use std::time::{Duration, Instant};",
        "use std::{\n    io,\n    time::{Duration, Instant as Clock},\n};",
        "use std::{time::Instant};",
        "use std::time;",
        "use std::time::{self, Duration};",
        "pub(crate) use ::std::time::*;",
        "fn f() { let _ = std::time::Instant::now(); }",
        "use std::time::SystemTime;",
        "fn f() { let _ = std::time::UNIX_EPOCH.elapsed(); }",
    ] {
        assert!(!clock_uses(source).is_empty(), "not seen: {source}");
    }
    for source in [
        "use std::time::Duration;",
        "use tokio::time::Instant;",
        "fn synchronous() { let chronological = 1; }",
        "use std::{io, time::Duration};\nuse tokio::time::{self, Instant};",
        "// use std::time::Instant;",
    ] {
        assert_eq!(clock_uses(source), Vec::<&str>::new(), "{source}");
    }
    // One use is one finding, however it is imported.
    for source in [
        "use std::time::Instant;",
        "use std::time::Duration;\nuse std::time::Instant;",
        "use std::time::{Duration, Instant};\nfn f() { let _ = std::time::Instant::now(); }",
    ] {
        assert_eq!(clock_uses(source), ["std::time::Instant"], "{source}");
    }
    assert_eq!(clock_uses("use chrono::Utc;"), ["chrono"]);

    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src.join("control.rs")];
    session_sources(&src.join("control"), &mut files);
    // The debug-only network fault layer (ADR-522), which a release agent does not build, times
    // its file reads and delays on `std`'s monotonic `Instant`; no other clock is allowed it.
    let fault = src.join("control").join("dial").join("fault.rs");
    assert!(files.contains(&fault), "{files:?}");
    assert!(files.len() > 5, "{files:?}");
    for file in files {
        let found = clock_uses(&std::fs::read_to_string(&file).unwrap());
        let allowed: &[&str] = if file == fault {
            &["std::time::Instant"]
        } else {
            &[]
        };
        assert_eq!(found, allowed, "the library reads a clock in {file:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// L. Logging

#[tokio::test(start_paused = true)]
async fn l_one_info_line_at_hello_and_one_at_the_end_and_no_secret_is_logged() {
    let mut env = Env::new();
    let exchanged = env.exchange().await;
    let (_, mut ws, seen) = env.upgrade().await;
    send(&mut ws, &hello(10)).await;
    env.wait_phase(Phase::Connected).await;
    send(&mut ws, &job_command("command-id-that-must-not-be-logged")).await;
    env.wait_commands(1).await;
    ws.send(close_frame(Some(1000))).await.unwrap();
    let _ = got(&mut ws).await;
    env.wait_phase(Phase::Waiting).await;
    let info = env.log.lines("INFO");
    assert_eq!(
        info.iter()
            .filter(|l| l.contains("control channel connected"))
            .count(),
        1
    );
    assert_eq!(
        info.iter()
            .filter(|l| l.contains("control channel ended"))
            .count(),
        1
    );
    let secrets = [exchanged.secrets, seen.secrets()].concat();
    for secret in secrets.iter().map(String::as_str).chain([
        "command-id-that-must-not-be-logged",
        "reason-text-that-must-not-be-logged",
        "c2lnbmVk",
    ]) {
        assert!(
            !env.log.contains(secret),
            "a secret or a body is in the log"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The stack's read errors, mirrored from the server

#[test]
fn a_read_error_is_classified_by_what_the_stack_says() {
    use tungstenite::Error;
    use tungstenite::error::{CapacityError, ProtocolError};
    assert_eq!(
        channel::classify_read_error(&Error::Capacity(CapacityError::MessageTooLong {
            size: 2,
            max_size: 1
        })),
        channel::Action::Linger(1009)
    );
    assert_eq!(
        channel::classify_read_error(&Error::Utf8("bad".to_owned())),
        channel::Action::Linger(1002)
    );
    assert_eq!(
        channel::classify_read_error(&Error::Protocol(ProtocolError::MaskedFrameFromServer)),
        channel::Action::Linger(1002)
    );
    assert_eq!(
        channel::classify_read_error(&Error::Protocol(
            ProtocolError::ResetWithoutClosingHandshake
        )),
        channel::Action::Drop
    );
    assert_eq!(
        channel::classify_read_error(&Error::ConnectionClosed),
        channel::Action::Drop
    );
    assert_eq!(
        channel::classify_read_error(&Error::AlreadyClosed),
        channel::Action::Drop
    );
    assert_eq!(
        channel::classify_read_error(&Error::Io(io::Error::other("gone"))),
        channel::Action::Drop
    );
}

// ---------------------------------------------------------------------------------------------
// O. The outbox (ADR-478): sending, `eventAck` and the `received` event. The case numbers are
// the ones of the outbox send spec (C1 to C19; C19 is in the server's tests).

/// The next `count` messages must be events; returns their texts, byte for byte.
async fn texts(ws: &mut Ws, count: usize) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..count {
        let (_, message) = got(ws).await;
        let Got::Text(text) = message else {
            panic!("an event is next, got {message:?}");
        };
        assert!(text.contains(r#""type":"agentEvent""#), "{text}");
        out.push(text);
    }
    out
}

/// Nothing but the connection's `reconcile` arrives within `wait` (the paused clock moves on while
/// the test waits).
async fn quiet(ws: &mut Ws, wait: u64) {
    let until = tokio::time::Instant::now() + secs(wait);
    loop {
        match tokio::time::timeout_at(until, ws.next()).await {
            Err(_) => return,
            Ok(Some(Ok(Message::Text(text)))) if text.starts_with(r#"{"type":"reconcile""#) => {}
            Ok(other) => panic!("nothing was to be sent, got {other:?}"),
        }
    }
}

/// A `jobState` event text whose size makes a few of them fill the outbox.
fn big_event_text(seq: u64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(&event_text(seq, "running")).unwrap();
    value["detail"] = "x".repeat(129_000).into();
    value.to_string()
}

fn received_of(seq: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "agentEvent", "seq": seq, "kind": "jobState", "jobId": JOB_ID, "state": "received"
    })
}

/// [`received_of`] for the job [`job_n`]`(n)`.
fn received_of_n(seq: u64, n: u32) -> serde_json::Value {
    serde_json::json!({
        "type": "agentEvent", "seq": seq, "kind": "jobState", "jobId": job_n(n), "state": "received"
    })
}

fn verified(env: &Env, id: &str) -> String {
    signed_command(&env.fx, id, AGENT_ID, Tamper::None).text
}

/// A verified command for the job [`job_n`]`(n)` at the fixtures' generation.
fn verified_job(env: &Env, id: &str, n: u32) -> String {
    signed_job(&env.fx, id, &job_n(n), GENERATION).text
}

/// C1: events pending at `hello` are sent in order after it and nothing before it.
#[tokio::test(start_paused = true)]
async fn outbox_c1_pending_events_are_sent_in_order_after_hello_and_nothing_before() {
    let mut env = Env::new();
    for state in ["received", "running", "completed"] {
        env.append(state).await;
    }
    let (_, mut ws) = env.upgraded().await;
    quiet(&mut ws, 5).await;
    send(&mut ws, &hello(60)).await;
    let hello_at = Instant::now();
    for (want, state) in [(1, "received"), (2, "running"), (3, "completed")] {
        let (at, seq, name) = event(&mut ws).await;
        assert_eq!((seq, name.as_str()), (want, state));
        assert_after(hello_at, at, 0, "sent at once");
    }
    // They are not frames: the heartbeat comes on its tick.
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick");
}

/// C2: an append while connected is sent at once, after the earlier ones.
#[tokio::test(start_paused = true)]
async fn outbox_c2_an_append_while_connected_is_sent_without_waiting_for_a_tick() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    quiet(&mut ws, 3).await;
    let appended = Instant::now();
    env.append("received").await;
    let (at, seq, _) = event(&mut ws).await;
    assert_eq!(seq, 1);
    assert_after(appended, at, 0, "no tick");
    env.append("running").await;
    env.append("completed").await;
    assert_eq!(events(&mut ws, 2).await, [2, 3]);
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick");
}

/// C3: an append during any phase before `hello` is sent after the next `hello`.
async fn append_in_phase_then_hello(phase: &str) {
    let mut env = Env::new();
    let mut ws = match phase {
        "waiting" => {
            env.fail_challenge(503, &[], b"").await;
            env.wait_phase(Phase::Waiting).await;
            env.append("received").await;
            env.upgraded().await.1
        }
        "exchange" => {
            let (_, challenge) = env.challenge().await;
            env.append("received").await;
            let (_, mut stream, session) = env.session(challenge).await;
            env.proved_reply(&mut stream, &session, 200, &token_body(&token_text()))
                .await;
            env.upgrade().await.1
        }
        "upgrade" => {
            env.exchange().await;
            env.append("received").await;
            env.upgrade().await.1
        }
        _ => {
            let (_, ws) = env.upgraded().await;
            env.append("received").await;
            ws
        }
    };
    quiet(&mut ws, 1).await;
    send(&mut ws, &hello(60)).await;
    assert_eq!(event(&mut ws).await.1, 1);
}

#[tokio::test(start_paused = true)]
async fn outbox_c3_an_append_while_waiting_is_sent_after_the_next_hello() {
    append_in_phase_then_hello("waiting").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c3_an_append_during_the_exchange_is_sent_after_the_next_hello() {
    append_in_phase_then_hello("exchange").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c3_an_append_during_the_upgrade_is_sent_after_the_next_hello() {
    append_in_phase_then_hello("upgrade").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c3_an_append_before_hello_is_sent_after_it() {
    append_in_phase_then_hello("hello").await;
}

/// C4: an acknowledged event is not sent again by a later connection.
#[tokio::test(start_paused = true)]
async fn outbox_c4_an_acknowledged_event_is_not_sent_on_a_later_connection() {
    let mut env = Env::new();
    for state in ["received", "running", "completed"] {
        env.append(state).await;
    }
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 3).await, [1, 2, 3]);
    send(&mut ws, &ack(2)).await;
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 1).await, [3], "only the unacknowledged one");
    quiet(&mut ws, 5).await;
    send(&mut ws, &ack(3)).await;
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    quiet(&mut ws, 5).await;
    assert_eq!(env.counts(), (0, 0));
}

/// C5: a connection that ends between the send and the acknowledgement; the next one sends the
/// events again, with the same text and in the same order. `how` is how it ends.
async fn the_events_come_again_after(how: &str) {
    let mut env = Env::new();
    for state in ["received", "running"] {
        env.append(state).await;
    }
    let (_, mut ws) = env.connected(10).await;
    let first = texts(&mut ws, 2).await;
    match how {
        "reset" => drop(ws),
        "peer close" => {
            ws.send(close_frame(Some(1000))).await.unwrap();
            let _ = got(&mut ws).await;
        }
        "replaced" => {
            ws.send(close_frame(Some(4001))).await.unwrap();
            let _ = got(&mut ws).await;
        }
        _ => {
            let (_, code) = close_after_heartbeats(&mut ws, true).await;
            assert_eq!(code, Some(4003));
        }
    }
    let (_, mut ws) = env.connected(10).await;
    assert_eq!(
        texts(&mut ws, 2).await,
        first,
        "the same text in the same order"
    );
}

#[tokio::test(start_paused = true)]
async fn outbox_c5_the_events_come_again_after_a_reset() {
    the_events_come_again_after("reset").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c5_the_events_come_again_after_the_peer_closes() {
    the_events_come_again_after("peer close").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c5_the_events_come_again_after_the_idle_close() {
    the_events_come_again_after("idle").await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c5_the_events_come_again_after_a_replaced_close() {
    the_events_come_again_after("replaced").await;
}

/// C6: an acknowledgement that covers events this connection has not sent yet skips them.
#[tokio::test(start_paused = true)]
async fn outbox_c6_an_ack_covering_events_not_yet_sent_skips_them() {
    let mut env = Env::new();
    for _ in 0..5 {
        env.append("running").await;
    }
    let (_, mut ws) = env.upgraded().await;
    // Both are read before the outbox arm is polled.
    send(&mut ws, &hello(60)).await;
    send(&mut ws, &ack(4)).await;
    assert_eq!(events(&mut ws, 1).await, [5]);
    env.append("completed").await;
    assert_eq!(events(&mut ws, 1).await, [6], "sending goes on at n + 1");
}

/// C7: an acknowledgement at or below the acknowledged number changes nothing and is a frame.
#[tokio::test(start_paused = true)]
async fn outbox_c7_an_old_ack_is_ignored_and_counts_as_a_frame() {
    let mut env = Env::new();
    env.append("received").await;
    env.append("running").await;
    let (hello_at, mut ws) = env.connected(10).await;
    assert_eq!(events(&mut ws, 2).await, [1, 2]);
    send(&mut ws, &ack(2)).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick");
    until(hello_at + secs(25)).await;
    send(&mut ws, &ack(1)).await;
    send(&mut ws, &ack(2)).await;
    for tick in [30, 40, 50] {
        assert_after(hello_at, heartbeat(&mut ws).await, tick, "tick");
    }
    let at = close_of(&mut ws, 4003, true).await;
    assert_after(hello_at, at, 55, "idle from the old ack");
}

/// C8: an acknowledgement above the highest number assigned closes with 1002 and drops nothing.
#[tokio::test(start_paused = true)]
async fn outbox_c8_an_ack_above_the_highest_number_closes_with_1002_and_drops_nothing() {
    let mut env = Env::new();
    env.append("received").await;
    env.append("running").await;
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 2).await, [1, 2]);
    send(&mut ws, &ack(3)).await;
    close_of(&mut ws, 1002, true).await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.log.warns("event-ack"), 1);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 2).await, [1, 2], "nothing was dropped");
}

/// C9: a backlog is sent at most 64 past the acknowledged number, while heartbeats keep their
/// ticks and reads go on.
#[tokio::test(start_paused = true)]
async fn outbox_c9_a_backlog_is_sent_within_the_window_and_heartbeats_keep_their_ticks() {
    let mut env = Env::new();
    for _ in 0..200 {
        env.append("running").await;
    }
    let (hello_at, mut ws) = env.connected(10).await;
    let first = events(&mut ws, 64).await;
    assert_eq!(first, (1..=64).collect::<Vec<_>>());
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        10,
        "tick: no 65th event came",
    );
    send(&mut ws, &ack(10)).await;
    assert_eq!(events(&mut ws, 10).await, (65..=74).collect::<Vec<_>>());
    quiet(&mut ws, 1).await;
    send(&mut ws, &ack(100)).await;
    // 75 to 100 were acknowledged unsent (C6), so the window of 64 past 100 holds 101 to 164.
    assert_eq!(events(&mut ws, 64).await, (101..=164).collect::<Vec<_>>());
    send(&mut ws, &ack(150)).await;
    assert_eq!(events(&mut ws, 36).await, (165..=200).collect::<Vec<_>>());
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick");
}

/// C10: an event write that fails or stalls drops the connection and the event stays.
async fn an_event_write_goes_wrong(stall: bool) {
    let mut env = Env::new();
    let (_, ws) = env.connected(60).await;
    let flag = if stall {
        &env.dial.flags.stall_write
    } else {
        &env.dial.flags.fail_write
    };
    flag.store(true, Ordering::SeqCst);
    let at = Instant::now();
    env.append("received").await;
    env.wait_phase(Phase::Waiting).await;
    assert_after(
        at,
        Instant::now(),
        if stall { 10 } else { 0 },
        "the write bound",
    );
    assert!(env.log.contains("write"), "dropped as a write");
    flag.store(false, Ordering::SeqCst);
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 1).await, [1], "the event stayed");
}

#[tokio::test(start_paused = true)]
async fn outbox_c10_an_event_write_that_fails_drops_the_connection_and_the_event_stays() {
    an_event_write_goes_wrong(false).await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c10_an_event_write_that_stalls_drops_the_connection_and_the_event_stays() {
    an_event_write_goes_wrong(true).await;
}

#[tokio::test(start_paused = true)]
async fn outbox_c10_a_stop_during_a_stalled_event_write_drops_without_a_close() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    env.dial.flags.stall_write.store(true, Ordering::SeqCst);
    env.append("received").await;
    tokio::time::sleep(secs(2)).await;
    let at = Instant::now();
    env.handle.stop();
    tokio::time::timeout(DEADLINE, env.handle.stopped())
        .await
        .expect("the stop waited for the stalled write");
    assert_after(at, Instant::now(), 0, "no waiting");
    env.dial.flags.stall_write.store(false, Ordering::SeqCst);
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no Close");
    env.restart().await;
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 1).await, [1], "the event stayed");
}

/// C11: a stop with events pending sends Close 1001; a new session on the same directory sends
/// all of them again.
#[tokio::test(start_paused = true)]
async fn outbox_c11_a_stop_with_events_pending_closes_with_1001_and_the_next_session_sends_them() {
    let mut env = Env::new();
    for state in ["received", "running", "completed"] {
        env.append(state).await;
    }
    let (_, mut ws) = env.connected(60).await;
    let first = texts(&mut ws, 3).await;
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.restart().await;
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(texts(&mut ws, 3).await, first);
}

/// C12: a verified command goes to the intake, its `received` event is durable, then `commandAck`
/// is written, then the event is sent with its number.
#[tokio::test(start_paused = true)]
async fn outbox_c12_a_verified_command_is_recorded_before_it_is_acknowledged() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "cmd-1")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(
        answered,
        serde_json::json!({"type": "commandAck", "commandId": "cmd-1"})
    );
    // The event is in the file by the time the ack is read, and the intake has the job.
    let file = std::fs::read(
        env.fx
            .dir
            .path()
            .join("outbox")
            .join(format!("{AGENT_ID}.outbox")),
    )
    .unwrap();
    assert!(
        file.windows(10).any(|w| w == b"\"received\""),
        "the event is durable"
    );
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    let (_, seq, state) = event(&mut ws).await;
    assert_eq!((seq, state.as_str()), (1, "received"));
    send(&mut ws, &ack(1)).await;
    assert_eq!(env.counts(), (1, 0));
}

/// The event is a `jobState` event of the job, in the exact form.
#[tokio::test(start_paused = true)]
async fn outbox_c12_the_received_event_is_a_job_state_event_of_the_job() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "cmd-1")).await;
    let _ = answer(&mut ws).await;
    let (_, message) = got(&mut ws).await;
    let Got::Text(text) = message else {
        panic!("{message:?}")
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        received_of(1)
    );
    AgentMessage::decode(&text).unwrap();
}

/// C13: a `received` append whose write fails withholds the ack and closes the connection with
/// 1011 (the session reopens the outbox before the next one); it warns once and counts nothing.
#[tokio::test(start_paused = true)]
async fn outbox_c13_a_failed_append_withholds_the_ack_and_closes_with_1011() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted write failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    // No ack: the close is the next thing the agent writes.
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(
        env.intake.taken.lock().unwrap().len(),
        1,
        "handed over before the append"
    );
    assert_eq!(env.log.warns("outbox-write"), 1);
    assert!(!env.log.contains("commandId"));
    assert!(
        env.intake.received.lock().unwrap().is_empty(),
        "the intake is not told of a job whose `received` was not appended"
    );
}

/// A write failure on the `received` append ends the connection; the next one reopens the
/// outbox; the redelivered command is a duplicate (the job was recorded before the append failed), acknowledged with no event, and a new job gets the event.
#[tokio::test(start_paused = true)]
async fn outbox_reopen_a_write_failure_closes_with_1011_and_the_next_connection_reopens() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted write failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    assert!(env.outbox().is_poisoned_for_test().await);
    fail.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    assert!(!env.outbox().is_poisoned_for_test().await, "reopened");
    send(&mut ws, &verified(&env, "a")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    // The job was recorded before the append failed: its redelivery is a duplicate (ADR-489),
    // acknowledged with no `received` event, not one more intake call.
    assert_eq!(env.intake.calls(), 1);
    assert_eq!(env.counts(), (1, 0));
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "b", 2)).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    let (_, seq, state) = event(&mut ws).await;
    assert_eq!(
        (seq, state.as_str()),
        (1, "received"),
        "a new job gets the event"
    );
    assert_eq!(env.counts(), (2, 0));
}

/// An acknowledgement whose rewrite poisons the outbox (the sync after the rename fails) closes the
/// connection with 1011, and the next connection reopens it: appends work again.
#[tokio::test(start_paused = true)]
async fn outbox_reopen_an_acknowledgement_that_poisons_closes_with_1011() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::AfterRename && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted sync failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    env.outbox()
        .append(Kind::Other, big_event_text)
        .await
        .unwrap();
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 1).await, [1]);
    fail.store(true, Ordering::SeqCst);
    // Nothing is pending after it: the rewrite is due, renames and fails its sync.
    send(&mut ws, &ack(1)).await;
    close_of(&mut ws, 1011, true).await;
    assert!(env.outbox().is_poisoned_for_test().await);
    fail.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    assert!(!env.outbox().is_poisoned_for_test().await, "reopened");
    send(&mut ws, &verified(&env, "a")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(events(&mut ws, 1).await, [2]);
}

/// A reopen that fails with an I/O error keeps the session reconnecting: a command that finds the
/// outbox still poisoned closes the connection with 1011, and once the fault clears the next
/// connection reopens it and the command is acknowledged.
#[tokio::test(start_paused = true)]
async fn outbox_reopen_an_io_failure_keeps_the_session_reconnecting_until_it_clears() {
    let write_fails = Arc::new(AtomicBool::new(false));
    let open_fails = Arc::new(AtomicBool::new(false));
    let (write_flag, open_flag) = (Arc::clone(&write_fails), Arc::clone(&open_fails));
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            let failing = match step {
                crate::outbox::Step::BeforeWrite => write_flag.load(Ordering::SeqCst),
                crate::outbox::Step::AfterRename => open_flag.load(Ordering::SeqCst),
                _ => false,
            };
            if failing {
                return Err(io::Error::other("a scripted failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    write_fails.store(true, Ordering::SeqCst);
    open_fails.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    // The reopen fails before this connection: the command finds the outbox poisoned.
    let (_, mut ws) = env.connected(60).await;
    // A redelivery of the first job is a duplicate, acknowledged even while the outbox is
    // poisoned (ADR-489); a new job is what finds the outbox poisoned.
    send(&mut ws, &verified(&env, "a")).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    send(&mut ws, &verified_job(&env, "b", 2)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (1, 0));
    assert!(env.log.warns("outbox-reopen") >= 1);
    assert_eq!(env.log.warns("outbox-poisoned"), 1);
    write_fails.store(false, Ordering::SeqCst);
    open_fails.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "c", 3)).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(events(&mut ws, 1).await, [1]);
    assert_eq!(env.counts(), (2, 0));
}

/// A reopen that finds the file corrupt ends the session as a local fact: no more connections,
/// and the handle says why (`ngr-agent connect` exits 1).
#[tokio::test(start_paused = true)]
async fn outbox_reopen_a_corrupt_file_ends_the_session() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted write failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    // The agent waits out its delay before it reopens, so this lands first.
    let path = env
        .fx
        .dir
        .path()
        .join("outbox")
        .join(format!("{AGENT_ID}.outbox"));
    std::fs::write(path, b"not an outbox").unwrap();
    tokio::time::timeout(DEADLINE, env.handle.stopped())
        .await
        .expect("the session ended by itself");
    assert_eq!(env.handle.ended(), Some(Ended::OutboxUnusable));
    assert_eq!(env.status().phase, Phase::Stopped);
    assert!(env.conns.try_recv().is_err(), "no connection was made");
}

#[tokio::test(start_paused = true)]
async fn outbox_c13_a_full_outbox_withholds_the_ack() {
    let mut env = Env::new();
    // 65 events of about 129 KB pass 8 MiB, above which a `received` event is refused.
    for _ in 0..65 {
        env.outbox()
            .append(Kind::Other, big_event_text)
            .await
            .unwrap();
    }
    let (hello_at, mut ws) = env.connected(60).await;
    for _ in 0..64 {
        let _ = got(&mut ws).await;
    }
    send(&mut ws, &verified(&env, "a")).await;
    send(&mut ws, &verified_job(&env, "b", 2)).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick");
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(env.log.warns("outbox-full"), 1);
    // C7: both jobs were recorded and handed over before the append was refused; the connection
    // stands, and the redelivery of the first is a duplicate, acknowledged though the outbox is
    // still full, with no event (the admission bound delays the ack, it no longer refuses a job).
    assert_eq!(env.intake.calls(), 2);
    assert!(
        env.intake.received.lock().unwrap().is_empty(),
        "a refused `received` append is not told to the intake"
    );
    send(&mut ws, &verified(&env, "a-again")).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    assert_eq!(env.counts(), (1, 0));
    assert_eq!(env.intake.calls(), 2, "not handed over again");
    assert_eq!(
        env.log.warns("outbox-full"),
        1,
        "no second append was tried"
    );
}

/// C14 (ADR-489): the same job delivered twice gets one `received` event and one intake call; both
/// deliveries are acknowledged.
#[tokio::test(start_paused = true)]
async fn outbox_c14_the_same_job_delivered_twice_gets_one_received_event_and_two_acks() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "first")).await;
    let _ = answer(&mut ws).await;
    assert_eq!(events(&mut ws, 1).await, [1]);
    send(&mut ws, &verified(&env, "second")).await;
    assert_eq!(
        answer(&mut ws).await.1,
        serde_json::json!({"type": "commandAck", "commandId": "second"})
    );
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no second event",
    );
    assert_eq!(env.counts(), (2, 0));
    assert_eq!(env.intake.calls(), 1);
}

/// C15: a refused command is answered and records nothing.
#[tokio::test(start_paused = true)]
async fn outbox_c15_a_refused_command_is_rejected_and_has_no_event() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(
        &mut ws,
        &signed_command(&env.fx, "bad", AGENT_ID, Tamper::ForeignKey).text,
    )
    .await;
    let (_, rejected) = answer(&mut ws).await;
    assert_eq!(rejected["type"], "commandRejected");
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    assert_eq!(env.counts(), (0, 1));
}

/// The `preconditionFailed` event the operator check records: the code, no detail.
fn operator_refusal_of(seq: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "agentEvent", "seq": seq, "kind": "jobState", "jobId": JOB_ID,
        "state": "preconditionFailed", "failureCode": "operatorNotAllowed"
    })
}

/// A command sealed for an operator who is not the owner.
fn foreign_operator(env: &Env, id: &str) -> String {
    signed_command(&env.fx, id, AGENT_ID, Tamper::OtherOperator).text
}

/// The next message, which must be the event text; returns it as JSON.
async fn event_json(ws: &mut Ws) -> serde_json::Value {
    let (_, message) = got(ws).await;
    let Got::Text(text) = message else {
        panic!("an event is next, got {message:?}");
    };
    AgentMessage::decode(&text).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// O1 (and O3 for `personalRemote`): an operator who is not the owner gets no intake and one
/// terminal event instead of `received`, and the command is acknowledged all the same.
async fn an_operator_who_is_not_the_owner_is_refused_by_event(preset: &'static str) {
    let mut env = Env::with(Opts {
        preset,
        ..Opts::default()
    });
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &foreign_operator(&env, "cmd-1")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(
        answered,
        serde_json::json!({"type": "commandAck", "commandId": "cmd-1"})
    );
    assert!(
        env.intake.taken.lock().unwrap().is_empty(),
        "nothing was taken"
    );
    assert_eq!(event_json(&mut ws).await, operator_refusal_of(1));
    send(&mut ws, &ack(1)).await;
    // Exactly one event: the next message is the heartbeat tick.
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no more events",
    );
    assert_eq!(env.counts(), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn operator_o1_a_personal_agent_refuses_another_operator_by_job_state_and_acks() {
    an_operator_who_is_not_the_owner_is_refused_by_event("personal").await;
}

#[tokio::test(start_paused = true)]
async fn operator_o3_a_personal_remote_agent_refuses_another_operator_by_job_state_and_acks() {
    an_operator_who_is_not_the_owner_is_refused_by_event("personalRemote").await;
}

/// O4: a shared agent has no agent-side operator check.
#[tokio::test(start_paused = true)]
async fn operator_o4_a_shared_agent_takes_another_operator() {
    let mut env = Env::with(Opts {
        preset: "shared",
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &foreign_operator(&env, "cmd-1")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    assert_eq!(event_json(&mut ws).await, received_of(1));
}

/// O6: a command for another agent with a wrong operator is answered as one for another agent
/// and records nothing.
#[tokio::test(start_paused = true)]
async fn operator_o6_a_command_for_another_agent_is_rejected_before_the_operator_is_read() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(
        &mut ws,
        &signed_command(&env.fx, "x", AGENT_ID, Tamper::OtherAgentAndOperator).text,
    )
    .await;
    let (_, rejected) = answer(&mut ws).await;
    assert_eq!(
        rejected,
        serde_json::json!({"type": "commandRejected", "commandId": "x", "reason": "notForThisAgent"})
    );
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    assert_eq!(env.counts(), (0, 1));
}

/// O7: a command that fails verification is rejected for that reason whatever operator it names,
/// and records nothing.
#[tokio::test(start_paused = true)]
async fn operator_o7_a_forged_command_is_rejected_for_its_signature_not_its_operator() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    for (tamper, reason) in [
        (Tamper::ForeignKey, "unknownKey"),
        (Tamper::ForeignKeyOtherOperator, "unknownKey"),
        (Tamper::FlipPayload, "badSignature"),
        (Tamper::FlipPayloadOtherOperator, "badSignature"),
    ] {
        send(
            &mut ws,
            &signed_command(&env.fx, "f", AGENT_ID, tamper).text,
        )
        .await;
        let (_, rejected) = answer(&mut ws).await;
        assert_eq!(rejected["type"], "commandRejected");
        assert_eq!(rejected["reason"], reason);
    }
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    assert!(env.intake.taken.lock().unwrap().is_empty());
    assert_eq!(env.counts(), (0, 4));
}

/// O8: a refusal whose append fails to write withholds the ack and closes with 1011, as a
/// `received` append does (C13).
#[tokio::test(start_paused = true)]
async fn operator_o8_a_failed_refusal_append_withholds_the_ack_and_closes_with_1011() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted write failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &foreign_operator(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    assert_eq!(env.log.warns("outbox-write"), 1);
    // The next connection reopens the outbox and the redelivered command is settled.
    fail.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &foreign_operator(&env, "a")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(event_json(&mut ws).await, operator_refusal_of(1));
}

/// O8: a full outbox refuses the refusal's event like a `received` one: the ack is withheld.
#[tokio::test(start_paused = true)]
async fn operator_o8_a_full_outbox_withholds_the_ack_of_a_refusal() {
    let mut env = Env::new();
    for _ in 0..65 {
        env.outbox()
            .append(Kind::Other, big_event_text)
            .await
            .unwrap();
    }
    let (hello_at, mut ws) = env.connected(60).await;
    for _ in 0..64 {
        let _ = got(&mut ws).await;
    }
    send(&mut ws, &foreign_operator(&env, "a")).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick");
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    assert_eq!(env.log.warns("outbox-full"), 1);
}

/// O8: a stop during the refusal's append ends as a stop, writes no ack and leaves a valid file
/// (as C16 does for `received`).
#[tokio::test(start_paused = true)]
async fn operator_o8_a_stop_during_the_refusal_append_ends_as_a_stop_and_writes_no_ack() {
    let hold = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let (probe_hold, probe_entered) = (Arc::clone(&hold), Arc::clone(&entered));
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_hold.load(Ordering::SeqCst) {
                probe_entered.store(true, Ordering::SeqCst);
                while probe_hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    hold.store(true, Ordering::SeqCst);
    send(&mut ws, &foreign_operator(&env, "a")).await;
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no ack");
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    env.outbox = None;
    hold.store(false, Ordering::SeqCst);
    let dir = env.fx.dir.path().join("outbox");
    let outbox = loop {
        match Outbox::open_in(&dir, AGENT_ID) {
            Err(crate::outbox::OutboxError::InUse) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => break other.unwrap(),
        }
    };
    assert_eq!(outbox.pending().count(), 1);
}

/// O8: a refusal that finds the outbox still poisoned closes with 1011 and writes no ack; once the
/// fault clears the redelivered command is refused and acknowledged.
#[tokio::test(start_paused = true)]
async fn operator_o8_a_poisoned_outbox_withholds_the_ack_of_a_refusal_with_1011() {
    let write_fails = Arc::new(AtomicBool::new(false));
    let open_fails = Arc::new(AtomicBool::new(false));
    let (write_flag, open_flag) = (Arc::clone(&write_fails), Arc::clone(&open_fails));
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            let failing = match step {
                crate::outbox::Step::BeforeWrite => write_flag.load(Ordering::SeqCst),
                crate::outbox::Step::AfterRename => open_flag.load(Ordering::SeqCst),
                _ => false,
            };
            if failing {
                return Err(io::Error::other("a scripted failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    write_fails.store(true, Ordering::SeqCst);
    open_fails.store(true, Ordering::SeqCst);
    send(&mut ws, &foreign_operator(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    // The reopen fails before this connection: the command finds the outbox poisoned.
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &foreign_operator(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    assert!(env.log.warns("outbox-poisoned") >= 1);
    write_fails.store(false, Ordering::SeqCst);
    open_fails.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &foreign_operator(&env, "a")).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(event_json(&mut ws).await, operator_refusal_of(1));
}

/// O9: the same refused command delivered twice gets two events and two acks.
#[tokio::test(start_paused = true)]
async fn operator_o9_the_same_refused_job_delivered_twice_gets_two_events_and_two_acks() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    for (k, id) in ["first", "second"].into_iter().enumerate() {
        send(&mut ws, &foreign_operator(&env, id)).await;
        let (_, answered) = answer(&mut ws).await;
        assert_eq!(answered["type"], "commandAck");
        assert_eq!(event_json(&mut ws).await, operator_refusal_of(k as u64 + 1));
    }
    assert_eq!(env.counts(), (2, 0));
}

/// O10: the first refusal per connection warns with the job ID and the code, the rest are debug,
/// the end of the connection counts them, and neither operator, owner nor a `commandId` is logged.
#[tokio::test(start_paused = true)]
async fn operator_o10_the_log_is_bounded_and_names_the_job_and_the_code_only() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    for k in 0..3 {
        send(&mut ws, &foreign_operator(&env, &format!("cmd-{k}"))).await;
        let _ = answer(&mut ws).await;
        let _ = event_json(&mut ws).await;
        send(&mut ws, &ack(k + 1)).await;
    }
    let warns = env.log.lines("WARN");
    let warns: Vec<_> = warns
        .iter()
        .filter(|line| line.contains("operator is not allowed"))
        .collect();
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains(JOB_ID) && warns[0].contains("operatorNotAllowed"));
    let debug = env
        .log
        .lines("DEBUG")
        .iter()
        .filter(|line| line.contains("operator is not allowed"))
        .count();
    assert_eq!(debug, 2);
    drop(ws);
    env.wait_phase(Phase::Waiting).await;
    let lines: Vec<String> = env
        .log
        .lines("INFO")
        .into_iter()
        .filter(|line| line.contains("refused on this connection"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("operator_not_allowed=3"), "{}", lines[0]);
    let text = env.log.text();
    for forbidden in ["cmd-", OWNER_ID, OTHER_OPERATOR, "VIN-UNDER-TEST"] {
        assert!(!text.contains(forbidden), "{forbidden} in the log");
    }
}

/// C16: a stop during the blocking append ends as a stop, writes no ack and leaves a valid file.
#[tokio::test(start_paused = true)]
async fn outbox_c16_a_stop_during_the_append_ends_as_a_stop_and_the_file_stays_valid() {
    let hold = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let (probe_hold, probe_entered) = (Arc::clone(&hold), Arc::clone(&entered));
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_hold.load(Ordering::SeqCst) {
                probe_entered.store(true, Ordering::SeqCst);
                while probe_hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    hold.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    env.handle.stop();
    // The Close comes while the append is still held: the stop did not wait for it. (A paused
    // clock does not advance while a blocking task runs, so the Close is read first.)
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no ack");
    assert_eq!(env.counts(), (0, 0));
    // The append finishes on its own and the file reads back with the event in it.
    env.outbox = None;
    hold.store(false, Ordering::SeqCst);
    let dir = env.fx.dir.path().join("outbox");
    let outbox = loop {
        match Outbox::open_in(&dir, AGENT_ID) {
            Err(crate::outbox::OutboxError::InUse) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => break other.unwrap(),
        }
    };
    assert_eq!(outbox.pending().count(), 1);
}

/// C17: events flowing do not keep a silent server's connection alive.
#[tokio::test(start_paused = true)]
async fn outbox_c17_events_flowing_do_not_defer_the_idle_close() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    let mut seen = 0;
    for at in [5, 15, 25] {
        until(hello_at + secs(at)).await;
        env.append("running").await;
        let (sent, seq, _) = event(&mut ws).await;
        seen += 1;
        assert_eq!(seq, seen);
        assert_after(hello_at, sent, at, "sent when appended");
        // The heartbeat between them comes on its tick.
        if at < 25 {
            let tick = heartbeat(&mut ws).await;
            assert_after(hello_at, tick, at + 5, "tick");
        }
    }
    let (at, code) = close_after_heartbeats(&mut ws, true).await;
    assert_eq!(code, Some(4003));
    assert_after(hello_at, at, 30, "three intervals of silence");
}

/// C18: a server that never acknowledges (today's) leaves the events to be sent again at every
/// connection, and commands are acknowledged all the same.
#[tokio::test(start_paused = true)]
async fn outbox_c18_a_server_that_never_acks_events_gets_them_again_and_commands_are_acked() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "one")).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    let first = texts(&mut ws, 1).await;
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(texts(&mut ws, 1).await, first, "sent again");
    send(&mut ws, &verified_job(&env, "two", 2)).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    assert_eq!(events(&mut ws, 1).await, [2]);
    assert_eq!(env.counts(), (2, 0));
}

/// Acknowledgements that follow a failed rewrite do not try it again during the pause, so the
/// owed rewrite is tried once per pause and not once per acknowledgement.
#[tokio::test(start_paused = true)]
async fn an_owed_rewrite_is_tried_once_per_pause() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let attempts = Arc::new(AtomicUsize::new(0));
    let probe_attempts = Arc::clone(&attempts);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeRename && probe_flag.load(Ordering::SeqCst) {
                probe_attempts.fetch_add(1, Ordering::SeqCst);
                return Err(io::Error::other("a scripted rename failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    for _ in 0..3 {
        env.append("running").await;
    }
    let (hello_at, mut ws) = env.connected(30).await;
    assert_eq!(events(&mut ws, 3).await, [1, 2, 3]);
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &ack(3)).await;
    until(hello_at + secs(1)).await;
    for _ in 0..4 {
        send(&mut ws, &ack(3)).await;
    }
    assert_after(hello_at, heartbeat(&mut ws).await, 30, "tick");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the others did not try it"
    );
    until(hello_at + secs(35)).await;
    send(&mut ws, &ack(3)).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "once the pause was over"
    );
    fail.store(false, Ordering::SeqCst);
    until(hello_at + secs(65)).await;
    send(&mut ws, &ack(3)).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 90, "tick");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    // The rewrite worked: a restart finds nothing pending.
    env.restart().await;
    let (_, mut ws) = env.connected(30).await;
    quiet(&mut ws, 5).await;
}

/// An acknowledgement taken during the pause after a failed rewrite moves the window at once,
/// also when it covers events this connection has not sent: the server only heartbeats, and
/// every event after the acknowledged one still comes.
#[tokio::test(start_paused = true)]
async fn an_acknowledgement_during_the_pause_moves_the_window() {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeRename && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted rename failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    for _ in 0..100 {
        env.outbox()
            .append(Kind::Other, big_event_text)
            .await
            .unwrap();
    }
    let (_, mut ws) = env.connected(30).await;
    for seq in 1..=64 {
        let (_, m) = got(&mut ws).await;
        let Got::Text(text) = m else { panic!("{m:?}") };
        assert!(text.contains(&format!(r#""seq":{seq}"#)), "{text}");
    }
    fail.store(true, Ordering::SeqCst);
    // Event 1 is over 64 KiB: the rewrite is due, fails and starts the pause.
    send(&mut ws, &ack(1)).await;
    let (_, m) = got(&mut ws).await;
    let Got::Text(text) = m else { panic!("{m:?}") };
    assert!(text.contains(r#""seq":65"#), "{text}");
    // During the pause, an acknowledgement past what was sent: 66 to 70 are skipped.
    send(&mut ws, &ack(70)).await;
    let mut seqs = Vec::new();
    let collect = async {
        while seqs.len() < 30 {
            send(&mut ws, r#"{"type":"heartbeat"}"#).await;
            loop {
                let (_, m) = got(&mut ws).await;
                match m {
                    Got::Text(text) if text.contains("agentEvent") => {
                        let start = text.find(r#""seq":"#).unwrap() + 6;
                        let digits: String = text[start..]
                            .chars()
                            .take_while(char::is_ascii_digit)
                            .collect();
                        seqs.push(digits.parse::<u64>().unwrap());
                        if seqs.len() == 30 {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    };
    // Without the fix the window stays shut and only heartbeats come.
    tokio::time::timeout(secs(300), collect)
        .await
        .expect("every event after the acknowledged one comes");
    assert_eq!(seqs, (71..=100).collect::<Vec<_>>());
}

// ---------------------------------------------------------------------------------------------
// R1: real loopback, real time

/// A key of the agent's kind, and the record that names it, in a fresh state directory.
fn real_fixture(port: u16) -> (Fixture, crate::identity::AgentKey, Arc<SigningKey>) {
    let signing = Arc::new(SigningKey::generate().unwrap());
    let agent = agent_key_for(&signing);
    let origin = format!("http://127.0.0.1:{port}");
    let fx = Fixture::with_origin(&origin);
    fx.write(&record_with(
        &agent.public_key(),
        &origin,
        &fx.instruction.public_key(),
    ));
    (fx, agent, signing)
}

async fn real_challenge(stream: &mut tokio::net::TcpStream) {
    let req = read_req(stream).await;
    assert!(req.is_post(CHALLENGE_PATH));
    json_reply(
        stream,
        200,
        &challenge_body(&shared_crypto::random_32().unwrap()),
    )
    .await;
}

async fn real_session(stream: &mut tokio::net::TcpStream, prover: &TestProver) -> String {
    let req = read_req(stream).await;
    assert!(req.is_post(SESSION_PATH));
    let token = token_text();
    let session = Session {
        json: req.json(),
        raw: req.body,
    };
    proved_reply(prover, stream, &session, 200, &token_body(&token)).await;
    token
}

#[tokio::test]
async fn r1_over_real_loopback_an_exchange_an_upgrade_a_heartbeat_and_a_stop() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (fx, agent, _) = real_fixture(port);
    let handle = fx
        .open()
        .unwrap()
        .start(
            &agent,
            Collaborators {
                intake: Arc::new(LogIntake),
                outbox: open_outbox(&fx, None),
                marks: open_marks(&fx, None),
                clock: Arc::new(crate::deadline::SystemClock),
                ledger: open_ledger(&fx, None),
                outcomes: open_outcomes(&fx),
                log_uploads: Arc::new(NoLogUploads),
                offline_kits: Arc::new(NoOfflineKits),
                capabilities: Reporter::fixed(None),
            },
        )
        .unwrap();
    tokio::time::timeout(secs(30), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        real_challenge(&mut stream).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let token = real_session(&mut stream, &fx.prover()).await;
        let (stream, _) = listener.accept().await.unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let mut ws = accept_ws(stream, Arc::clone(&seen), &fx.prover()).await;
        let bearer = format!("Bearer {token}");
        assert!(seen.lock().unwrap().header("authorization") == Some(bearer.as_str()));
        // A 5 s interval gives a 15 s idle deadline in real time: a stalled CI thread does not
        // trip it.
        ws.send(Message::Text(hello(5).into())).await.unwrap();
        // The agent holds no job and has appended nothing: its reconcile goes at once (ADR-520
        // item 3).
        let message = ws.next().await.unwrap().unwrap();
        assert_eq!(
            message,
            Message::Text(r#"{"type":"reconcile","heldJobs":[]}"#.into())
        );
        // One heartbeat from the agent after the interval, and one echo from here.
        let message = ws.next().await.unwrap().unwrap();
        assert_eq!(message, Message::Text(HEARTBEAT.into()));
        ws.send(Message::Text(HEARTBEAT.into())).await.unwrap();
        handle.stop();
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 1001);
                    break;
                }
                Message::Text(_) => {}
                other => panic!("unexpected: {other:?}"),
            }
        }
        let _ = ws.flush().await;
        handle.stopped().await;
    })
    .await
    .expect("the smoke test took too long");
    assert!(fx.locks_are_free());
}

#[tokio::test]
async fn r1_over_real_loopback_a_refused_connection_and_then_the_server_appears() {
    // A bound socket that does not listen yet: connects to it are refused, and the port stays
    // ours until `listen`.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket
        .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    let (fx, agent, _) = real_fixture(port);
    let handle = fx
        .open()
        .unwrap()
        .start(
            &agent,
            Collaborators {
                intake: Arc::new(LogIntake),
                outbox: open_outbox(&fx, None),
                marks: open_marks(&fx, None),
                clock: Arc::new(crate::deadline::SystemClock),
                ledger: open_ledger(&fx, None),
                outcomes: open_outcomes(&fx),
                log_uploads: Arc::new(NoLogUploads),
                offline_kits: Arc::new(NoOfflineKits),
                capabilities: Reporter::fixed(None),
            },
        )
        .unwrap();
    tokio::time::timeout(secs(30), async {
        // The first attempt is refused: the loop waits.
        let mut status = handle.status();
        status
            .wait_for(|s| s.phase == Phase::Waiting)
            .await
            .unwrap();
        // The server appears; the retry reaches it.
        let listener = socket.listen(16).unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        real_challenge(&mut stream).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = real_session(&mut stream, &fx.prover()).await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_ws(stream, Arc::new(Mutex::new(Seen::default())), &fx.prover()).await;
        ws.send(Message::Text(hello(20).into())).await.unwrap();
        status
            .wait_for(|s| s.phase == Phase::Connected)
            .await
            .unwrap();
        handle.stop();
        handle.stopped().await;
    })
    .await
    .expect("the smoke test took too long");
}

// ---------------------------------------------------------------------------------------------
// The start deadline and the highest issue time (design 5.3, ADR-486; the row's letter and number
// of the case table begin each name). The device clock starts at `DEVICE_NOW`; the fixtures sign
// an issue time of 1000 and a deadline of 2000 unless a test says otherwise.

/// A command sealed for the owner, with the instruction's issue time and start deadline.
fn timed(env: &Env, id: &str, issued_at: u64, deadline: u64) -> String {
    signed_command_at(&env.fx, id, AGENT_ID, Tamper::None, (issued_at, deadline)).text
}

/// [`timed`] for the job [`job_n`]`(n)`: a test that delivers several accepted commands names a
/// job for each, since a job ID the ledger holds is a duplicate (ADR-489).
fn timed_n(env: &Env, id: &str, n: u32, issued_at: u64, deadline: u64) -> String {
    signed_job_at(
        &env.fx,
        id,
        (&job_n(n), GENERATION),
        AGENT_ID,
        Tamper::None,
        (issued_at, deadline),
    )
    .text
}

/// [`timed`] for an operator who is not the owner.
fn timed_foreign(env: &Env, id: &str, issued_at: u64, deadline: u64) -> String {
    signed_command_at(
        &env.fx,
        id,
        AGENT_ID,
        Tamper::OtherOperator,
        (issued_at, deadline),
    )
    .text
}

/// The `expired` event: no failure code and no detail.
fn expired_of(seq: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "agentEvent", "seq": seq, "kind": "jobState", "jobId": JOB_ID, "state": "expired"
    })
}

/// [`expired_of`] for the job [`job_n`]`(n)`.
fn expired_of_n(seq: u64, n: u32) -> serde_json::Value {
    serde_json::json!({
        "type": "agentEvent", "seq": seq, "kind": "jobState", "jobId": job_n(n), "state": "expired"
    })
}

/// The value in the mark file, when there is a file.
fn mark_in_file(env: &Env) -> Option<u64> {
    let path = env
        .fx
        .registration_dir()
        .join(format!("{AGENT_ID}.issue-mark.v1.json"));
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["agent_id"], AGENT_ID);
    Some(value["highest_issued_at"].as_u64().unwrap())
}

/// A mark probe that counts the writes that begin and fails at `fail_at` while `failing` is set.
fn mark_probe(
    writes: &Arc<AtomicUsize>,
    failing: &Arc<AtomicBool>,
    fail_at: crate::outbox::Step,
) -> Probe {
    let (writes, failing) = (Arc::clone(writes), Arc::clone(failing));
    Box::new(move |step| {
        if step == crate::outbox::Step::BeforeWrite {
            writes.fetch_add(1, Ordering::SeqCst);
        }
        if step == fail_at && failing.load(Ordering::SeqCst) {
            return Err(io::Error::other("a scripted mark failure"));
        }
        Ok(())
    })
}

/// An environment whose mark writes are counted.
fn counting_env() -> (Env, Arc<AtomicUsize>) {
    let writes = Arc::new(AtomicUsize::new(0));
    let env = Env::with(Opts {
        mark_probe: Some(mark_probe(
            &writes,
            &Arc::new(AtomicBool::new(false)),
            crate::outbox::Step::BeforeWrite,
        )),
        ..Opts::default()
    });
    (env, writes)
}

/// The answer to a command, which must be `commandAck`, then the event the command recorded,
/// which is acknowledged. Returns the event.
async fn settled(ws: &mut Ws) -> serde_json::Value {
    let (_, answered) = answer(ws).await;
    assert_eq!(answered["type"], "commandAck", "{answered}");
    let event = event_json(ws).await;
    send(ws, &ack(event["seq"].as_u64().unwrap())).await;
    event
}

/// [`settled`] on a new connection of a session that was restarted: events an earlier connection
/// sent without an acknowledgement come again first, and are skipped.
async fn settled_after_restart(ws: &mut Ws) -> serde_json::Value {
    loop {
        let (_, message) = got(ws).await;
        let Got::Text(text) = message else {
            panic!("a message is next, got {message:?}");
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        if value["type"] == "commandAck" {
            break;
        }
        assert_eq!(value["type"], "agentEvent", "{value}");
    }
    let event = event_json(ws).await;
    send(ws, &ack(event["seq"].as_u64().unwrap())).await;
    event
}

// T1, T3, T8
#[tokio::test(start_paused = true)]
async fn deadline_t1_t3_a_deadline_after_the_clock_and_the_mark_is_accepted_and_the_mark_is_synced_first()
 {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    // The issue time is after the device clock: no skew rule, the mark rises to it (T8).
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(
        mark_in_file(&env),
        Some(1_000),
        "synced before the answer was read"
    );
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    assert_eq!(event_json(&mut ws).await, received_of(1));
    // T3: one second before the deadline.
    env.clock.set(1_999);
    send(&mut ws, &timed_n(&env, "b", 2, 1_000, 2_000)).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(event_json(&mut ws).await, received_of_n(2, 2));
    assert_eq!(env.intake.taken.lock().unwrap().len(), 2);
    assert_eq!(env.counts(), (2, 0));
}

// T2, T4, D6
#[tokio::test(start_paused = true)]
async fn deadline_t2_t4_a_deadline_at_or_before_the_device_clock_is_expired_and_acknowledged() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    for (k, now) in [2_000, 2_500].into_iter().enumerate() {
        env.clock.set(now);
        send(&mut ws, &timed(&env, &format!("c{k}"), 1_000, 2_000)).await;
        let (_, answered) = answer(&mut ws).await;
        assert_eq!(answered["type"], "commandAck", "now {now}");
        assert_eq!(event_json(&mut ws).await, expired_of(k as u64 + 1));
    }
    assert!(
        env.intake.taken.lock().unwrap().is_empty(),
        "nothing was taken"
    );
    // The status counts an expired job as acknowledged, not as rejected (D6).
    assert_eq!(env.counts(), (2, 0));
    // The clock decided, not the mark: no warning about the clock being behind.
    assert_eq!(env.log.warns("highest issue time"), 0);
}

// T5, T13 (the mark's warning)
#[tokio::test(start_paused = true)]
async fn deadline_t5_a_mark_past_the_deadline_expires_the_job_though_the_clock_is_behind() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 3_000, 5_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    // The device clock still reads 500: only the mark (3000) is past this deadline.
    // The expired job is not recorded, so its redelivery is judged again.
    for (k, id) in ["b", "c"].into_iter().enumerate() {
        send(&mut ws, &timed_n(&env, id, 2, 1_000, 2_500)).await;
        assert_eq!(settled(&mut ws).await, expired_of_n(k as u64 + 2, 2));
    }
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
    // One warning for the connection, not one per expiry.
    assert_eq!(env.log.warns("highest issue time"), 1);
    assert_eq!(env.counts(), (3, 0));
}

// T6, T7, T10, T11
#[tokio::test(start_paused = true)]
async fn deadline_t6_t7_t10_t11_the_later_of_clock_and_mark_decides_and_a_lower_issue_time_writes_nothing()
 {
    let (mut env, writes) = counting_env();
    let (_, mut ws) = env.connected(60).await;
    // T6: the mark (1500) is after the clock (500) and before the deadline.
    send(&mut ws, &timed(&env, "a", 1_500, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    send(&mut ws, &timed_n(&env, "b", 2, 2_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(2, 2));
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    // T7 and T11: the mark equals the deadline, and this instruction's issue time is lower.
    send(&mut ws, &timed_n(&env, "c", 3, 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, expired_of_n(3, 3));
    // T10: a lower issue time with a later deadline is accepted; the mark is not lowered and
    // nothing is written (it is not a replay check).
    send(&mut ws, &timed_n(&env, "d", 4, 1_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(4, 4));
    assert_eq!(mark_in_file(&env), Some(2_000));
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "no write for a lower issue time"
    );
    assert_eq!(env.marks.as_ref().unwrap().highest(), 2_000);
}

// T9
#[tokio::test(start_paused = true)]
async fn deadline_t9_an_issue_time_at_or_after_the_deadline_is_expired_not_malformed() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    for (k, (issued, deadline)) in [(2_000, 2_000), (3_000, 2_000)].into_iter().enumerate() {
        send(&mut ws, &timed(&env, "a", issued, deadline)).await;
        assert_eq!(settled(&mut ws).await, expired_of(k as u64 + 1));
    }
    assert_eq!(
        mark_in_file(&env),
        Some(3_000),
        "the mark rose to the issue time"
    );
    assert_eq!(env.counts(), (2, 0));
}

// T13, R1, R2
#[tokio::test(start_paused = true)]
async fn deadline_t13_r1_r2_a_far_future_mark_is_taken_as_is_and_survives_a_restart() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", u64::MAX, 2_000)).await;
    assert_eq!(settled(&mut ws).await, expired_of(1));
    assert_eq!(mark_in_file(&env), Some(u64::MAX), "no cap");
    // Every later instruction expires until the agent is registered again.
    send(&mut ws, &timed(&env, "b", 1_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, expired_of(2));
    assert_eq!(env.log.warns("highest issue time"), 1, "one per connection");
    // R1 and R2: a restart reads the file, so the clock (still 500, as after a reset to 1970)
    // does not bring the instruction back.
    env.restart().await;
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "c", 1_000, 9_000)).await;
    assert_eq!(settled_after_restart(&mut ws).await, expired_of(3));
    assert!(env.intake.taken.lock().unwrap().is_empty());
    assert_eq!(env.marks.as_ref().unwrap().highest(), u64::MAX);
}

// R1, R2
#[tokio::test(start_paused = true)]
async fn deadline_r1_r2_a_restart_keeps_the_mark_and_a_clock_reset_does_not_revive_a_stale_job() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 3_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    env.restart().await;
    let (_, mut ws) = env.connected(60).await;
    // The device clock reads 500 (as after a reset to 1970); the mark in the file is 3000.
    send(&mut ws, &timed_n(&env, "b", 2, 1_000, 2_500)).await;
    assert_eq!(settled_after_restart(&mut ws).await, expired_of_n(2, 2));
    // A deadline after the mark and the clock is accepted (R2's residual: a stale deadline
    // beyond the mark passes).
    send(&mut ws, &timed_n(&env, "c", 3, 1_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(3, 3));
    assert_eq!(env.marks.as_ref().unwrap().highest(), 3_000);
    assert_eq!(mark_in_file(&env), Some(3_000));
}

// T14
#[tokio::test(start_paused = true)]
async fn deadline_t14_the_clock_is_read_once_per_judged_command_and_never_for_a_refused_one() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    assert_eq!(env.clock.reads(), 1, "accepted");
    env.clock.set(2_500);
    send(&mut ws, &timed_n(&env, "b", 2, 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, expired_of_n(2, 2));
    assert_eq!(env.clock.reads(), 2, "expired");
    // An operator who is not allowed: refused before the clock is read, though also expired.
    send(&mut ws, &timed_foreign(&env, "c", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, operator_refusal_of(3));
    assert_eq!(env.clock.reads(), 2, "operator-refused");
    send(
        &mut ws,
        &signed_command(&env.fx, "d", AGENT_ID, Tamper::ForeignKey).text,
    )
    .await;
    let (_, rejected) = answer(&mut ws).await;
    assert_eq!(rejected["type"], "commandRejected");
    assert_eq!(env.clock.reads(), 2, "rejected");
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
}

// V1, V2, V7
#[tokio::test(start_paused = true)]
async fn deadline_v1_v2_v7_a_command_that_fails_verification_leaves_the_mark_and_the_clock_alone() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    let far = (u64::MAX, 2_000);
    for tamper in [
        Tamper::ForeignKey,
        Tamper::FlipPayload,
        Tamper::Format,
        Tamper::Truncate,
        Tamper::OtherAgent,
    ] {
        send(
            &mut ws,
            &signed_command_at(&env.fx, "f", AGENT_ID, tamper, far).text,
        )
        .await;
        let (_, rejected) = answer(&mut ws).await;
        assert_eq!(rejected["type"], "commandRejected");
    }
    // A missing signedJob and one that is not base64 (V7).
    send(&mut ws, r#"{"type":"jobCommand","commandId":"m"}"#).await;
    assert_eq!(answer(&mut ws).await.1["reason"], "malformed");
    send(
        &mut ws,
        r#"{"type":"jobCommand","commandId":"n","signedJob":"!!"}"#,
    )
    .await;
    assert_eq!(answer(&mut ws).await.1["reason"], "malformed");
    assert_eq!(env.clock.reads(), 0, "nothing was judged");
    assert_eq!(env.marks.as_ref().unwrap().highest(), 0);
    assert_eq!(mark_in_file(&env), None, "nothing was written");
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    // The forged issue time did not poison the mark: a genuine command is accepted.
    send(&mut ws, &timed(&env, "ok", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    assert_eq!(
        mark_in_file(&env),
        Some(1_000),
        "only the genuine command wrote"
    );
    assert_eq!(env.counts(), (1, 7));
}

// V3, V4
#[tokio::test(start_paused = true)]
async fn deadline_v3_v4_an_operator_refusal_raises_and_syncs_the_mark_and_is_never_expired() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed_foreign(&env, "a", 1_200, 2_000)).await;
    let (_, answered) = answer(&mut ws).await;
    assert_eq!(answered["type"], "commandAck");
    assert_eq!(mark_in_file(&env), Some(1_200), "synced before the ack");
    assert_eq!(event_json(&mut ws).await, operator_refusal_of(1));
    // Also past its deadline: still the operator refusal, and the mark rises again.
    env.clock.set(2_500);
    send(&mut ws, &timed_foreign(&env, "b", 1_300, 2_000)).await;
    assert_eq!(settled(&mut ws).await, operator_refusal_of(2));
    assert_eq!(mark_in_file(&env), Some(1_300));
    assert!(env.intake.taken.lock().unwrap().is_empty());
}

// V5
#[tokio::test(start_paused = true)]
async fn deadline_v5_a_shared_agent_applies_the_time_rules_alone() {
    let mut env = Env::with(Opts {
        preset: "shared",
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed_foreign(&env, "a", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    env.clock.set(2_500);
    send(
        &mut ws,
        &signed_job_at(
            &env.fx,
            "b",
            (&job_n(2), GENERATION),
            AGENT_ID,
            Tamper::OtherOperator,
            (1_000, 2_000),
        )
        .text,
    )
    .await;
    assert_eq!(settled(&mut ws).await, expired_of_n(2, 2));
    assert_eq!(env.intake.taken.lock().unwrap().len(), 1);
}

// D1
#[tokio::test(start_paused = true)]
async fn deadline_d1_an_expired_command_delivered_twice_gets_two_events_and_one_file_write() {
    let (mut env, writes) = counting_env();
    env.clock.set(2_500);
    let (_, mut ws) = env.connected(60).await;
    for (k, id) in ["first", "second"].into_iter().enumerate() {
        send(&mut ws, &timed(&env, id, 1_000, 2_000)).await;
        assert_eq!(settled(&mut ws).await, expired_of(k as u64 + 1));
    }
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(mark_in_file(&env), Some(1_000));
    assert_eq!(env.counts(), (2, 0));
}

// D3, inverted by ADR-489: the duplicate check comes before the deadline check, so a job the agent
// recorded is never reported as expired by its own redelivery.
#[tokio::test(start_paused = true)]
async fn deadline_d3_a_redelivery_of_a_recorded_job_after_the_deadline_or_the_mark_is_a_duplicate()
{
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "first", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    let reads = env.clock.reads();
    // The ack was lost; the clock has since reached the deadline. The redelivery is acknowledged
    // and is neither `expired` nor handed over again, and the clock is not read.
    env.clock.set(2_000);
    send(&mut ws, &timed(&env, "again", 1_000, 2_000)).await;
    assert_eq!(
        answer(&mut ws).await.1,
        serde_json::json!({"type": "commandAck", "commandId": "again"})
    );
    // Or the mark has passed it: the clock is back, a later instruction raised the mark.
    env.clock.set(500);
    send(&mut ws, &timed_n(&env, "other", 2, 3_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(2, 2));
    send(&mut ws, &timed(&env, "third", 1_000, 2_000)).await;
    assert_eq!(answer(&mut ws).await.1["type"], "commandAck");
    assert_eq!(
        env.intake.taken.lock().unwrap().len(),
        2,
        "the duplicates were not handed over"
    );
    assert_eq!(
        env.clock.reads(),
        reads + 1,
        "only the new job read the clock"
    );
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no `expired` event",
    );
    assert_eq!(env.counts(), (4, 0));
}

// D5
#[tokio::test(start_paused = true)]
async fn deadline_d5_the_log_names_the_job_once_and_counts_the_rest() {
    let mut env = Env::new();
    env.clock.set(2_500);
    let (_, mut ws) = env.connected(60).await;
    for k in 0..3 {
        send(&mut ws, &timed(&env, &format!("cmd-{k}"), 1_000, 2_000)).await;
        let _ = settled(&mut ws).await;
    }
    let warns: Vec<_> = env
        .log
        .lines("WARN")
        .into_iter()
        .filter(|line| line.contains("start deadline has passed"))
        .collect();
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains(JOB_ID) && warns[0].contains("expired"));
    let debug = env
        .log
        .lines("DEBUG")
        .iter()
        .filter(|line| line.contains("start deadline has passed"))
        .count();
    assert_eq!(debug, 2);
    drop(ws);
    env.wait_phase(Phase::Waiting).await;
    let lines: Vec<String> = env
        .log
        .lines("INFO")
        .into_iter()
        .filter(|line| line.contains("refused on this connection"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("expired=3"), "{}", lines[0]);
    let text = env.log.text();
    for forbidden in [
        "cmd-",
        OWNER_ID,
        "VIN-UNDER-TEST",
        "start_deadline",
        "issued_at",
        "2500",
        "2000",
    ] {
        assert!(!text.contains(forbidden), "the log holds {forbidden}");
    }
}

// X1, X4
#[tokio::test(start_paused = true)]
async fn deadline_x1_x4_a_full_outbox_withholds_the_ack_of_an_expired_job_and_the_redelivery_writes_no_mark()
 {
    let (mut env, writes) = counting_env();
    env.clock.set(2_500);
    for _ in 0..65 {
        env.outbox()
            .append(Kind::Other, big_event_text)
            .await
            .unwrap();
    }
    let (hello_at, mut ws) = env.connected(60).await;
    for _ in 0..64 {
        let _ = got(&mut ws).await;
    }
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    send(&mut ws, &timed(&env, "b", 1_000, 2_000)).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no answer");
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(env.log.warns("outbox-full"), 1);
    assert_eq!(mark_in_file(&env), Some(1_000), "synced before the append");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

// X2, X4, F11
#[tokio::test(start_paused = true)]
async fn deadline_x2_f11_a_failed_expiry_append_closes_with_1011_and_the_redelivery_is_expired_without_a_write()
 {
    let fail = Arc::new(AtomicBool::new(false));
    let probe_flag = Arc::clone(&fail);
    let writes = Arc::new(AtomicUsize::new(0));
    let mut env = Env::with(Opts {
        probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_flag.load(Ordering::SeqCst) {
                return Err(io::Error::other("a scripted write failure"));
            }
            Ok(())
        })),
        mark_probe: Some(mark_probe(
            &writes,
            &Arc::new(AtomicBool::new(false)),
            crate::outbox::Step::BeforeWrite,
        )),
        ..Opts::default()
    });
    env.clock.set(2_500);
    let (_, mut ws) = env.connected(60).await;
    fail.store(true, Ordering::SeqCst);
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(mark_in_file(&env), Some(1_000), "synced before the append");
    fail.store(false, Ordering::SeqCst);
    // A restart after the mark was synced and before the event was recorded (F11).
    // The new store's writes are counted by the same counter.
    env.restart_with_mark_probe(Some(mark_probe(
        &writes,
        &Arc::new(AtomicBool::new(false)),
        crate::outbox::Step::BeforeWrite,
    )))
    .await;
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    assert_eq!(settled_after_restart(&mut ws).await, expired_of(1));
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "the redelivery wrote no mark"
    );
    assert!(env.intake.taken.lock().unwrap().is_empty());
}

// F12
#[tokio::test(start_paused = true)]
async fn deadline_f12_a_crash_after_the_append_before_the_ack_gives_a_second_event_and_no_mark_write()
 {
    let writes = Arc::new(AtomicUsize::new(0));
    let mut env = Env::with(Opts {
        mark_probe: Some(mark_probe(
            &writes,
            &Arc::new(AtomicBool::new(false)),
            crate::outbox::Step::BeforeWrite,
        )),
        ..Opts::default()
    });
    env.clock.set(2_500);
    let (_, mut ws) = env.connected(60).await;
    // The append succeeds and the answer's write fails: the ack is lost.
    env.dial.flags.fail_write.store(true, Ordering::SeqCst);
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    env.wait_phase(Phase::Waiting).await;
    env.dial.flags.fail_write.store(false, Ordering::SeqCst);
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    env.restart_with_mark_probe(Some(mark_probe(
        &writes,
        &Arc::new(AtomicBool::new(false)),
        crate::outbox::Step::BeforeWrite,
    )))
    .await;
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    assert_eq!(settled_after_restart(&mut ws).await, expired_of(2));
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "no mark write after the restart"
    );
}

// F8, F9, X5: a mark that cannot be written withholds everything the command leads to.
async fn a_mark_that_cannot_be_written_withholds_the_command(
    step: crate::outbox::Step,
    kind: &str,
) {
    let writes = Arc::new(AtomicUsize::new(0));
    let failing = Arc::new(AtomicBool::new(true));
    let mut env = Env::with(Opts {
        mark_probe: Some(mark_probe(&writes, &failing, step)),
        preset: "personal",
        ..Opts::default()
    });
    if kind == "expired" {
        env.clock.set(2_500);
    }
    let command = |env: &Env, id: &str| match kind {
        "refused" => timed_foreign(env, id, 1_000, 2_000),
        _ => timed(env, id, 1_000, 2_000),
    };
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &command(&env, "a")).await;
    // No ack: the close is the next thing the agent writes.
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0), "{step:?} {kind}");
    assert!(
        env.intake.taken.lock().unwrap().is_empty(),
        "{step:?} {kind}"
    );
    assert_eq!(env.log.warns("mark-write"), 1, "{step:?} {kind}");
    assert!(!env.log.contains("commandId"));
    // The mark in memory stays raised; the next verified command writes again, though its issue
    // time is not above it.
    failing.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(env.marks.as_ref().unwrap().highest(), 1_000);
    send(&mut ws, &command(&env, "a")).await;
    let event = settled(&mut ws).await;
    let want = match kind {
        "refused" => operator_refusal_of(1),
        "expired" => expired_of(1),
        _ => received_of(1),
    };
    assert_eq!(
        event, want,
        "{step:?} {kind}: no event came from the failed delivery"
    );
    assert_eq!(
        env.intake.taken.lock().unwrap().len(),
        usize::from(kind == "accepted"),
        "{step:?} {kind}"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 2, "{step:?} {kind}");
    assert_eq!(mark_in_file(&env), Some(1_000), "{step:?} {kind}");
    assert_eq!(env.counts(), (1, 0));
    let _ = hello_at;
}

#[tokio::test(start_paused = true)]
async fn deadline_f8_f9_a_mark_that_cannot_be_written_withholds_the_ack_the_intake_and_the_event() {
    use crate::outbox::Step;
    for step in [
        Step::BeforeWrite,
        Step::AfterWrite,
        Step::AfterSync,
        Step::BeforeRename,
        Step::AfterRename,
    ] {
        a_mark_that_cannot_be_written_withholds_the_command(step, "accepted").await;
    }
    a_mark_that_cannot_be_written_withholds_the_command(Step::BeforeRename, "refused").await;
    a_mark_that_cannot_be_written_withholds_the_command(Step::BeforeRename, "expired").await;
}

// F8, R3
#[tokio::test(start_paused = true)]
async fn deadline_r3_a_restart_after_a_failed_mark_write_writes_it_again_on_the_redelivery() {
    let writes = Arc::new(AtomicUsize::new(0));
    let failing = Arc::new(AtomicBool::new(true));
    let mut env = Env::with(Opts {
        mark_probe: Some(mark_probe(
            &writes,
            &failing,
            crate::outbox::Step::BeforeRename,
        )),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(
        mark_in_file(&env),
        None,
        "the file still holds the old value"
    );
    env.restart().await;
    assert_eq!(
        env.marks.as_ref().unwrap().highest(),
        0,
        "the memory is gone"
    );
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    assert_eq!(settled_after_restart(&mut ws).await, received_of(1));
    assert_eq!(mark_in_file(&env), Some(1_000));
}

// F10, F16
#[tokio::test(start_paused = true)]
async fn deadline_f10_f16_a_stop_during_the_mark_write_ends_as_a_stop_and_the_store_stays_locked_until_it_ends()
 {
    let hold = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let (probe_hold, probe_entered) = (Arc::clone(&hold), Arc::clone(&entered));
    let mut env = Env::with(Opts {
        mark_probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_hold.load(Ordering::SeqCst) {
                probe_entered.store(true, Ordering::SeqCst);
                while probe_hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    hold.store(true, Ordering::SeqCst);
    send(&mut ws, &timed(&env, "a", 1_000, 2_000)).await;
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no ack");
    assert_eq!(env.counts(), (0, 0));
    assert!(env.intake.taken.lock().unwrap().is_empty(), "no intake");
    // The write is still running: the store is in use until it ends (F16).
    env.marks = None;
    assert!(matches!(
        IssueMark::open_in(&env.fx.registration_dir(), AGENT_ID),
        Err(crate::deadline::MarkError::InUse)
    ));
    hold.store(false, Ordering::SeqCst);
    let marks = loop {
        match IssueMark::open_in(&env.fx.registration_dir(), AGENT_ID) {
            Err(crate::deadline::MarkError::InUse) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => break other.unwrap(),
        }
    };
    // Whether the old or the new file is there, it is valid.
    assert!(matches!(marks.highest(), 0 | 1_000));
}

// ---------------------------------------------------------------------------------------------
// The received-jobs ledger (ADR-489; the row's letter and number begin each test's name)

/// The ledger file of the fixture's agent.
fn ledger_path(env: &Env) -> PathBuf {
    env.fx
        .registration_dir()
        .join(format!("{AGENT_ID}.received-jobs.v1"))
}

/// The answer to a command, which must be `commandAck` for `id` with nothing else behind it.
async fn acked(ws: &mut Ws, id: &str) {
    assert_eq!(
        answer(ws).await.1,
        serde_json::json!({"type": "commandAck", "commandId": id})
    );
}

/// A ledger probe that fails at `step` while the flag is set, and counts the writes that begin.
fn ledger_probe(failing: &Arc<AtomicBool>, step: crate::outbox::Step) -> Probe {
    mark_probe(&Arc::new(AtomicUsize::new(0)), failing, step)
}

// B1, B3, B9, F1, F4
#[tokio::test(start_paused = true)]
async fn ledger_b1_b3_b9_a_new_job_is_recorded_and_its_redelivery_is_acknowledged_and_nothing_else()
{
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    let first = signed_job(&env.fx, "first", JOB_ID, GENERATION);
    send(&mut ws, &first.text).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    assert_eq!(env.clock.reads(), 1, "B1 reads the clock once");
    let file = std::fs::read(ledger_path(&env)).unwrap();
    assert!(
        file.windows(first.envelope.len())
            .any(|window| window == first.envelope),
        "the envelope is in the ledger byte for byte"
    );
    // B3, same connection: acknowledged, nothing handed over, the clock not read.
    send(
        &mut ws,
        &signed_job(&env.fx, "second", JOB_ID, GENERATION).text,
    )
    .await;
    acked(&mut ws, "second").await;
    assert_eq!(env.clock.reads(), 1, "an ignored command reads no clock");
    assert_eq!(env.counts(), (2, 0));
    // B9, B3 after a restart: the index is read back from the file.
    env.restart().await;
    let (hello_at, mut ws) = env.connected(60).await;
    send(
        &mut ws,
        &signed_job(&env.fx, "third", JOB_ID, GENERATION).text,
    )
    .await;
    acked(&mut ws, "third").await;
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    assert_eq!(env.counts(), (1, 0));
    assert_eq!(env.intake.calls(), 1, "handed over once in all");
    assert_eq!(env.clock.reads(), 1);
}

// B4, B5, B6, F1, F2, F3
#[tokio::test(start_paused = true)]
async fn ledger_b4_b5_b6_a_recorded_job_is_ignored_past_its_deadline_with_other_bytes_or_an_earlier_generation()
 {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "first", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    let before = std::fs::read(ledger_path(&env)).unwrap();
    env.clock.set(2_500);
    // B4: the same instruction after its deadline is never `expired`.
    send(&mut ws, &timed(&env, "dup-1", 1_000, 2_000)).await;
    acked(&mut ws, "dup-1").await;
    // B5: the same job and generation with other verified bytes; the first envelope stays.
    let other = signed_job_at(
        &env.fx,
        "dup-2",
        (JOB_ID, GENERATION),
        AGENT_ID,
        Tamper::None,
        (1_100, 9_000),
    );
    send(&mut ws, &other.text).await;
    acked(&mut ws, "dup-2").await;
    // B6: an earlier generation, twice: a warning the first time on the connection.
    for id in ["old-1", "old-2"] {
        send(&mut ws, &signed_job(&env.fx, id, JOB_ID, 3).text).await;
        acked(&mut ws, id).await;
    }
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no event came",
    );
    assert_eq!(env.intake.calls(), 1);
    assert_eq!(
        std::fs::read(ledger_path(&env)).unwrap(),
        before,
        "no write"
    );
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    assert_eq!(env.counts(), (5, 0));
    let debug = |word: &str| {
        env.log
            .lines("DEBUG")
            .iter()
            .filter(|line| line.contains(word))
            .count()
    };
    assert_eq!(
        debug("the job is already recorded"),
        2,
        "one entry per duplicate"
    );
    for line in env.log.lines("DEBUG") {
        if line.contains("the job is already recorded") {
            assert!(
                line.contains(&format!("job_id={JOB_ID}")) && line.contains("generation=7"),
                "{line}"
            );
        }
    }
    assert_eq!(env.log.warns("later generation"), 1);
    assert_eq!(debug("later generation"), 1);
    drop(ws);
    env.wait_phase(Phase::Waiting).await;
    let lines: Vec<String> = env
        .log
        .lines("INFO")
        .into_iter()
        .filter(|line| line.contains("refused on this connection"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("duplicate=2"), "{}", lines[0]);
    assert!(lines[0].contains("earlier_generation=2"), "{}", lines[0]);
    // F3: the job and the generation, and nothing else of the instruction.
    let text = env.log.text();
    assert!(text.contains(JOB_ID) && text.contains("generation=3"));
    for forbidden in [
        "first",
        "dup-",
        "old-",
        OWNER_ID,
        OTHER_OPERATOR,
        "VIN-UNDER-TEST",
    ] {
        assert!(!text.contains(forbidden), "{forbidden} in the log");
    }
}

// B7, B8
#[tokio::test(start_paused = true)]
async fn ledger_b7_b8_a_higher_generation_is_new_unless_it_is_past_its_deadline() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &signed_job(&env.fx, "g7", JOB_ID, 7).text).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    // B7: a later generation with its deadline open is a second record, handed over again.
    send(&mut ws, &signed_job(&env.fx, "g8", JOB_ID, 8).text).await;
    assert_eq!(settled(&mut ws).await, received_of(2));
    assert_eq!(env.intake.calls(), 2);
    assert_eq!(env.ledger.as_ref().unwrap().highest(JOB_ID), Some(8));
    // B8: a later generation past its deadline is `expired` and not recorded.
    env.clock.set(2_500);
    send(&mut ws, &signed_job(&env.fx, "g9", JOB_ID, 9).text).await;
    assert_eq!(settled(&mut ws).await, expired_of(3));
    assert_eq!(env.ledger.as_ref().unwrap().highest(JOB_ID), Some(8));
    // ... which a redelivery with the deadline open then shows: it is still new.
    env.clock.set(500);
    send(&mut ws, &signed_job(&env.fx, "g9-again", JOB_ID, 9).text).await;
    assert_eq!(settled(&mut ws).await, received_of(4));
    assert_eq!(env.ledger.as_ref().unwrap().highest(JOB_ID), Some(9));
    // Both records are in the file: a restart reads the highest.
    env.restart().await;
    assert_eq!(env.ledger.as_ref().unwrap().highest(JOB_ID), Some(9));
    assert_eq!(env.ledger.as_ref().unwrap().jobs(), 1);
}

// A2, A3, A4
#[tokio::test(start_paused = true)]
async fn ledger_a2_a3_a4_a_forged_command_is_rejected_and_leaves_the_ledger_and_the_real_job_alone()
{
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &signed_job(&env.fx, "real", JOB_ID, 1).text).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    let reads = env.clock.reads();
    let before = std::fs::read(ledger_path(&env)).unwrap();
    // A3: the recorded job's ID with a higher generation, forged three ways.
    let other_job = job_n(2);
    for (k, tamper) in [Tamper::ForeignKey, Tamper::FlipPayload, Tamper::OtherAgent]
        .into_iter()
        .enumerate()
    {
        for (job, generation) in [(JOB_ID, 5), (other_job.as_str(), 9)] {
            let id = format!("forged-{k}-{generation}");
            let forged = signed_job_at(
                &env.fx,
                &id,
                (job, generation),
                AGENT_ID,
                tamper,
                (u64::MAX, 2_000),
            );
            send(&mut ws, &forged.text).await;
            let (_, rejected) = answer(&mut ws).await;
            assert_eq!(rejected["type"], "commandRejected", "{id}");
        }
    }
    assert_eq!(env.clock.reads(), reads, "the clock was not read");
    assert_eq!(
        env.marks.as_ref().unwrap().highest(),
        1_000,
        "the mark is not raised"
    );
    assert_eq!(std::fs::read(ledger_path(&env)).unwrap(), before);
    assert_eq!(env.ledger.as_ref().unwrap().highest(&other_job), None, "A4");
    // The genuine command of the same job and generation is a duplicate (B3); the genuine next
    // generation is new (B7); the other job's first one is new (B1).
    send(&mut ws, &signed_job(&env.fx, "real-again", JOB_ID, 1).text).await;
    acked(&mut ws, "real-again").await;
    send(&mut ws, &signed_job(&env.fx, "real-2", JOB_ID, 2).text).await;
    assert_eq!(settled(&mut ws).await, received_of(2));
    send(&mut ws, &signed_job(&env.fx, "other-1", &other_job, 1).text).await;
    assert_eq!(settled(&mut ws).await, received_of_n(3, 2));
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: no more events",
    );
    assert_eq!(env.counts(), (4, 6));
}

// A6, A7, B2, C9
#[tokio::test(start_paused = true)]
async fn ledger_a6_a7_b2_an_operator_refused_or_expired_job_is_not_recorded_and_a_recorded_one_stays()
 {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    // A6: refused, not recorded; its redelivery gets a second terminal event.
    for k in 0..2 {
        send(
            &mut ws,
            &timed_foreign(&env, &format!("f{k}"), 1_000, 2_000),
        )
        .await;
        assert_eq!(settled(&mut ws).await, operator_refusal_of(k + 1));
    }
    assert_eq!(env.ledger.as_ref().unwrap().highest(JOB_ID), None);
    assert!(!ledger_path(&env).exists(), "no record, so no file");
    // B2: expired, not recorded; its redelivery is judged again.
    env.clock.set(2_500);
    for k in 0..2 {
        send(&mut ws, &timed_n(&env, &format!("e{k}"), 2, 1_000, 2_000)).await;
        assert_eq!(settled(&mut ws).await, expired_of_n(k + 3, 2));
    }
    assert_eq!(env.ledger.as_ref().unwrap().highest(&job_n(2)), None);
    assert!(!ledger_path(&env).exists());
    // A7: the owner's command records the job; the operator check still comes first for a
    // command of another operator, and the record stays.
    env.clock.set(500);
    send(
        &mut ws,
        &signed_job(&env.fx, "mine", JOB_ID, GENERATION).text,
    )
    .await;
    assert_eq!(settled(&mut ws).await, received_of(5));
    send(&mut ws, &timed_foreign(&env, "foreign", 1_000, 2_000)).await;
    assert_eq!(settled(&mut ws).await, operator_refusal_of(6));
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    assert_eq!(env.intake.calls(), 1);
}

// E8
#[tokio::test(start_paused = true)]
async fn ledger_e8_two_commands_back_to_back_for_one_job_are_taken_once() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(60).await;
    send(
        &mut ws,
        &signed_job(&env.fx, "one", JOB_ID, GENERATION).text,
    )
    .await;
    send(
        &mut ws,
        &signed_job(&env.fx, "two", JOB_ID, GENERATION).text,
    )
    .await;
    let mut acks = Vec::new();
    let mut events = 0;
    while acks.len() < 2 || events < 1 {
        let (_, message) = got(&mut ws).await;
        let Got::Text(text) = message else {
            panic!("{message:?}")
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        if value["type"] == "commandAck" {
            acks.push(value["commandId"].as_str().unwrap().to_owned());
        } else {
            events += 1;
        }
    }
    assert_eq!(acks, ["one", "two"]);
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        60,
        "tick: exactly one event",
    );
    assert_eq!(env.intake.calls(), 1);
}

/// A record that cannot be written withholds everything the command leads to (E3, C10's twin).
async fn a_first_record_that_cannot_be_written_withholds_the_command(step: crate::outbox::Step) {
    let failing = Arc::new(AtomicBool::new(true));
    let mut env = Env::with(Opts {
        ledger_probe: Some(ledger_probe(&failing, step)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    // No ack: the close is the next thing the agent writes.
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0), "{step:?}");
    assert_eq!(env.intake.calls(), 0, "{step:?}");
    assert_eq!(env.log.warns("ledger-write"), 1, "{step:?}");
    assert!(!env.log.contains("commandId"));
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        None,
        "{step:?}"
    );
    // The next connection opens the ledger again first. A file that did not get in place leaves
    // the redelivery new (E4); one that did counts, and the redelivery is a duplicate.
    failing.store(false, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(60).await;
    assert!(
        !env.ledger.as_ref().unwrap().is_poisoned(),
        "{step:?}: reopened"
    );
    send(&mut ws, &verified(&env, "a")).await;
    if step == crate::outbox::Step::AfterRename {
        acked(&mut ws, "a").await;
        assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no event");
        assert_eq!(
            env.intake.calls(),
            0,
            "{step:?}: recorded, never handed over"
        );
    } else {
        assert_eq!(settled(&mut ws).await, received_of(1), "{step:?}");
        assert_eq!(env.intake.calls(), 1, "{step:?}");
    }
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    assert_eq!(env.counts(), (1, 0));
}

// E3, E4, E7
#[tokio::test(start_paused = true)]
async fn ledger_e3_e4_a_ledger_file_that_cannot_be_created_withholds_the_ack_and_the_reopen_decides_the_redelivery()
 {
    use crate::outbox::Step;
    for step in [
        Step::BeforeWrite,
        Step::AfterWrite,
        Step::AfterSync,
        Step::BeforeRename,
        Step::AfterRename,
    ] {
        a_first_record_that_cannot_be_written_withholds_the_command(step).await;
    }
}

// E3, E4 (a frame that reached the file counts)
#[tokio::test(start_paused = true)]
async fn ledger_e4_an_appended_frame_whose_sync_failed_counts_at_the_reopen() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut env = Env::with(Opts {
        ledger_probe: Some(ledger_probe(&failing, crate::outbox::Step::AfterSync)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "one", 1)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(1, 1));
    failing.store(true, Ordering::SeqCst);
    send(&mut ws, &verified_job(&env, "two", 2)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(&job_n(2)),
        None,
        "index unchanged"
    );
    failing.store(false, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(60).await;
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(&job_n(2)),
        Some(GENERATION)
    );
    send(&mut ws, &verified_job(&env, "two-again", 2)).await;
    acked(&mut ws, "two-again").await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no event");
    assert_eq!(
        env.intake.calls(),
        1,
        "the job whose frame counted was never handed over"
    );
}

// E3, E5, C8: no records until the reopen; duplicates are still acknowledged
#[tokio::test(start_paused = true)]
async fn ledger_e3_e5_c8_a_poisoned_ledger_refuses_new_jobs_and_acknowledges_duplicates_until_it_reopens()
 {
    let write_fails = Arc::new(AtomicBool::new(false));
    let open_fails = Arc::new(AtomicBool::new(false));
    let (write_flag, open_flag) = (Arc::clone(&write_fails), Arc::clone(&open_fails));
    let mut env = Env::with(Opts {
        ledger_probe: Some(Box::new(move |step| {
            let failing = match step {
                crate::outbox::Step::BeforeWrite => write_flag.load(Ordering::SeqCst),
                crate::outbox::Step::AfterRename => open_flag.load(Ordering::SeqCst),
                _ => false,
            };
            if failing {
                return Err(io::Error::other("a scripted failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "one", 1)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(1, 1));
    write_fails.store(true, Ordering::SeqCst);
    open_fails.store(true, Ordering::SeqCst);
    send(&mut ws, &verified_job(&env, "two", 2)).await;
    close_of(&mut ws, 1011, true).await;
    // The reopen fails before this connection: the ledger is still poisoned.
    let (_, mut ws) = env.connected(60).await;
    assert!(env.ledger.as_ref().unwrap().is_poisoned());
    send(&mut ws, &verified_job(&env, "one-again", 1)).await;
    acked(&mut ws, "one-again").await;
    send(&mut ws, &verified_job(&env, "three", 3)).await;
    close_of(&mut ws, 1011, true).await;
    assert!(env.log.warns("ledger-reopen") >= 1);
    assert_eq!(env.log.warns("ledger-poisoned"), 1);
    assert_eq!(env.counts(), (2, 0));
    assert_eq!(env.intake.calls(), 1);
    write_fails.store(false, Ordering::SeqCst);
    open_fails.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "two-again", 2)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(2, 2));
    assert_eq!(env.counts(), (3, 0));
}

// E5: a ledger the reopen finds corrupt ends the session
#[tokio::test(start_paused = true)]
async fn ledger_e5_a_reopen_that_finds_the_file_corrupt_ends_the_session() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut env = Env::with(Opts {
        ledger_probe: Some(ledger_probe(&failing, crate::outbox::Step::BeforeWrite)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified_job(&env, "one", 1)).await;
    assert_eq!(settled(&mut ws).await, received_of_n(1, 1));
    failing.store(true, Ordering::SeqCst);
    send(&mut ws, &verified_job(&env, "two", 2)).await;
    close_of(&mut ws, 1011, true).await;
    // The agent waits out its delay before it reopens, so this lands first.
    let mut bytes = std::fs::read(ledger_path(&env)).unwrap();
    bytes[0] ^= 0xFF;
    std::fs::write(ledger_path(&env), bytes).unwrap();
    tokio::time::timeout(DEADLINE, env.handle.stopped())
        .await
        .expect("the session ended by itself");
    assert_eq!(env.handle.ended(), Some(Ended::LedgerUnusable));
    assert_eq!(env.status().phase, Phase::Stopped);
    assert!(env.conns.try_recv().is_err(), "no connection was made");
}

// C4
#[tokio::test(start_paused = true)]
async fn ledger_c4_an_intake_error_keeps_the_record_withholds_the_ack_and_closes_with_1011() {
    let mut env = Env::new();
    env.intake.fail.store(true, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    assert_eq!(env.log.warns("class=\"intake\""), 1);
    assert!(!env.log.contains("commandId"));
    // The redelivery is a duplicate: acknowledged, no event, not handed over again.
    env.intake.fail.store(false, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    acked(&mut ws, "a").await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no event");
    assert_eq!(env.intake.calls(), 1);
}

/// The intake is told once, after the job's `received` event is in the outbox and before the
/// event reaches the server's side of the connection; an intake that failed is not told.
#[tokio::test(start_paused = true)]
async fn the_intake_is_told_of_a_job_once_its_received_event_is_appended() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    acked(&mut ws, "a").await;
    let events = texts(&mut ws, 1).await;
    assert!(events[0].contains(r#""state":"received""#), "{events:?}");
    assert_eq!(
        *env.intake.received.lock().unwrap(),
        vec![(JOB_ID.to_owned(), GENERATION)]
    );
    // The redelivery is a duplicate: the intake is not told again.
    send(&mut ws, &verified(&env, "again")).await;
    acked(&mut ws, "again").await;
    assert_eq!(env.intake.received.lock().unwrap().len(), 1);
    assert_eq!(env.intake.calls(), 1);

    env.intake.fail.store(true, Ordering::SeqCst);
    send(&mut ws, &verified_job(&env, "two", 2)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(
        env.intake.received.lock().unwrap().len(),
        1,
        "a job whose take failed has no `received` event and the intake is not told"
    );
}

/// The agent's own intake behind the channel: a verified instruction that names no document is
/// refused by it, and the refusal reaches the server after the job's `received` event, on the same
/// connection, with the failure code and nothing of which check refused.
#[tokio::test(start_paused = true)]
async fn a_verified_instruction_is_refused_by_the_job_intake_after_its_received_event() {
    let mut env = Env::with(Opts {
        job_intake: true,
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    acked(&mut ws, "a").await;
    let events = texts(&mut ws, 2).await;
    let states: Vec<serde_json::Value> = events
        .iter()
        .map(|text| serde_json::from_str(text).unwrap())
        .collect();
    assert_eq!(states[0]["state"], "received");
    assert_eq!(states[1]["state"], "failed");
    assert_eq!(states[1]["failureCode"], "instructionRejected");
    assert!(
        states[1]["detail"].is_null(),
        "no word of which check refused"
    );
    assert_eq!(states[1]["jobId"], JOB_ID);
    assert!(states[0]["seq"].as_u64() < states[1]["seq"].as_u64());
}

// C1, C5, C6
#[tokio::test(start_paused = true)]
async fn ledger_c1_c5_c6_a_stop_during_a_slow_intake_ends_as_a_stop_and_the_record_stays() {
    let mut env = Env::new();
    env.intake.hang.store(true, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    while env.intake.calls() == 0 {
        tokio::task::yield_now().await;
    }
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(env.counts(), (0, 0), "no ack");
    assert_eq!(
        env.ledger.as_ref().unwrap().highest(JOB_ID),
        Some(GENERATION)
    );
    // The restarted agent finds the record: the redelivery is a duplicate, and `received` is
    // never sent for the job.
    env.intake.hang.store(false, Ordering::SeqCst);
    env.restart().await;
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    acked(&mut ws, "a").await;
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no event");
    assert_eq!(env.intake.calls(), 1);
}

// C2, C3
#[tokio::test(start_paused = true)]
async fn ledger_c2_c3_a_lost_ack_after_the_append_leaves_one_event_and_a_duplicate_redelivery() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(60).await;
    env.dial.flags.fail_write.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    env.wait_phase(Phase::Waiting).await;
    env.dial.flags.fail_write.store(false, Ordering::SeqCst);
    assert_eq!(env.counts(), (0, 0));
    env.restart().await;
    // The stored `received` event is sent first; the redelivery adds nothing to it.
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(event(&mut ws).await.1, 1);
    send(&mut ws, &ack(1)).await;
    send(&mut ws, &verified(&env, "a-again")).await;
    acked(&mut ws, "a-again").await;
    assert_eq!(env.intake.calls(), 1);
    assert_eq!(env.counts(), (1, 0));
}

// C10: a duplicate owes the mark write, too
#[tokio::test(start_paused = true)]
async fn ledger_c10_a_duplicate_that_raises_the_mark_is_acknowledged_only_once_the_mark_is_written()
{
    let writes = Arc::new(AtomicUsize::new(0));
    let failing = Arc::new(AtomicBool::new(false));
    let mut env = Env::with(Opts {
        mark_probe: Some(mark_probe(
            &writes,
            &failing,
            crate::outbox::Step::BeforeRename,
        )),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "first", 1_000, 9_000)).await;
    assert_eq!(settled(&mut ws).await, received_of(1));
    failing.store(true, Ordering::SeqCst);
    // The same job, with a later issue time: the mark rises and cannot be written.
    send(&mut ws, &timed(&env, "dup", 1_500, 9_000)).await;
    close_of(&mut ws, 1011, true).await;
    assert_eq!(env.log.warns("mark-write"), 1);
    assert_eq!(mark_in_file(&env), Some(1_000));
    failing.store(false, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(60).await;
    send(&mut ws, &timed(&env, "dup-again", 1_500, 9_000)).await;
    acked(&mut ws, "dup-again").await;
    assert_eq!(mark_in_file(&env), Some(1_500), "written before the ack");
    assert_after(hello_at, heartbeat(&mut ws).await, 60, "tick: no event");
    assert_eq!(env.intake.calls(), 1);
    assert_eq!(env.counts(), (2, 0));
}

// E6, C6: a stop during the ledger write
#[tokio::test(start_paused = true)]
async fn ledger_e6_a_stop_during_the_ledger_write_ends_as_a_stop_and_the_write_finishes_holding_the_store()
 {
    let hold = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let (probe_hold, probe_entered) = (Arc::clone(&hold), Arc::clone(&entered));
    let mut env = Env::with(Opts {
        ledger_probe: Some(Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && probe_hold.load(Ordering::SeqCst) {
                probe_entered.store(true, Ordering::SeqCst);
                while probe_hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    hold.store(true, Ordering::SeqCst);
    send(&mut ws, &verified(&env, "a")).await;
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(got(&mut ws).await.1, Got::Eof, "no ack");
    assert_eq!(env.counts(), (0, 0));
    assert_eq!(env.intake.calls(), 0, "no intake");
    // The write is still running: the store is in use until it ends.
    env.ledger = None;
    assert!(matches!(
        ReceivedJobs::open_in(&env.fx.registration_dir(), AGENT_ID),
        Err(crate::received_jobs::LedgerError::InUse)
    ));
    hold.store(false, Ordering::SeqCst);
    let ledger = loop {
        match ReceivedJobs::open_in(&env.fx.registration_dir(), AGENT_ID) {
            Err(crate::received_jobs::LedgerError::InUse) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => break other.unwrap(),
        }
    };
    // The write finished: the record counts, and the redelivery is a duplicate.
    assert_eq!(ledger.highest(JOB_ID), Some(GENERATION));
    drop(ledger);
    env.restart().await;
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &verified(&env, "a")).await;
    acked(&mut ws, "a").await;
    assert_eq!(env.intake.calls(), 0);
}

// ---------------------------------------------------------------------------------------------
// The server's answer proof (ADR-504): the upgrade, the logging and an impostor on the port

/// The ways a 101 can fail to be proved: the `Ngr-Server-Proof` values the fake server sends for
/// the request, given the prover the agent's record names.
type Unproved = (&'static str, fn(&TestProver, &Request) -> Vec<String>);

fn unproved_101s() -> Vec<Unproved> {
    fn other_key(_: &TestProver, request: &Request) -> Vec<String> {
        let other = TestProver::new(Arc::new(SigningKey::generate().unwrap()), ORIGIN, AGENT_ID);
        vec![upgrade_proof(&other, request)]
    }
    fn other_nonce(prover: &TestProver, _: &Request) -> Vec<String> {
        let nonce = STANDARD.encode(shared_crypto::random_32().unwrap());
        vec![prover.proof_of_request("GET", CONTROL_PATH, Some(&nonce), &[], 101, &[])]
    }
    fn other_status(prover: &TestProver, request: &Request) -> Vec<String> {
        let nonce = request.headers()["ngr-nonce"].to_str().unwrap();
        vec![prover.proof_of_request("GET", CONTROL_PATH, Some(nonce), &[], 200, &[])]
    }
    fn other_request(prover: &TestProver, request: &Request) -> Vec<String> {
        let nonce = request.headers()["ngr-nonce"].to_str().unwrap();
        vec![prover.proof_of_request("POST", SESSION_PATH, Some(nonce), &[], 101, &[])]
    }
    fn twice(prover: &TestProver, request: &Request) -> Vec<String> {
        let proof = upgrade_proof(prover, request);
        vec![proof.clone(), proof]
    }
    fn unpadded(prover: &TestProver, request: &Request) -> Vec<String> {
        vec![
            upgrade_proof(prover, request)
                .trim_end_matches('=')
                .to_owned(),
        ]
    }
    vec![
        ("missing", |_, _| Vec::new()),
        ("another key", other_key),
        ("another nonce", other_nonce),
        ("another status", other_status),
        ("another request", other_request),
        ("two valid values", twice),
        ("not canonical base64", unpadded),
    ]
}

/// The phases the loop reports, from now on.
fn watch_phases(env: &Env) -> Arc<Mutex<Vec<Phase>>> {
    let seen = Arc::new(Mutex::new(vec![env.status().phase]));
    let mut status = env.handle.status();
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while status.changed().await.is_ok() {
            let phase = status.borrow_and_update().phase;
            log.lock().unwrap().push(phase);
        }
    });
    seen
}

/// A 101 without a valid proof is dropped before a frame is written or read (U2), and the loop
/// waits the cap (60 seconds) without having lived.
#[tokio::test(start_paused = true)]
async fn an_unproven_101_is_dropped_before_any_frame() {
    for (name, proofs) in unproved_101s() {
        let mut env = Env::new();
        let phases = watch_phases(&env);
        let exchanged = env.exchange().await;
        let prover = env.fx.prover();
        let (_, mut ws, seen) = env.upgrade_with(|request| proofs(&prover, request)).await;
        env.wait_phase(Phase::Waiting).await;
        assert_eq!(got(&mut ws).await.1, Got::Eof, "{name}: no frame");
        assert!(
            !phases.lock().unwrap().contains(&Phase::Hello),
            "{name}: the loop never waited for a hello"
        );
        assert_eq!(env.log.warns("upgrade-unproven"), 1, "{name}");
        assert_eq!(env.status().next_delay, secs(60), "{name}: the cap");
        // The next attempt starts 60 seconds after the failed one, though the connection was
        // accepted first: it did not live.
        let (next, _, req) = env.request().await;
        assert!(req.is_post(CHALLENGE_PATH), "{name}");
        assert!(next >= exchanged.at + secs(60), "{name}: the cap");
        for secret in [exchanged.token.as_str(), seen.header("ngr-nonce").unwrap()] {
            assert!(!env.log.contains(secret), "{name}: a secret is logged");
        }
    }
}

/// What a peer that is not the server may write after its 101 is never read (U3).
#[tokio::test(start_paused = true)]
async fn frames_after_an_unproven_101_are_never_read() {
    let mut env = Env::new();
    env.append("received").await;
    env.append("finished").await;
    let pending = env.outbox().pending_for_test().await;
    let phases = watch_phases(&env);
    env.exchange().await;
    let (_, mut ws, _) = env.upgrade_with(|_| Vec::new()).await;
    let verified = verified(&env, "a");
    for text in [
        hello(10),
        format!(r#"{{"type":"cancelCommand","jobId":"{JOB_ID}"}}"#),
        format!(r#"{{"type":"hmiResponse","jobId":"{JOB_ID}","requestId":"r1"}}"#),
        format!(r#"{{"type":"seedKeyResponse","jobId":"{JOB_ID}","requestId":"r1","key":"AAAA"}}"#),
        ack(2),
        verified,
    ] {
        // The agent may already have closed: a write that fails is the point.
        let _ = ws.send(Message::Text(text.into())).await;
    }
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(
        env.outbox().pending_for_test().await,
        pending,
        "no eventAck"
    );
    assert_eq!(env.counts(), (0, 0), "no command was answered");
    assert_eq!(env.intake.calls(), 0, "no intake");
    assert_eq!(
        env.ledger.as_ref().unwrap().jobs(),
        0,
        "the received-jobs ledger is untouched"
    );
    let phases = phases.lock().unwrap();
    assert!(!phases.contains(&Phase::Hello) && !phases.contains(&Phase::Connected));
}

/// Each upgrade carries one nonce, fresh each time, as the canonical text of 32 bytes; the
/// bearer token and the subprotocol are as before (U5).
#[tokio::test(start_paused = true)]
async fn each_upgrade_carries_a_fresh_nonce() {
    let mut env = Env::new();
    let mut nonces = Vec::new();
    for _ in 0..2 {
        let exchanged = env.exchange().await;
        let (_, mut ws, seen) = env.upgrade().await;
        let bearer = format!("Bearer {}", exchanged.token);
        assert_eq!(seen.header("authorization"), Some(bearer.as_str()));
        assert_eq!(
            seen.header("sec-websocket-protocol"),
            Some(CONTROL_SUBPROTOCOL)
        );
        let text = seen.header("ngr-nonce").expect("a nonce");
        let bytes = STANDARD.decode(text).unwrap();
        assert_eq!(bytes.len(), 32);
        assert_eq!(STANDARD.encode(&bytes), text, "canonical");
        assert_eq!(
            seen.headers
                .iter()
                .filter(|(k, _)| k == "ngr-nonce")
                .count(),
            1,
            "one header"
        );
        nonces.push(text.to_owned());
        // End the connection so that the next attempt starts. The next dial is the next
        // attempt's, so the loop needs no wait for `Waiting`: that phase can be over before the
        // test looks, when the back-off ran out during the close handshake, and the test would
        // then keep the next attempt's request unanswered until the agent gave up on it.
        send(&mut ws, &hello(10)).await;
        env.wait_phase(Phase::Connected).await;
        ws.send(close_frame(Some(1000))).await.unwrap();
        let _ = got(&mut ws).await;
    }
    assert_ne!(nonces[0], nonces[1], "a fresh nonce for each upgrade");
}

/// An unproven answer of a class warns once since the last hello and is debug after that (L1);
/// the warning names both causes in fixed words (L4) and the log holds no nonce, proof, token
/// or body (L3).
#[tokio::test(start_paused = true)]
async fn an_unproven_class_warns_once_per_hello() {
    let mut env = Env::new();
    // The session 200 without a proof, twice.
    let mut secrets = Vec::new();
    for _ in 0..2 {
        let (_, mut stream, session) = env.until_session().await;
        let token = token_text();
        json_reply(&mut stream, 200, &token_body(&token)).await;
        secrets.extend([
            token,
            session["nonce"].as_str().unwrap().to_owned(),
            session["proof"].as_str().unwrap().to_owned(),
        ]);
        env.wait_phase(Phase::Waiting).await;
    }
    assert_eq!(env.log.warns("session-unproven"), 1);
    assert_eq!(
        env.log.warns("another process may hold the server's port"),
        1
    );
    assert_eq!(env.log.warns("register again"), 1);
    // The 101 without a proof, twice: its class warns once too.
    for _ in 0..2 {
        env.exchange().await;
        let (_, _, seen) = env.upgrade_with(|_| Vec::new()).await;
        secrets.push(seen.header("ngr-nonce").unwrap().to_owned());
        env.wait_phase(Phase::Waiting).await;
    }
    assert_eq!(env.log.warns("upgrade-unproven"), 1);
    assert_eq!(env.log.warns("session-unproven"), 1);
    // A hello clears the classes: the next one warns again.
    let (_, mut ws) = env.connected(10).await;
    ws.send(close_frame(Some(1000))).await.unwrap();
    let _ = got(&mut ws).await;
    env.wait_phase(Phase::Waiting).await;
    let (_, mut stream, session) = env.until_session().await;
    json_reply(&mut stream, 200, &token_body(&token_text())).await;
    env.wait_phase(Phase::Waiting).await;
    assert_eq!(env.log.warns("session-unproven"), 2);
    assert_eq!(env.log.warns("upgrade-unproven"), 1);
    secrets.push(session["nonce"].as_str().unwrap().to_owned());
    for secret in secrets {
        assert!(!env.log.contains(&secret), "a secret is in the log");
    }
}

/// After the cap the agent tries again, and a server that proves its answers is accepted: an
/// unproven answer costs time only (the paused-clock twin of the impostor test).
#[tokio::test(start_paused = true)]
async fn an_impostor_that_goes_away_is_replaced_by_the_server_after_the_cap() {
    let mut env = Env::new();
    // The impostor answers the session request with a token and no proof.
    let (failed_at, mut stream, _) = env.until_session().await;
    json_reply(&mut stream, 200, &token_body(&token_text())).await;
    env.wait_phase(Phase::Waiting).await;
    // No request of any kind comes before the cap.
    let (next, challenge) = env.challenge().await;
    assert!(next >= failed_at + secs(60), "the agent waited the cap");
    let (_, mut stream, session) = env.session(challenge).await;
    env.proved_reply(&mut stream, &session, 200, &token_body(&token_text()))
        .await;
    let (_, mut ws, _) = env.upgrade().await;
    send(&mut ws, &hello(10)).await;
    env.wait_phase(Phase::Connected).await;
}

/// An impostor on a real loopback port (I1): it answers the challenge and a session 200 without
/// a proof, and the agent never sends the upgrade; and, once a signing fake proves the session, a
/// 101 without a proof followed by every frame it would like to be taken for is closed on without
/// a frame, the outbox keeps its events and the loop never connects. The recovery after the cap
/// is the paused-clock test above, not real time.
#[tokio::test]
async fn i1_an_impostor_on_a_real_port_gets_no_upgrade_and_no_frame_is_read() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (fx, agent, _) = real_fixture(port);
    let outbox = open_outbox(&fx, None);
    append_event(&outbox, "received").await;
    append_event(&outbox, "finished").await;
    let handle = fx
        .open()
        .unwrap()
        .start(
            &agent,
            Collaborators {
                intake: Arc::new(LogIntake),
                outbox: outbox.clone(),
                marks: open_marks(&fx, None),
                clock: Arc::new(crate::deadline::SystemClock),
                ledger: open_ledger(&fx, None),
                outcomes: open_outcomes(&fx),
                log_uploads: Arc::new(NoLogUploads),
                offline_kits: Arc::new(NoOfflineKits),
                capabilities: Reporter::fixed(None),
            },
        )
        .unwrap();
    tokio::time::timeout(secs(30), async {
        let mut status = handle.status();
        // The impostor: a challenge and then a token for a session request, with no proof.
        let (mut stream, _) = listener.accept().await.unwrap();
        real_challenge(&mut stream).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        let req = read_req(&mut stream).await;
        assert!(req.is_post(SESSION_PATH));
        json_reply(&mut stream, 200, &token_body(&token_text())).await;
        status
            .wait_for(|s| s.phase == Phase::Waiting)
            .await
            .unwrap();
        // The upgrade was not sent: nothing waits to be accepted.
        assert!(
            futures_util::FutureExt::now_or_never(listener.accept()).is_none(),
            "no upgrade was sent to a server that did not prove its session"
        );
    })
    .await
    .expect("the impostor's run took too long");
    handle.stop();
    handle.stopped().await;

    // A server whose session is proved but whose 101 is not.
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (fx2, agent2, _) = real_fixture(port);
    let outbox2 = open_outbox(&fx2, None);
    append_event(&outbox2, "received").await;
    let handle = fx2
        .open()
        .unwrap()
        .start(
            &agent2,
            Collaborators {
                intake: Arc::new(LogIntake),
                outbox: outbox2.clone(),
                marks: open_marks(&fx2, None),
                clock: Arc::new(crate::deadline::SystemClock),
                ledger: open_ledger(&fx2, None),
                outcomes: open_outcomes(&fx2),
                log_uploads: Arc::new(NoLogUploads),
                offline_kits: Arc::new(NoOfflineKits),
                capabilities: Reporter::fixed(None),
            },
        )
        .unwrap();
    let pending = outbox2.pending_for_test().await;
    tokio::time::timeout(secs(30), async {
        let mut status = handle.status();
        let (mut stream, _) = listener.accept().await.unwrap();
        real_challenge(&mut stream).await;
        let (mut stream, _) = listener.accept().await.unwrap();
        real_session(&mut stream, &fx2.prover()).await;
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_ws_with(stream, Arc::new(Mutex::new(Seen::default())), |_| {
            Vec::new()
        })
        .await;
        for text in [
            hello(10),
            format!(r#"{{"type":"cancelCommand","jobId":"{JOB_ID}"}}"#),
            ack(1),
            job_command("impostor-command"),
        ] {
            let _ = ws.send(Message::Text(text.into())).await;
        }
        assert_eq!(got(&mut ws).await.1, Got::Eof, "the agent wrote no frame");
        status
            .wait_for(|s| s.phase == Phase::Waiting)
            .await
            .unwrap();
        assert_ne!(status.borrow().phase, Phase::Connected);
    })
    .await
    .expect("the impostor's run took too long");
    assert_eq!(
        outbox2.pending_for_test().await,
        pending,
        "no event was acknowledged"
    );
    handle.stop();
    handle.stopped().await;
}

fn log_command(job: &str, generation: u64) -> String {
    ServerMessage::LogUploadCommand {
        job_id: JobId(job.to_owned()),
        generation,
    }
    .encode()
    .unwrap()
}

fn log_answer(job: &str, generation: u64, outcome: LogUploadOutcome) -> String {
    AgentMessage::LogUploadAnswer {
        job_id: JobId(job.to_owned()),
        generation,
        outcome,
    }
    .encode()
    .unwrap()
}

/// Waits until the scripted handler has been called, as many times as there are permits.
async fn handler_entered(env: &Env) {
    tokio::time::timeout(DEADLINE, env.log_uploads.entered.notified())
        .await
        .expect("the handler was not called");
}

/// A log request is answered after its work, which runs beside the loop: while the handler is
/// held the next frame is the heartbeat on its tick, and the answer follows the release.
#[tokio::test(start_paused = true)]
async fn l1_a_log_request_is_answered_when_its_work_is_done_and_heartbeats_are_not_delayed() {
    let mut env = Env::new();
    env.log_uploads.hold.store(true, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(10).await;
    send(&mut ws, &log_command(JOB_ID, 3)).await;
    handler_entered(&env).await;
    assert_eq!(env.log_uploads.asked(), [(JOB_ID.to_owned(), 3)]);
    // No answer yet: the next two frames are the ticks, on time.
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1 while held");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2 while held");
    env.log_uploads.release();
    let (_, message) = got(&mut ws).await;
    assert_eq!(
        message,
        Got::Text(log_answer(JOB_ID, 3, LogUploadOutcome::Queued))
    );
    // The answer was no job command's, and writing it did not extend the idle deadline, which
    // counts from the command.
    assert_eq!(env.counts(), (0, 0));
    assert_after(hello_at, close_of(&mut ws, 4003, true).await, 30, "idle");
}

/// Each outcome the handler gives is written as it is, for the job and generation asked.
#[tokio::test(start_paused = true)]
async fn l2_every_outcome_is_written_with_the_job_and_generation_asked() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    for outcome in [
        LogUploadOutcome::Queued,
        LogUploadOutcome::UnknownJob,
        LogUploadOutcome::NoLog,
        LogUploadOutcome::Busy,
        LogUploadOutcome::TooLarge,
    ] {
        *env.log_uploads.outcome.lock().unwrap() = Some(outcome);
        send(&mut ws, &log_command(JOB_ID, 9)).await;
        let (_, message) = got(&mut ws).await;
        assert_eq!(message, Got::Text(log_answer(JOB_ID, 9, outcome)));
    }
}

/// A handler that fails leaves the command unanswered, with one warning per hello and the
/// connection standing; the next command is answered.
#[tokio::test(start_paused = true)]
async fn l3_a_failed_log_request_sends_no_answer_and_keeps_the_connection() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    *env.log_uploads.outcome.lock().unwrap() = None;
    send(&mut ws, &log_command(JOB_ID, 1)).await;
    send(&mut ws, &log_command(JOB_ID, 2)).await;
    assert_after(
        hello_at,
        heartbeat(&mut ws).await,
        10,
        "tick after two failures",
    );
    assert_eq!(env.log_uploads.asked().len(), 2);
    assert_eq!(
        env.log
            .text()
            .matches("a log request could not be handled")
            .count(),
        2,
        "a warning and a debug line"
    );
    *env.log_uploads.outcome.lock().unwrap() = Some(LogUploadOutcome::NoLog);
    send(&mut ws, &log_command(JOB_ID, 1)).await;
    let (_, message) = got(&mut ws).await;
    assert_eq!(
        message,
        Got::Text(log_answer(JOB_ID, 1, LogUploadOutcome::NoLog))
    );
}

/// A command repeated while its work runs is dropped, so the writer lock the first holds does not
/// make the second answer `busy`; at most four run at once and the rest wait their turn.
#[tokio::test(start_paused = true)]
async fn l4_a_log_request_in_flight_is_not_started_again_and_only_four_run_at_once() {
    let mut env = Env::new();
    env.log_uploads.hold.store(true, Ordering::SeqCst);
    let (hello_at, mut ws) = env.connected(10).await;
    send(&mut ws, &log_command(JOB_ID, 1)).await;
    send(&mut ws, &log_command(JOB_ID, 1)).await;
    for generation in 2..=5 {
        send(&mut ws, &log_command(JOB_ID, generation)).await;
    }
    // The heartbeat tick comes after the loop has read all six frames.
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick");
    let asked = env.log_uploads.asked();
    assert_eq!(
        asked,
        (1..=4).map(|g| (JOB_ID.to_owned(), g)).collect::<Vec<_>>()
    );
    // The fifth waited for a place: it starts when one is free, and every request is answered.
    for _ in 0..5 {
        env.log_uploads.release();
    }
    let answered = answers(&mut ws, 5).await;
    assert_eq!(answered, want_answers(1..=5));
    assert_eq!(env.log_uploads.asked().len(), 5, "the repeat never started");
}

/// The next `count` answers of the agent, heartbeats left out, sorted.
async fn answers(ws: &mut Ws, count: usize) -> Vec<String> {
    let mut answered = Vec::new();
    while answered.len() < count {
        let (_, message) = got(ws).await;
        match message {
            Got::Text(text) if text == HEARTBEAT => {}
            Got::Text(text) => answered.push(text),
            other => panic!("an answer is next, got {other:?}"),
        }
    }
    answered.sort();
    answered
}

/// The sorted `queued` answers for `generations` of the test's job.
fn want_answers(generations: std::ops::RangeInclusive<u64>) -> Vec<String> {
    let mut want: Vec<String> = generations
        .map(|g| log_answer(JOB_ID, g, LogUploadOutcome::Queued))
        .collect();
    want.sort();
    want
}

/// A burst of distinct requests to a handler that answers at once: every one is answered, those
/// past the four that run at once after the first ones finish.
#[tokio::test(start_paused = true)]
async fn l6_a_burst_of_log_requests_is_answered_whole() {
    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    for generation in 1..=6 {
        send(&mut ws, &log_command(JOB_ID, generation)).await;
    }
    assert_eq!(answers(&mut ws, 6).await, want_answers(1..=6));
    assert_eq!(env.log_uploads.asked().len(), 6);
    // The most one server request names, 32, with the four that run, are all answered.
    for generation in 10..46 {
        send(&mut ws, &log_command(JOB_ID, generation)).await;
    }
    assert_eq!(answers(&mut ws, 36).await, want_answers(10..=45));
}

/// A log request is a received frame, so it extends the idle deadline as a job command does.
#[tokio::test(start_paused = true)]
async fn l5_a_log_request_counts_as_a_frame_for_the_idle_deadline() {
    let mut env = Env::new();
    let (hello_at, mut ws) = env.connected(10).await;
    assert_after(hello_at, heartbeat(&mut ws).await, 10, "tick 1");
    assert_after(hello_at, heartbeat(&mut ws).await, 20, "tick 2");
    until(hello_at + secs(25)).await;
    send(&mut ws, &log_command(JOB_ID, 1)).await;
    let (at, message) = got(&mut ws).await;
    assert_after(hello_at, at, 25, "the answer comes at once");
    assert_eq!(
        message,
        Got::Text(log_answer(JOB_ID, 1, LogUploadOutcome::Queued))
    );
    assert_after(hello_at, heartbeat(&mut ws).await, 30, "tick 3");
    assert_after(hello_at, heartbeat(&mut ws).await, 40, "tick 4");
    assert_after(hello_at, heartbeat(&mut ws).await, 50, "tick 5");
    assert_after(hello_at, close_of(&mut ws, 4003, true).await, 55, "idle");
}

/// A connection that ends while a log is being read does not leave the log's writer lock held
/// for the next connection's command: the read sees the end at its next chunk, releases the lock
/// and enqueues nothing, and the repeated command is queued, not `busy`. This runs the real
/// `LogUploader` in a session; the read is held after it took the lock, by a gate, in real time.
#[tokio::test]
async fn l7_a_log_read_cut_off_by_a_reconnect_frees_the_lock_for_the_next_command() {
    use crate::comm_log::{UploadStage, comm_log_path};
    use crate::journal::JobKey;
    use crate::log_upload::LogUploader;
    use crate::upload_ledger::UploadLedger;
    use crate::uploader::SharedLedger;

    let dir = tempfile::tempdir().unwrap();
    for sub in ["journal", "received", "uploads"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
    }
    let received = ReceivedJobs::open_in(&dir.path().join("received"), AGENT_ID).unwrap();
    received.record(JOB_ID, 3, b"envelope").unwrap();
    let uploads =
        SharedLedger::new(UploadLedger::open_in(&dir.path().join("uploads"), AGENT_ID).unwrap());
    let key = JobKey {
        job_id: JobId(JOB_ID.to_owned()),
        generation: 3,
    };
    std::fs::write(
        comm_log_path(&dir.path().join("journal"), &key).unwrap(),
        b"a\nb\n",
    )
    .unwrap();
    let (locked_tx, mut locked_rx) = mpsc::unbounded_channel::<()>();
    let (released_tx, mut released_rx) = mpsc::unbounded_channel::<bool>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let first = AtomicBool::new(true);
    let uploader = LogUploader::in_dir(dir.path().join("journal"), received, uploads.clone())
        .with_trace(Arc::new(move |stage| match stage {
            UploadStage::Locked => {
                // Only the first read is held.
                if first.swap(false, Ordering::SeqCst) {
                    locked_tx.send(()).unwrap();
                    go_rx.lock().unwrap().recv().unwrap();
                }
            }
            UploadStage::Released(cancelled) => released_tx.send(cancelled).unwrap(),
        }));
    let mut env = Env::with(Opts {
        log_uploads: Some(Arc::new(uploader)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &log_command(JOB_ID, 3)).await;
    locked_rx.recv().await.unwrap();
    // The connection ends with the read holding the lock; the next one is up before it goes on.
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    go_tx.send(()).unwrap();
    assert!(
        released_rx.recv().await.unwrap(),
        "the read held across the reconnect ended as cancelled"
    );
    assert!(
        uploads.entries_for_test().await.is_empty(),
        "the cut-off read enqueued nothing"
    );
    send(&mut ws, &log_command(JOB_ID, 3)).await;
    let (_, message) = got(&mut ws).await;
    assert_eq!(
        message,
        Got::Text(log_answer(JOB_ID, 3, LogUploadOutcome::Queued))
    );
    let entries = uploads.entries_for_test().await;
    assert_eq!((entries.len(), entries[0].length), (1, 4));
}

// ---------------------------------------------------------------------------------------------
// Offline kits (ADR-612).

/// Accepts every kit once the test lets it, and notes what it was offered.
struct HeldKits {
    offered: Mutex<Vec<String>>,
    go: tokio::sync::Semaphore,
}

impl OfflineKits for HeldKits {
    fn offer(&self, offer: KitOffer) -> Answering<'_> {
        Box::pin(async move {
            self.offered.lock().unwrap().push(offer.kit_id);
            self.go.acquire().await.unwrap().forget();
            OfflineKitOutcome::Accepted
        })
    }
}

#[tokio::test(start_paused = true)]
async fn an_offered_kit_is_answered_in_turn_while_commands_go_on() {
    const FIRST: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";
    const SECOND: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91";
    let kits = Arc::new(HeldKits {
        offered: Mutex::default(),
        go: tokio::sync::Semaphore::new(0),
    });
    let mut env = Env::with(Opts {
        offline_kits: Some(Arc::<HeldKits>::clone(&kits)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    for id in [FIRST, SECOND] {
        let text = format!(r#"{{"type":"offlineKit","kitId":"{id}"}}"#);
        send(&mut ws, &text).await;
    }
    // A command is answered while the first kit is still in hand.
    send(&mut ws, &job_command("meanwhile")).await;
    let (_, message) = answer(&mut ws).await;
    assert_eq!(message["commandId"], "meanwhile");
    assert_eq!(*kits.offered.lock().unwrap(), [FIRST]);
    for id in [FIRST, SECOND] {
        kits.go.add_permits(1);
        let (_, message) = answer(&mut ws).await;
        assert_eq!(
            message,
            serde_json::json!({"type": "offlineKitAnswer", "kitId": id, "outcome": "accepted"})
        );
    }
}

#[tokio::test(start_paused = true)]
async fn of_a_burst_of_kits_only_the_one_in_hand_and_the_last_are_taken_and_answered() {
    let ids: Vec<String> = (0..10)
        .map(|n| format!("0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a9{n}"))
        .collect();
    let kits = Arc::new(HeldKits {
        offered: Mutex::default(),
        go: tokio::sync::Semaphore::new(0),
    });
    let mut env = Env::with(Opts {
        offline_kits: Some(Arc::<HeldKits>::clone(&kits)),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    for id in &ids {
        send(&mut ws, &offered_kit(id)).await;
    }
    // Answered once every offer before it has been read.
    send(&mut ws, &job_command("after-the-burst")).await;
    let (_, message) = answer(&mut ws).await;
    assert_eq!(message["commandId"], "after-the-burst");
    kits.go.add_permits(10);
    for id in [&ids[0], &ids[9]] {
        let (_, message) = answer(&mut ws).await;
        assert_eq!(message, accepted_kit(id));
    }
    // Nothing else is answered: the next answer is the next command's.
    send(&mut ws, &job_command("last")).await;
    let (_, message) = answer(&mut ws).await;
    assert_eq!(message["commandId"], "last");
    assert_eq!(*kits.offered.lock().unwrap(), [&*ids[0], &*ids[9]]);
    assert_eq!(env.log.warns("a waiting offline kit was dropped"), 8);
    assert_eq!(env.log.warns(&ids[8]), 1, "the drop names the kit");
}

/// Tells when it is dropped.
struct OnDrop(mpsc::UnboundedSender<()>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Never finishes its first kit, and tells when that one's future is dropped. It panics on a kit
/// named [`PANICS`], and accepts any other.
struct StuckKits {
    started: mpsc::UnboundedSender<()>,
    dropped: mpsc::UnboundedSender<()>,
}

const STUCK: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";
const PANICS: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91";
const FINE: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a92";

impl OfflineKits for StuckKits {
    fn offer(&self, offer: KitOffer) -> Answering<'_> {
        Box::pin(async move {
            match offer.kit_id.as_str() {
                STUCK => {
                    let _tell = OnDrop(self.dropped.clone());
                    self.started.send(()).unwrap();
                    std::future::pending().await
                }
                PANICS => panic!("a scripted panic in a kit's task"),
                _ => OfflineKitOutcome::Accepted,
            }
        })
    }
}

fn offered_kit(id: &str) -> String {
    format!(r#"{{"type":"offlineKit","kitId":"{id}"}}"#)
}

fn accepted_kit(id: &str) -> serde_json::Value {
    serde_json::json!({"type": "offlineKitAnswer", "kitId": id, "outcome": "accepted"})
}

#[tokio::test(start_paused = true)]
async fn a_kit_in_hand_when_the_connection_ends_is_dropped_and_not_answered() {
    let (started, mut starts) = mpsc::unbounded_channel();
    let (dropped, mut drops) = mpsc::unbounded_channel();
    let mut env = Env::with(Opts {
        offline_kits: Some(Arc::new(StuckKits { started, dropped })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &offered_kit(STUCK)).await;
    starts.recv().await.unwrap();
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    tokio::time::timeout(DEADLINE, drops.recv())
        .await
        .expect("the kit's task was aborted")
        .unwrap();
    // The first answer on the new connection is the new kit's.
    send(&mut ws, &offered_kit(FINE)).await;
    let (_, message) = answer(&mut ws).await;
    assert_eq!(message, accepted_kit(FINE));
}

#[tokio::test(start_paused = true)]
async fn a_kit_whose_task_panics_gets_a_warning_and_no_answer_and_the_next_is_taken() {
    let (started, _starts) = mpsc::unbounded_channel();
    let (dropped, _drops) = mpsc::unbounded_channel();
    let mut env = Env::with(Opts {
        offline_kits: Some(Arc::new(StuckKits { started, dropped })),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    send(&mut ws, &offered_kit(PANICS)).await;
    send(&mut ws, &offered_kit(FINE)).await;
    let (_, message) = answer(&mut ws).await;
    assert_eq!(message, accepted_kit(FINE));
    assert_eq!(env.log.warns("an offline kit's task did not finish"), 1);
}

// ---------------------------------------------------------------------------------------------
// Q. The reconciliation (ADR-520 items 2 and 3): which jobs `reconcile` names, and when it goes.

const HELD_RUNNING: &str = "0194f0a2-7c3e-7d11-8a52-000000000001";
const HELD_ENDED: &str = "0194f0a2-7c3e-7d11-8a52-000000000002";
const REPORTED: &str = "0194f0a2-7c3e-7d11-8a52-000000000003";

fn reconcile_text(held: &[&str]) -> String {
    let held: Vec<String> = held.iter().map(|id| format!("\"{id}\"")).collect();
    format!(r#"{{"type":"reconcile","heldJobs":[{}]}}"#, held.join(","))
}

/// The next message, which must be the connection's `reconcile`.
async fn reconcile_of(ws: &mut Ws) -> String {
    match got_any(ws).await.1 {
        Got::Text(text) if text.starts_with(r#"{"type":"reconcile""#) => text,
        other => panic!("the reconcile is next, got {other:?}"),
    }
}

/// Nothing at all arrives within `wait`.
async fn silent(ws: &mut Ws, wait: u64) {
    assert!(
        tokio::time::timeout(secs(wait), ws.next()).await.is_err(),
        "nothing was to be sent"
    );
}

/// The ledger takes three jobs; one has ended and its end is not in the outbox yet, one's end is.
fn take_three_jobs(env: &Env) {
    let ledger = env.ledger.as_ref().expect("the ledger is open");
    let outcomes = env.outcomes.as_ref().expect("the outcome record is open");
    for job in [HELD_RUNNING, HELD_ENDED, REPORTED] {
        ledger.record(job, 1, b"envelope").unwrap();
    }
    for job in [HELD_ENDED, REPORTED] {
        outcomes
            .ended(
                &crate::journal::JobKey {
                    job_id: JobId(job.to_owned()),
                    generation: 1,
                },
                &shared_proto::JobState::Completed,
            )
            .unwrap();
    }
    outcomes
        .reported(&crate::journal::JobKey {
            job_id: JobId(REPORTED.to_owned()),
            generation: 1,
        })
        .unwrap();
}

// Q1: the reconcile names the held jobs, an ended one whose end is not in the outbox among them,
// and goes only once the server has acknowledged every event appended before it was read; the
// next connection sends it again, at once when nothing is left to acknowledge.
#[tokio::test(start_paused = true)]
async fn q1_the_reconcile_names_the_held_jobs_once_the_events_before_it_are_acknowledged() {
    let mut env = Env::new();
    take_three_jobs(&env);
    for state in ["received", "running"] {
        env.append(state).await;
    }
    let (_, mut ws) = env.connected(60).await;
    for seq in [1, 2] {
        let (_, message) = got_any(&mut ws).await;
        let Got::Text(text) = message else {
            panic!("an event is next, got {message:?}");
        };
        assert!(text.contains(&format!(r#""seq":{seq}"#)), "{text}");
    }
    send(&mut ws, &ack(1)).await;
    silent(&mut ws, 5).await;
    send(&mut ws, &ack(2)).await;
    assert_eq!(
        reconcile_of(&mut ws).await,
        reconcile_text(&[HELD_RUNNING, HELD_ENDED])
    );
    silent(&mut ws, 5).await;
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(
        reconcile_of(&mut ws).await,
        reconcile_text(&[HELD_RUNNING, HELD_ENDED])
    );
}

// Q2: an event appended after the held set was read does not hold the reconcile back.
#[tokio::test(start_paused = true)]
async fn q2_an_event_appended_after_the_connection_began_does_not_hold_the_reconcile_back() {
    let mut env = Env::new();
    env.append("received").await;
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(events(&mut ws, 1).await, [1]);
    env.append("running").await;
    assert_eq!(events(&mut ws, 1).await, [2]);
    send(&mut ws, &ack(1)).await;
    assert_eq!(reconcile_of(&mut ws).await, reconcile_text(&[]));
}

// Q3: an agent that holds more jobs than one reconcile names sends none, and says so once.
#[tokio::test(start_paused = true)]
async fn q3_more_held_jobs_than_a_reconcile_names_send_none_and_warn() {
    let mut env = Env::new();
    let ledger = env.ledger.as_ref().expect("the ledger is open");
    for n in 0..=shared_proto::MAX_RECONCILE_HELD_JOBS {
        ledger
            .record(&format!("0194f0a2-7c3e-7d11-8a52-{n:012x}"), 1, b"envelope")
            .unwrap();
    }
    let (_, mut ws) = env.connected(60).await;
    silent(&mut ws, 5).await;
    assert_eq!(
        env.log
            .warns("the agent holds more jobs than one reconcile names"),
        1
    );
}

// Q4: a poisoned ledger may hold a record its index does not list, so no reconcile is sent until
// it has been opened again (ADR-569).
#[tokio::test(start_paused = true)]
async fn q4_a_poisoned_ledger_sends_no_reconcile_until_it_reopens() {
    let write_fails = Arc::new(AtomicBool::new(false));
    let open_fails = Arc::new(AtomicBool::new(false));
    let (write_flag, open_flag) = (Arc::clone(&write_fails), Arc::clone(&open_fails));
    let mut env = Env::with(Opts {
        ledger_probe: Some(Box::new(move |step| {
            let failing = match step {
                crate::outbox::Step::BeforeWrite => write_flag.load(Ordering::SeqCst),
                crate::outbox::Step::AfterRename => open_flag.load(Ordering::SeqCst),
                _ => false,
            };
            if failing {
                return Err(io::Error::other("a scripted failure"));
            }
            Ok(())
        })),
        ..Opts::default()
    });
    let ledger = env.ledger.as_ref().expect("the ledger is open");
    ledger.record(HELD_RUNNING, 1, b"envelope").unwrap();
    write_fails.store(true, Ordering::SeqCst);
    open_fails.store(true, Ordering::SeqCst);
    ledger
        .record(HELD_ENDED, 1, b"envelope")
        .expect_err("the write fails");
    assert!(ledger.is_poisoned());
    let (_, mut ws) = env.connected(60).await;
    silent(&mut ws, 5).await;
    drop(ws);
    write_fails.store(false, Ordering::SeqCst);
    open_fails.store(false, Ordering::SeqCst);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(reconcile_of(&mut ws).await, reconcile_text(&[HELD_RUNNING]));
}

// ---------------------------------------------------------------------------------------------
// S. The capabilities report (ADR-521 item 3): sent after `hello` on every connection, before
// anything else, and again whenever it changes.

fn report(agent_version: &str) -> shared_proto::CapabilitiesReport {
    shared_proto::CapabilitiesReport {
        agent_version: agent_version.to_owned(),
        protocol_version: shared_proto::CONTROL_PROTOCOL_VERSION,
        platform: shared_proto::ReportedPlatform {
            os: shared_proto::ReportedOs::Linux,
            native_arch: "x86_64".to_owned(),
            emulated: false,
            mode: shared_proto::ReportedMode::User,
        },
        workers: Vec::new(),
        vcis: Vec::new(),
        ir_schema_versions: vec![diag_ir::IR_SCHEMA_VERSION],
    }
}

/// The next message, which must be a `capabilities` report; its `agentVersion`.
async fn report_of(ws: &mut Ws) -> String {
    match got_any(ws).await.1 {
        Got::Text(text) if text.starts_with(r#"{"type":"capabilities""#) => {
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            json["agentVersion"].as_str().unwrap().to_owned()
        }
        other => panic!("the capabilities report is next, got {other:?}"),
    }
}

// S1: the report is the first message after `hello`, ahead of the reconcile, and every
// connection sends it again.
#[tokio::test(start_paused = true)]
async fn s1_the_report_goes_first_on_every_connection() {
    let (_tx, reporter) = Reporter::manual(Some(report("1")));
    let mut env = Env::with(Opts {
        capabilities: Some(reporter),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(report_of(&mut ws).await, "1");
    assert_eq!(reconcile_of(&mut ws).await, reconcile_text(&[]));
    drop(ws);
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(report_of(&mut ws).await, "1");
    assert_eq!(reconcile_of(&mut ws).await, reconcile_text(&[]));
}

// S2: a changed report is sent once; one equal to the last sent is not; a report that only
// arrives after `hello` is sent when it does.
#[tokio::test(start_paused = true)]
async fn s2_a_report_is_sent_again_only_when_it_changes() {
    let (tx, reporter) = Reporter::manual(None);
    let mut env = Env::with(Opts {
        capabilities: Some(reporter),
        ..Opts::default()
    });
    let (_, mut ws) = env.connected(60).await;
    assert_eq!(reconcile_of(&mut ws).await, reconcile_text(&[]));
    silent(&mut ws, 5).await;
    tx.send_replace(Some(Arc::new(report("1"))));
    assert_eq!(report_of(&mut ws).await, "1");
    // The same content in a new value: nothing to send.
    tx.send_replace(Some(Arc::new(report("1"))));
    silent(&mut ws, 5).await;
    tx.send_replace(Some(Arc::new(report("2"))));
    assert_eq!(report_of(&mut ws).await, "2");
    // A reporter that is gone leaves the connection as it is.
    drop(tx);
    silent(&mut ws, 5).await;
}

/// The end of the user's Windows session stops the session with Close 1001 (design 6.5,
/// ADR-548): the hidden window is a top-level one, so the session-end broadcast reaches it; it
/// consents to the query and starts nothing then; and `WM_ENDSESSION` with wParam TRUE starts the
/// stop and is held until the stop is done, which the owner says by dropping the window's guard.
#[cfg(windows)]
#[tokio::test(start_paused = true)]
#[expect(
    unsafe_code,
    reason = "the test finds the window and sends it the session-end messages through user32"
)]
async fn f18_the_end_of_the_windows_session_closes_with_1001() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ENDSESSION_LOGOFF, FindWindowExW, GetWindowThreadProcessId, SendMessageW, WM_ENDSESSION,
        WM_QUERYENDSESSION,
    };

    let mut env = Env::new();
    let (_, mut ws) = env.connected(10).await;
    let mut session_end = crate::session_end::SessionEnd::watch().unwrap();
    let window = session_end.window();
    let address = window as isize;
    let logoff = isize::try_from(ENDSESSION_LOGOFF).unwrap();

    // Found among the top-level windows (a message-only window is not), and this process's.
    let class: Vec<u16> = "NekoGurumaAgentSessionEnd\0".encode_utf16().collect();
    let mut found = std::ptr::null_mut();
    loop {
        // SAFETY: a valid class name; a null parent searches the top-level windows.
        found = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                found,
                class.as_ptr(),
                std::ptr::null(),
            )
        };
        assert!(
            !found.is_null(),
            "the session-end window is not a top-level window"
        );
        if found == window {
            break;
        }
    }
    let mut pid = 0;
    // SAFETY: `window` exists until `session_end` is dropped.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    assert_eq!(
        pid,
        std::process::id(),
        "the window belongs to another process"
    );

    // The query alone consents and starts no stop.
    let consent = tokio::task::spawn_blocking(move || {
        // SAFETY: a window of this process; the message carries no pointer.
        unsafe { SendMessageW(address as _, WM_QUERYENDSESSION, 0, logoff) }
    })
    .await
    .unwrap();
    assert_eq!(consent, 1, "the query was not answered with consent");
    // A cancelled end (wParam FALSE) is not held and starts no stop either.
    let cancelled = tokio::task::spawn_blocking(move || {
        let at = std::time::Instant::now();
        // SAFETY: as above.
        unsafe { SendMessageW(address as _, WM_ENDSESSION, 0, logoff) };
        at.elapsed()
    })
    .await
    .unwrap();
    assert!(
        cancelled < crate::session_end::END_WAIT,
        "a cancelled end was held"
    );
    let mut ended = std::pin::pin!(session_end.ended());
    let pending =
        std::future::poll_fn(|cx| Poll::Ready(ended.as_mut().poll(cx).is_pending())).await;
    assert!(pending, "a query or a cancelled end started the stop");

    // The real end starts the stop, and is held until the guard is dropped.
    let held = std::time::Instant::now();
    let end = tokio::task::spawn_blocking(move || {
        // SAFETY: as above.
        unsafe { SendMessageW(address as _, WM_ENDSESSION, 1, logoff) };
        std::time::Instant::now()
    });
    ended.await;
    env.handle.stop();
    close_of(&mut ws, 1001, true).await;
    env.handle.stopped().await;
    assert_eq!(env.status().phase, Phase::Stopped);
    let stopped = std::time::Instant::now();
    assert!(
        !end.is_finished(),
        "WM_ENDSESSION returned before the stop was done"
    );
    drop(session_end);
    let returned = end.await.unwrap();
    assert!(
        returned >= stopped,
        "WM_ENDSESSION returned before the guard was dropped"
    );
    assert!(
        returned - held < crate::session_end::END_WAIT,
        "WM_ENDSESSION was held past the wait"
    );
}
