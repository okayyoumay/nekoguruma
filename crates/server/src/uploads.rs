//! The data channel's four routes (design 5.2, 13.3, 14.3; ADR-493 items 1 to 8, 15 to 23, 29
//! and 30):
//! `POST /api/v1/agent/uploads` (begin), `POST /api/v1/agent/uploads/{uploadId}/parts/{part}`
//! (one part URL), `GET /api/v1/agent/uploads/{uploadId}` (status) and
//! `POST /api/v1/agent/uploads/{uploadId}/complete` (complete).
//!
//! A request is judged in this order, and the first step that applies answers: the request guard
//! (before routing), the method (405), the body (at most [`MAX_BODY`] bytes, 413; within 5 seconds,
//! 408; broken, 400), the shape (400: for begin the JSON object, for the part route the part
//! number, for the other two an empty body), for begin the declared length (413), the bearer token
//! (401 with `WWW-Authenticate: Bearer`), the agent's row (401 and the agent's tokens dropped when
//! it is revoked or missing, 503, 500), the job or the upload (404), the request against the row
//! (400 for a part outside the count, 409, and for begin 409 over [`MAX_UPLOADS`]), the object
//! store (503, 500) and the answer. A job whose details the retention pass has removed, and an
//! upload it is removing, are 404 as unknown ones are (ADR-590).
//!
//! A request that carries `Ngr-Nonce` is judged for it after the shape and, for begin, the
//! declared length (413), and before the token (400 for a nonce or a target the proof cannot
//! take), and every answer sent after the token and
//! the agent's row are judged carries the proof of the answer (ADR-504); a proof that cannot be
//! made is an unproved 503. A request without a nonce is served as before.
//!
//! Every database call is a short transaction of its own, and none is open while the object store
//! is called. The writers of `job_objects` are this module's INSERT (state `open`), begin's
//! replacement of an `open` row of the same agent and another declaration (`open` to `failed`,
//! ADR-526) and the completion task's updates (`open` to `completing`, then one conditional write
//! of the state the store's answer decides, ADR-493 items 6 and 19 to 21), whether a request or
//! the completion pass started the task; the request handlers of the other routes only read. The
//! retention pass of job details moves rows to `removing` and then deletes them
//! ([`crate::job_retention`]).
//!
//! Before the final write of a `result` as `finished`, the task reads the object back and judges it
//! for the dataset ingest; that write runs under the job's row lock and makes the job's dataset
//! when the job has completed ([`crate::datasets`], ADR-583).
//!
//! The completion of an upload is one task per upload in this process (`Uploads::completion`),
//! adopted by the hub so that the stop ends it, which outlives the request that started it: the
//! requests only wait for its outcome (ADR-493 items 20 and 21). The completion pass
//! ([`run_completion_pass`]) starts the same task for the `completing` rows that no request
//! repeats, through the same registry (ADR-493 item 29), and so does the status of an `open` row
//! whose upload the store has lost (ADR-493 item 30). Rows are not written by the cleanup of
//! unfinished uploads ([`crate::upload_cleanup`], ADR-533), which only reads them.
//!
//! Never logged: a token, a body, a digest, an object key, an upload ID, a URL or the text of a
//! database error (the SQLSTATE only).

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::header::{self, HeaderMap};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Value, json};
use shared_crypto::answer::body_digest;
use shared_proto::{JobInstruction, is_canonical_uuid};
use sqlx::PgPool;
use tokio::sync::{oneshot, watch};

use crate::agent_caller::{self, Caller, Refusal};
use crate::answer_proof::{Asked, Prover};
use crate::control::unauthorized;
use crate::datasets::{self, DatasetVerdict, Settled};
use crate::db;
use crate::health::may_log;
use crate::hub::Hub;
use crate::problem::Problem;
use crate::register::{bounded_body_within, closing, is_json};
use crate::session::{Sessions, now};
use crate::storage::{
    MAX_PARTS, MultipartStore, ObjectKey, PART_URL_EXPIRY, Part, StoreError, Upload, UploadId,
    has_digest, read_whole,
};
use crate::upload_cleanup;

/// The begin route's path.
pub const BEGIN_PATH: &str = "/api/v1/agent/uploads";
/// The part URL route's path, as the router and `api/openapi.yaml` write it.
pub const PART_PATH: &str = "/api/v1/agent/uploads/{uploadId}/parts/{part}";
/// The status route's path.
pub const STATUS_PATH: &str = "/api/v1/agent/uploads/{uploadId}";
/// The completion route's path.
pub const COMPLETE_PATH: &str = "/api/v1/agent/uploads/{uploadId}/complete";

/// The largest body of these routes, in bytes; exactly this many pass.
pub const MAX_BODY: usize = 4096;
/// The most uploads a job's generation may start for one kind, the first and every replacement
/// together, in any state but `removing` (ADR-531, ADR-590). The begin that would start one more is refused with 409 and
/// starts nothing.
pub const MAX_UPLOADS: u32 = 8;

/// The most an object may declare: 4 GiB.
pub const MAX_SIZE: u64 = 4 * 1024 * 1024 * 1024;
/// The most a `result` may declare: 64 MiB, the largest the agent's upload ledger takes. The
/// result route holds a result in memory, so begin refuses one it could not serve (ADR-571).
pub const MAX_RESULT_SIZE: u64 = 64 * 1024 * 1024;
/// The size of a part, which is the store's minimum part (ADR-493 item 3). A row keeps the size
/// it was begun with.
pub const PART_BYTES: u64 = 5 * 1024 * 1024;
/// How long a completion request waits for the task before it answers 202 (ADR-493 item 21).
pub const COMPLETE_WAIT: Duration = Duration::from_secs(20);
/// The time between two completion passes; the first runs at the start (ADR-493 item 29).
pub const PASS_PERIOD: Duration = Duration::from_secs(60);
/// The `kind` of a job's result object.
const RESULT_KIND: &str = "result";
/// The `kind` of a job's communication log.
pub(crate) const COMM_LOG_KIND: &str = "commLog";
/// The most `completing` rows one completion pass takes.
const PASS_BATCH: i64 = 100;
/// A failure is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// How many parts an object of `size` bytes has with parts of `part_bytes`: the length divided by
/// the part size, rounded up, and at least 1 (an empty object is one empty part).
pub const fn part_count(size: u64, part_bytes: u64) -> u64 {
    let count = size.div_ceil(part_bytes);
    if count == 0 { 1 } else { count }
}

/// The size of the last part: what remains after the full parts before it. It is `part_bytes` when
/// the size is a multiple of it, and 0 for an empty object.
pub const fn last_part_size(size: u64, part_bytes: u64) -> u64 {
    size - (part_count(size, part_bytes) - 1) * part_bytes
}

// The largest object has at most the store's part limit of parts, and its last part is from 1
// byte to a whole part. A change of a constant that breaks the formula fails the build.
const _: () = {
    assert!(part_count(MAX_SIZE, PART_BYTES) <= MAX_PARTS as u64);
    assert!(part_count(0, PART_BYTES) == 1 && last_part_size(0, PART_BYTES) == 0);
    assert!(last_part_size(MAX_SIZE, PART_BYTES) >= 1);
    assert!(last_part_size(MAX_SIZE, PART_BYTES) <= PART_BYTES);
    assert!(last_part_size(PART_BYTES, PART_BYTES) == PART_BYTES);
    assert!(part_count(PART_BYTES + 1, PART_BYTES) == 2);
    assert!(last_part_size(PART_BYTES + 1, PART_BYTES) == 1);
};

/// What the routes use of the object store, and the part size. `Debug` shows nothing of the store.
#[derive(Clone)]
pub struct Backend {
    store: Option<Arc<dyn MultipartStore>>,
    part_bytes: u64,
    complete_wait: Duration,
    /// The time budget of a document store's body (ADR-500).
    document_body_timeout: Duration,
    pause: Arc<Mutex<Option<Arc<Pause>>>>,
    /// The begin counterpart of `pause`: the next begin that reaches its task is held before the
    /// hub is given it.
    begin_pause: Arc<Mutex<Option<Arc<Pause>>>>,
    pass_period: Duration,
    /// The completion passes that have ended, for a test that must know a pass has run.
    passes: Arc<AtomicUsize>,
    cleanup_period: Duration,
    cleanup_age: Duration,
    /// The cleanup passes that have ended, for a test that must know a pass has run.
    cleanup_passes: Arc<AtomicUsize>,
}

/// The completion tasks of one server, by tenant and upload. The routes' state and the completion
/// pass of that server hold the same one, so that a request and the pass for one upload join one
/// task (ADR-493 item 20); another server has its own.
#[derive(Clone, Default)]
pub struct Completions {
    registry: Registry,
    /// Held while one finished `result` is read back and judged, which bounds the memory that
    /// judging takes to one result at a time (ADR-583).
    judging: Arc<tokio::sync::Mutex<()>>,
}

impl fmt::Debug for Completions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completions").finish_non_exhaustive()
    }
}

/// A request held just before it starts its task (a completion after its read of the row, a begin
/// before the hub adopts its store work), until a test lets it go. Tests only.
#[doc(hidden)]
#[derive(Debug)]
pub struct Pause {
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
}

impl Pause {
    pub fn new() -> Arc<Pause> {
        Arc::new(Pause {
            entered: tokio::sync::Notify::new(),
            gate: tokio::sync::Semaphore::new(0),
        })
    }

    /// Resolves once a request is held.
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    pub fn release(&self) {
        self.gate.add_permits(1000);
    }
}

impl Backend {
    /// The store the routes call (`None`: a server without an object server, whose routes answer
    /// 503 where they need it) and the part size of [`PART_BYTES`].
    pub fn new(store: Option<Arc<dyn MultipartStore>>) -> Backend {
        Backend {
            store,
            part_bytes: PART_BYTES,
            complete_wait: COMPLETE_WAIT,
            document_body_timeout: crate::documents::BODY_TIMEOUT,
            pause: Arc::new(Mutex::new(None)),
            begin_pause: Arc::new(Mutex::new(None)),
            pass_period: PASS_PERIOD,
            passes: Arc::new(AtomicUsize::new(0)),
            cleanup_period: upload_cleanup::CLEANUP_PERIOD,
            cleanup_age: upload_cleanup::UNFINISHED_AGE,
            cleanup_passes: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The store, shared with the document store route (ADR-500).
    pub(crate) fn shared_store(&self) -> Option<Arc<dyn MultipartStore>> {
        self.store.clone()
    }

    pub(crate) fn document_body_timeout(&self) -> Duration {
        self.document_body_timeout
    }

    /// Another time budget for the body of a document store, so that a test sees the 408 without
    /// waiting [`crate::documents::BODY_TIMEOUT`]. Tests only.
    #[doc(hidden)]
    pub fn with_document_body_timeout(mut self, budget: Duration) -> Backend {
        self.document_body_timeout = budget;
        self
    }

    /// Holds the next completion request that needs a task between its read of the row and the
    /// task's start, so that a test can let the task finish in between. Tests only.
    #[doc(hidden)]
    pub fn with_pause(self, pause: Arc<Pause>) -> Backend {
        *self.pause.lock().unwrap_or_else(|e| e.into_inner()) = Some(pause);
        self
    }

    /// Holds the next begin request that reaches its task just before the hub adopts it, so that a
    /// test can begin the server's stop in between. Tests only.
    #[doc(hidden)]
    pub fn with_begin_pause(self, pause: Arc<Pause>) -> Backend {
        *self.begin_pause.lock().unwrap_or_else(|e| e.into_inner()) = Some(pause);
        self
    }

    /// Another wait of a completion request for its task, so that a test sees the 202 without
    /// waiting [`COMPLETE_WAIT`]. Tests only.
    #[doc(hidden)]
    pub fn with_complete_wait(mut self, wait: Duration) -> Backend {
        self.complete_wait = wait;
        self
    }

    /// Another time between two completion passes, so that a test sees a later pass without
    /// waiting [`PASS_PERIOD`]. Tests only.
    #[doc(hidden)]
    pub fn with_completion_pass_period(mut self, period: Duration) -> Backend {
        self.pass_period = period;
        self
    }

    /// How many completion passes have ended, in this backend and its clones. Tests only: a test
    /// that writes `completing` rows by hand waits for the first pass, which runs as the server
    /// starts, before it writes them.
    #[doc(hidden)]
    pub fn completion_passes(&self) -> usize {
        self.passes.load(Ordering::SeqCst)
    }

    /// Another time between two cleanup passes of unfinished uploads, so that a test sees a later
    /// pass without waiting [`upload_cleanup::CLEANUP_PERIOD`]. Tests only.
    #[doc(hidden)]
    pub fn with_cleanup_period(mut self, period: Duration) -> Backend {
        self.cleanup_period = period;
        self
    }

    /// Another age an unfinished upload must reach before the cleanup aborts it, so that a test
    /// needs no 24 hours ([`upload_cleanup::UNFINISHED_AGE`]). Tests only.
    #[doc(hidden)]
    pub fn with_cleanup_age(mut self, age: Duration) -> Backend {
        self.cleanup_age = age;
        self
    }

    /// How many cleanup passes have ended, in this backend and its clones. Tests only.
    #[doc(hidden)]
    pub fn cleanup_passes(&self) -> usize {
        self.cleanup_passes.load(Ordering::SeqCst)
    }

    pub(crate) fn cleanup_period(&self) -> Duration {
        self.cleanup_period
    }

    pub(crate) fn cleanup_age(&self) -> Duration {
        self.cleanup_age
    }

    pub(crate) fn count_cleanup_pass(&self) {
        self.cleanup_passes.fetch_add(1, Ordering::SeqCst);
    }

    /// Another part size, so that a test can send small parts. A size under which the largest
    /// object would pass the store's part limit is refused. Tests only.
    #[doc(hidden)]
    pub fn with_part_bytes(mut self, part_bytes: u64) -> Backend {
        assert!(
            part_bytes > 0 && part_count(MAX_SIZE, part_bytes) <= u64::from(MAX_PARTS),
            "the part size would let an object pass the part limit"
        );
        self.part_bytes = part_bytes;
        self
    }
}

impl Default for Backend {
    fn default() -> Backend {
        Backend::new(None)
    }
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backend")
            .field("store", &self.store.is_some())
            .field("part_bytes", &self.part_bytes)
            .field("complete_wait", &self.complete_wait)
            .finish()
    }
}

/// What a completion came to, which every request that waits for it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The object was read back and matches: the row is `finished`.
    Finished,
    /// A part problem: the row is `open` again and the parts are untouched.
    Open,
    /// The object did not match, or nothing is left of the upload: the row is `failed`.
    Failed,
    /// The store could not say (nothing was written): the row stays `completing`.
    StoreUnavailable,
    DbUnavailable,
    Internal,
    /// The retention pass removed the upload (ADR-590): answered as an unknown one.
    Gone,
}

impl Outcome {
    /// The state the final write gives the row, if the outcome has one.
    fn written_state(self) -> Option<&'static str> {
        match self {
            Outcome::Finished => Some("finished"),
            Outcome::Open => Some("open"),
            Outcome::Failed => Some("failed"),
            _ => None,
        }
    }

    fn answer(self) -> Response {
        match self {
            Outcome::Finished => json_answer(StatusCode::OK, &json!({"state": "finished"})),
            Outcome::Open => Problem::with_state(
                StatusCode::CONFLICT,
                "The upload's parts do not make the object; send them again",
                "open".to_owned(),
            )
            .into_response(),
            Outcome::Failed => Problem::with_state(
                StatusCode::CONFLICT,
                "The upload failed; begin it again",
                "failed".to_owned(),
            )
            .into_response(),
            Outcome::StoreUnavailable => no_store(),
            Outcome::DbUnavailable => problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database is unavailable",
            ),
            Outcome::Internal => problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed"),
            Outcome::Gone => not_found(),
        }
    }

    /// What a row that is already in `state` answers; `None` for `completing`, which a task
    /// verifies, and for a state that does not exist.
    fn of_state(state: &str) -> Option<Outcome> {
        match state {
            "finished" => Some(Outcome::Finished),
            "failed" => Some(Outcome::Failed),
            "open" => Some(Outcome::Open),
            "removing" => Some(Outcome::Gone),
            _ => None,
        }
    }
}

/// The store's answer to `complete` as the outcome (ADR-493 item 19, confirmed against ADR-492
/// item 10): a part problem, which leaves the upload and its parts as they were, returns the
/// row to `open`; a mismatch (the store has already deleted what was left) or an upload that is
/// gone ends it `failed`; anything else says nothing about the object and writes nothing.
fn settle(result: &Result<(), StoreError>) -> Outcome {
    match result {
        Ok(()) => Outcome::Finished,
        Err(
            StoreError::NoParts
            | StoreError::MissingPart { .. }
            | StoreError::PartTooSmall { .. }
            | StoreError::PartsLengthMismatch { .. }
            | StoreError::PartsChanged { .. }
            | StoreError::ObjectTooLarge,
        ) => Outcome::Open,
        Err(
            StoreError::HashMismatch | StoreError::LengthMismatch { .. } | StoreError::NotFound,
        ) => Outcome::Failed,
        Err(StoreError::Random(_)) => Outcome::Internal,
        Err(_) => Outcome::StoreUnavailable,
    }
}

type CompletionKey = (String, String);
type Registry = Arc<Mutex<HashMap<CompletionKey, watch::Receiver<Option<Outcome>>>>>;

/// Removes a completion's registry entry when the task ends, is dropped unpolled, or panics.
struct Registered {
    registry: Registry,
    key: CompletionKey,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        registry.remove(&self.key);
    }
}

/// Why the download route warns; each reason has its own log gate.
#[derive(Clone, Copy)]
pub(crate) enum DownloadWarning {
    /// The database is unavailable (503).
    Unavailable,
    /// A statement failed in this code (500).
    Internal,
    /// The object store failed.
    Store,
    /// A stored job instruction does not decode.
    Undecodable,
    /// A named object has no row (a caller can make this happen at will).
    NoRow,
    /// A stored object key does not parse.
    BadKey,
}

type Gate = Mutex<Option<Instant>>;

/// The download route's log gates, one per reason so that a flood of one cannot silence another,
/// and none of them the upload routes'.
#[derive(Default)]
struct DownloadGates {
    unavailable: Gate,
    internal: Gate,
    store: Gate,
    undecodable: Gate,
    no_row: Gate,
    bad_key: Gate,
}

impl DownloadGates {
    fn of(&self, reason: DownloadWarning) -> &Gate {
        match reason {
            DownloadWarning::Unavailable => &self.unavailable,
            DownloadWarning::Internal => &self.internal,
            DownloadWarning::Store => &self.store,
            DownloadWarning::Undecodable => &self.undecodable,
            DownloadWarning::NoRow => &self.no_row,
            DownloadWarning::BadKey => &self.bad_key,
        }
    }
}

/// The state of the routes.
#[derive(Clone)]
pub struct Uploads {
    pool: PgPool,
    sessions: Sessions,
    backend: Backend,
    prover: Arc<Prover>,
    gate: Arc<Mutex<Option<Instant>>>,
    download_gates: Arc<DownloadGates>,
    completer: Completer,
}

impl std::fmt::Debug for Uploads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uploads").finish_non_exhaustive()
    }
}

impl Uploads {
    pub(crate) fn new(
        pool: PgPool,
        sessions: Sessions,
        backend: Backend,
        hub: Hub,
        prover: Arc<Prover>,
        completions: Completions,
    ) -> Uploads {
        let completer = Completer::new(pool.clone(), hub, completions);
        Uploads {
            pool,
            sessions,
            backend,
            prover,
            gate: Arc::new(Mutex::new(None)),
            download_gates: Arc::default(),
            completer,
        }
    }

    fn warn(&self, what: &str, why: &str) {
        if may_log(&self.gate, now(), LOG_EVERY) {
            tracing::warn!(why, "upload route: {what}");
        }
    }

    /// The warning of the download route, which shares this state but has a gate of its own for
    /// each reason: a caller that makes one reason warn cannot hide another's or the upload
    /// routes'.
    pub(crate) fn warn_download(&self, reason: DownloadWarning, what: &str, why: &str) {
        if may_log(self.download_gates.of(reason), now(), LOG_EVERY) {
            tracing::warn!(why, "download route: {what}");
        }
    }

    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// The signer of the answer proofs (ADR-504).
    pub(crate) fn prover(&self) -> &Prover {
        &self.prover
    }

    /// The object store of the backend, if the server has one.
    pub(crate) fn store(&self) -> Option<&dyn MultipartStore> {
        self.backend.store.as_deref()
    }
}

/// Who starts a completion task, which decides how the task begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// A request: the task moves an `open` row to `completing` itself.
    Request,
    /// The pass: the task only resumes a row that is still `completing`, since the pass read it
    /// so a while ago and a request may have moved it on since (ADR-493 item 29).
    Pass,
}

/// Why the completion warns; each reason has its own log gate, so that a flood of one cannot
/// silence another.
#[derive(Clone, Copy)]
enum CompletionWarning {
    /// A database call failed.
    Database,
    /// The object store failed to complete an upload.
    Store,
    /// The pass could not read the rows.
    Read,
    /// A stored upload does not parse.
    Unparsable,
    /// A finished result could not be read back to be judged.
    Judge,
    /// A finished result makes no dataset.
    NotIngestible,
}

#[derive(Default)]
struct CompletionGates {
    database: Gate,
    store: Gate,
    read: Gate,
    unparsable: Gate,
    judge: Gate,
    not_ingestible: Gate,
}

impl CompletionGates {
    fn of(&self, reason: CompletionWarning) -> &Gate {
        match reason {
            CompletionWarning::Database => &self.database,
            CompletionWarning::Store => &self.store,
            CompletionWarning::Read => &self.read,
            CompletionWarning::Unparsable => &self.unparsable,
            CompletionWarning::Judge => &self.judge,
            CompletionWarning::NotIngestible => &self.not_ingestible,
        }
    }
}

/// The part of the routes' state that runs completions: the completion route's requests and the
/// completion pass each hold one, and they share the server's registry, so that one upload has
/// one task in this process whoever asks (ADR-493 item 20).
#[derive(Clone)]
struct Completer {
    pool: PgPool,
    hub: Hub,
    completions: Completions,
    gates: Arc<CompletionGates>,
}

impl Completer {
    fn new(pool: PgPool, hub: Hub, completions: Completions) -> Completer {
        Completer {
            pool,
            hub,
            completions,
            gates: Arc::default(),
        }
    }

    fn warn(&self, reason: CompletionWarning, what: &str, why: &str) {
        if may_log(self.gates.of(reason), now(), LOG_EVERY) {
            tracing::warn!(why, "upload completion: {what}");
        }
    }

    fn db_failure_outcome(&self, error: &sqlx::Error) -> Outcome {
        let (outcome, what, why) = classify_db_failure(error);
        self.warn(CompletionWarning::Database, what, &why);
        outcome
    }

    /// The outcome of the completion of upload `id`, which a task of this process runs: the
    /// running one's, else a new one that the hub adopts (ADR-493 item 20). The registry's lock is
    /// not held while the hub is called. A task the pass starts for a row that is no longer
    /// `completing` ends with no outcome when the row is `open` (a request that joined it answers
    /// 503 and repeats), and with the row's state as the outcome when it is `finished` or `failed`.
    fn completion(
        &self,
        start: Start,
        tenant: &str,
        id: &str,
        store: Arc<dyn MultipartStore>,
        job: CompletionJob,
    ) -> watch::Receiver<Option<Outcome>> {
        let key = (tenant.to_owned(), id.to_owned());
        let (sender, receiver) = {
            let mut registry = self
                .completions
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(running) = registry.get(&key) {
                return running.clone();
            }
            let (sender, receiver) = watch::channel(None);
            registry.insert(key.clone(), receiver.clone());
            (sender, receiver)
        };
        // Built here, not in the task: a future the hub drops without polling (it is stopping)
        // still removes the entry, and a closed channel tells the waiters.
        let registered = Registered {
            registry: Arc::clone(&self.completions.registry),
            key,
        };
        let mut stopping = self.hub.stopping();
        let u = self.clone();
        let tenant = tenant.to_owned();
        let id = id.to_owned();
        self.hub.adopt(async move {
            let registered = registered;
            tokio::select! {
                // The stop ends the task at once; the row stays as it is and the next request
                // or pass resumes (ADR-493 items 22 and 29).
                _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => {}
                outcome = u.run_completion(start, &tenant, &id, store.as_ref(), &job) => {
                    // The entry goes before the outcome is published, so a request that
                    // starts after a waiter saw the outcome finds no stale entry.
                    drop(registered);
                    if let Some(outcome) = outcome {
                        let _ = sender.send(Some(outcome));
                    }
                }
            }
        });
        receiver
    }

    /// The completion itself: the compare-and-set to `completing` (a pass's task checks that the
    /// row is `completing` instead), the store's `complete` and one conditional write of the
    /// result, each database call a transaction of its own. `None` ends the task with no outcome.
    async fn run_completion(
        &self,
        start: Start,
        tenant: &str,
        id: &str,
        store: &dyn MultipartStore,
        job: &CompletionJob,
    ) -> Option<Outcome> {
        match start {
            Start::Request => {
                match transition(&self.pool, tenant, id, "open", "completing").await {
                    Err(error) => return Some(self.db_failure_outcome(&error)),
                    Ok(true) => {}
                    // Another task (or an earlier request) moved the row on: a `completing` row is
                    // verified, any other state is the answer.
                    Ok(false) => match self.state_outcome(tenant, id).await {
                        Ok(Some(outcome)) | Err(outcome) => return Some(outcome),
                        Ok(None) => {}
                    },
                }
            }
            Start::Pass => match self.state_outcome(tenant, id).await {
                Ok(None) => {}
                // A request completed the row with a part problem since the pass read it: the
                // row is the agent's again, and the pass does not take it back.
                Ok(Some(Outcome::Open)) => return None,
                Ok(Some(outcome)) | Err(outcome) => return Some(outcome),
            },
        }
        let result = store.complete(&job.upload, job.sha256, job.size).await;
        let outcome = settle(&result);
        if let Err(error) = &result
            && outcome != Outcome::Open
            && outcome != Outcome::Failed
        {
            self.warn(
                CompletionWarning::Store,
                "the object store failed to complete an upload",
                &error.to_string(),
            );
        }
        let Some(to) = outcome.written_state() else {
            return Some(outcome);
        };
        let written = if outcome == Outcome::Finished && job.kind == RESULT_KIND {
            let verdict = match self.judge(tenant, store, job).await {
                Ok(verdict) => verdict,
                // Nothing is written: the row stays `completing`.
                Err(outcome) => return Some(outcome),
            };
            finish_result(&self.pool, tenant, id, &job.job_id, verdict).await
        } else {
            transition(&self.pool, tenant, id, "completing", to).await
        };
        Some(match written {
            Err(error) => self.db_failure_outcome(&error),
            Ok(true) => outcome,
            // The row left `completing` meanwhile: the state it is in is the answer.
            Ok(false) => match self.state_outcome(tenant, id).await {
                Ok(Some(outcome)) | Err(outcome) => outcome,
                Ok(None) => Outcome::StoreUnavailable,
            },
        })
    }

    /// What the finished `result` object is to the dataset ingest (ADR-583): read back, checked
    /// against its row and judged, or `None` for one the server does not judge. `Err` is the
    /// outcome of a read that failed, after which nothing is written.
    async fn judge(
        &self,
        tenant: &str,
        store: &dyn MultipartStore,
        job: &CompletionJob,
    ) -> Result<Option<DatasetVerdict>, Outcome> {
        if job.size > MAX_RESULT_SIZE {
            self.warn(
                CompletionWarning::NotIngestible,
                "a result is too large to be ingested",
                &format!("job {}: {} bytes", job.job_id, job.size),
            );
            return Ok(None);
        }
        match job_kind(&self.pool, tenant, &job.job_id).await {
            Err(error) => return Err(self.db_failure_outcome(&error)),
            Ok(kind) if kind.as_deref() == Some("identify") => return Ok(None),
            Ok(_) => {}
        }
        let slot = Arc::clone(&self.completions.judging).lock_owned().await;
        let bytes = read_whole(store, &job.upload.key, job.size, Vec::new(), 0)
            .await
            .map_err(|error| {
                self.warn(
                    CompletionWarning::Judge,
                    "a finished result could not be read back",
                    &format!("job {}: {error}", job.job_id),
                );
                Outcome::StoreUnavailable
            })?;
        let digest = job.sha256;
        // Hashing and parsing up to 64 MiB is CPU work: off the runtime's threads. The slot goes
        // with the buffer, so a stop meanwhile does not free it while the bytes are held.
        let judged = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            has_digest(&bytes, &digest).then(|| datasets::judge(&bytes))
        })
        .await;
        match judged {
            Ok(Some((verdict, cause))) => {
                if let Some(cause) = cause {
                    self.warn(
                        CompletionWarning::NotIngestible,
                        "a result makes no dataset",
                        &format!("job {}: {cause}", job.job_id),
                    );
                }
                Ok(Some(verdict))
            }
            Ok(None) => {
                self.warn(
                    CompletionWarning::Judge,
                    "a finished result could not be read back",
                    &format!("job {}: the SHA-256 differs", job.job_id),
                );
                Err(Outcome::StoreUnavailable)
            }
            Err(error) => {
                self.warn(
                    CompletionWarning::Judge,
                    "a finished result could not be judged",
                    &format!("job {}: {error}", job.job_id),
                );
                Err(Outcome::Internal)
            }
        }
    }

    /// The outcome a row's current state answers: `Ok(None)` for `completing`.
    async fn state_outcome(&self, tenant: &str, id: &str) -> Result<Option<Outcome>, Outcome> {
        match row_state(&self.pool, tenant, id).await {
            Err(error) => Err(self.db_failure_outcome(&error)),
            Ok(None) => Ok(Some(Outcome::Gone)),
            Ok(Some(state)) => Ok(Outcome::of_state(&state)),
        }
    }

    /// One completion pass: the oldest `completing` rows of every tenant, each completed in turn
    /// by the same task a request would start (or joined to the one that runs). A row whose
    /// stored values do not parse is skipped and stays `completing`. A task that ends without an
    /// outcome (a panic, or a row a request moved on) leaves its row to the next pass and the pass
    /// goes on with the next row; the stop ends it.
    async fn pass(&self, store: &Arc<dyn MultipartStore>) {
        let rows = match completing_rows(&self.pool).await {
            Ok(rows) => rows,
            Err(error) => {
                // The SQLSTATE only: the outcome of the classification is not needed.
                let (_, _, why) = classify_db_failure(&error);
                self.warn(
                    CompletionWarning::Read,
                    "the completion pass could not read the uploads",
                    &why,
                );
                return;
            }
        };
        let stopping = self.hub.stopping();
        for (tenant, row) in rows {
            let Some((row, job)) = row.and_then(|row| {
                let job = row.completion_job()?;
                Some((row, job))
            }) else {
                self.warn(
                    CompletionWarning::Unparsable,
                    "a stored upload does not parse",
                    "",
                );
                continue;
            };
            let mut outcome =
                self.completion(Start::Pass, &tenant, &row.id, Arc::clone(store), job);
            // No outcome: the task ended without one. The stop ends the pass; anything else
            // (a panic, a row that is `open` again) leaves the row and goes on.
            if outcome.wait_for(|outcome| outcome.is_some()).await.is_err() && *stopping.borrow() {
                return;
            }
        }
    }
}

/// Runs the completion pass until the stop: one pass at the start, then one every
/// [`PASS_PERIOD`] (the backend's), which takes the `completing` rows that no request repeats
/// (ADR-493 item 29). It ends at once when the backend has no store, and when the stop begins, in
/// its wait and in its work alike, since `Server::run` waits for the hub's task set to empty.
pub(crate) async fn run_completion_pass(
    pool: PgPool,
    hub: Hub,
    backend: Backend,
    completions: Completions,
) {
    let Some(store) = backend.shared_store() else {
        return;
    };
    let completer = Completer::new(pool, hub.clone(), completions);
    let mut stopping = hub.stopping();
    // A tick missed because the pass was slow gives one pass, not a burst.
    let mut ticks = tokio::time::interval(backend.pass_period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => return,
            _ = ticks.tick() => {}
        }
        tokio::select! {
            _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => return,
            () = completer.pass(&store) => {
                backend.passes.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// The `completing` rows of every tenant, oldest first, at most [`PASS_BATCH`], in one short read.
/// The row is `None` when its stored numbers do not fit.
async fn completing_rows(pool: &PgPool) -> Result<Vec<(String, Option<Row>)>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let raw: Vec<TenantRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT tenant_id::text, {ROW_COLUMNS} FROM job_objects WHERE state = 'completing' \
         ORDER BY created_at, id LIMIT {PASS_BATCH}"
    )))
    .fetch_all(&mut *tx)
    .await?;
    Ok(raw
        .into_iter()
        .map(
            |(tenant, id, agent, key, upload, part, size, digest, state, job, kind, verdict)| {
                let row = (
                    id, agent, key, upload, part, size, digest, state, job, kind, verdict,
                );
                (tenant, Row::from_raw(row))
            },
        )
        .collect())
}

/// What the completion task needs of the row.
struct CompletionJob {
    job_id: String,
    kind: String,
    upload: Upload,
    sha256: [u8; 32],
    size: u64,
}

// ---------------------------------------------------------------------------------------------
// Answers

pub(crate) fn json_answer(status: StatusCode, value: &Value) -> Response {
    let mut response = (status, value.to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn problem(status: StatusCode, title: &'static str) -> Response {
    Problem::new(status, title).into_response()
}

fn not_found() -> Response {
    problem(StatusCode::NOT_FOUND, "No such upload")
}

fn bad_request(title: &'static str) -> Response {
    problem(StatusCode::BAD_REQUEST, title)
}

fn db_failure(u: &Uploads, error: &sqlx::Error) -> Response {
    db_failure_outcome(u, error).answer()
}

fn db_failure_outcome(u: &Uploads, error: &sqlx::Error) -> Outcome {
    let (outcome, what, why) = classify_db_failure(error);
    u.warn(what, &why);
    outcome
}

/// The outcome of a failed statement, with what to warn and why (the SQLSTATE at most).
fn classify_db_failure(error: &sqlx::Error) -> (Outcome, &'static str, String) {
    match db::failure(error) {
        db::Failure::Unavailable(why) => {
            (Outcome::DbUnavailable, "the database is unavailable", why)
        }
        db::Failure::Internal(why) => (Outcome::Internal, "a statement failed", why),
    }
}

fn store_failure(u: &Uploads, error: &StoreError) -> Response {
    // The store's messages are fixed text: no key, URL or upload ID.
    u.warn("the object store failed", &error.to_string());
    store_error_response(error)
}

/// The answer for a failed store call: 500 for a store without randomness, else 503. Shared by
/// the data channel and the document store.
pub(crate) fn store_error_response(error: &StoreError) -> Response {
    match error {
        StoreError::Random(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed"),
        _ => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "The object store is unavailable",
        ),
    }
}

/// A stored key, upload ID or digest that does not parse is the server's fault.
fn unparsable(u: &Uploads) -> Response {
    u.warn("a stored upload does not parse", "");
    problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed")
}

fn no_store() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "The object store is unavailable",
    )
}

// ---------------------------------------------------------------------------------------------
// The database

/// A row of `job_objects` as the routes read it.
struct Row {
    id: String,
    agent_id: String,
    storage_key: String,
    upload_id: String,
    part_bytes: u64,
    size_bytes: u64,
    digest: String,
    state: String,
    job_id: String,
    kind: String,
    /// What the server made of a finished `result` (ADR-583).
    verdict: Option<String>,
}

type RawRow = (
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
);
/// A [`RawRow`] with its tenant in front.
type TenantRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
);

const ROW_COLUMNS: &str = "id::text, agent_id::text, storage_key, upload_id, part_bytes, \
     size_bytes, digest, state, job_id::text, kind, verdict";

impl Row {
    fn from_raw(raw: RawRow) -> Option<Row> {
        Some(Row {
            id: raw.0,
            agent_id: raw.1,
            storage_key: raw.2,
            upload_id: raw.3,
            part_bytes: u64::try_from(raw.4).ok().filter(|b| *b > 0)?,
            size_bytes: u64::try_from(raw.5).ok()?,
            digest: raw.6,
            state: raw.7,
            job_id: raw.8,
            kind: raw.9,
            verdict: raw.10,
        })
    }

    fn count(&self) -> u64 {
        part_count(self.size_bytes, self.part_bytes)
    }

    /// What a begin of `declared` by `agent` makes of this row (ADR-526).
    fn verdict(&self, agent: &str, declared: &Declared) -> Verdict {
        if self.agent_id != agent {
            return Verdict::Conflict;
        }
        if self.size_bytes == declared.size && self.digest == declared.digest {
            return Verdict::Same;
        }
        match self.state.as_str() {
            "finished" => Verdict::Conflict,
            "open" => Verdict::Replace,
            _ => Verdict::Repeat,
        }
    }

    fn answer(&self, status: StatusCode) -> Response {
        json_answer(
            status,
            &json!({
                "uploadId": self.id,
                "partBytes": self.part_bytes,
                "partCount": self.count(),
                "state": self.state,
            }),
        )
    }

    /// What the completion task needs of the row; `None` when the stored digest or the store's
    /// handle does not parse, which is the server's fault.
    fn completion_job(&self) -> Option<CompletionJob> {
        Some(CompletionJob {
            job_id: self.job_id.clone(),
            kind: self.kind.clone(),
            upload: self.upload()?,
            sha256: parse_sha256(&self.digest)?,
            size: self.size_bytes,
        })
    }

    /// The row's store handle. A row that does not parse is the server's fault.
    fn upload(&self) -> Option<Upload> {
        Some(Upload {
            key: ObjectKey::parse(&self.storage_key).ok()?,
            id: UploadId::parse(&self.upload_id).ok()?,
        })
    }
}

/// What a begin makes of the live row that holds its job, generation and kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The row is the declaration: answered from the row (200).
    Same,
    /// Another agent's row, or a stored log of another declaration, which is never replaced (409).
    Conflict,
    /// Another declaration that is being completed: the caller repeats later (503).
    Repeat,
    /// An `open` row of the same agent and another declaration: the begin gives it up.
    Replace,
}

enum JobLookup {
    /// No job of that ID belongs to the agent, or the retention pass has removed its details.
    NoJob,
    /// The stored instruction does not decode.
    Undecodable,
    /// The job's generation is not the one declared.
    OtherGeneration,
    /// A communication log no operator asked this agent for (design 8.11, ADR-508): answered as
    /// an unknown job.
    NotRequested,
    /// The begin would start an upload over [`MAX_UPLOADS`] for the job, generation and kind.
    OverCap,
    Found(Option<Box<Row>>),
}

/// What the job's stored instruction is, for the routes that judge a job by it.
pub(crate) enum StoredInstruction {
    /// No job of that ID belongs to the agent.
    NoJob,
    /// The stored instruction does not decode.
    Undecodable,
    /// The job's VIN was deleted, and its instruction with it (ADR-604).
    Redacted,
    Instruction(Box<JobInstruction>),
}

/// The decoded instruction of the agent's job, read in the caller's transaction. The server wrote
/// the envelope, so its signature is not checked again.
pub(crate) async fn stored_instruction(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    job: &str,
    agent: &str,
) -> Result<StoredInstruction, sqlx::Error> {
    let signed: Option<(Option<Vec<u8>>,)> = sqlx::query_as(
        "SELECT signed_job FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid \
         AND agent_id = $3::uuid",
    )
    .bind(tenant)
    .bind(job)
    .bind(agent)
    .fetch_optional(tx)
    .await?;
    let Some((signed,)) = signed else {
        return Ok(StoredInstruction::NoJob);
    };
    let Some(signed) = signed else {
        return Ok(StoredInstruction::Redacted);
    };
    Ok(
        decode_instruction(&signed).map_or(StoredInstruction::Undecodable, |i| {
            StoredInstruction::Instruction(Box::new(i))
        }),
    )
}

/// The instruction a stored `signed_job` holds, or `None` when it does not decode. The server
/// wrote the envelope, so its signature is not checked again.
pub(crate) fn decode_instruction(signed: &[u8]) -> Option<JobInstruction> {
    let envelope = shared_crypto::instruction::Envelope::split(signed).ok()?;
    JobInstruction::decode(envelope.payload()).ok()
}

/// The instruction's ownership generation of the job, then the row that holds the declaration, in
/// one transaction.
async fn lookup_job(
    pool: &PgPool,
    tenant: &str,
    agent: &str,
    declared: &Declared,
) -> Result<JobLookup, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let instruction = match stored_instruction(&mut tx, tenant, &declared.job_id, agent).await? {
        StoredInstruction::NoJob | StoredInstruction::Redacted => return Ok(JobLookup::NoJob),
        StoredInstruction::Undecodable => return Ok(JobLookup::Undecodable),
        StoredInstruction::Instruction(instruction) => instruction,
    };
    if instruction.ownership_generation != declared.generation {
        return Ok(JobLookup::OtherGeneration);
    }
    // Before the store is called; the insert asks again under the job's row lock.
    if job_removed(&mut tx, tenant, &declared.job_id, agent, JobLock::None).await? {
        return Ok(JobLookup::NoJob);
    }
    let row = declared_row(&mut tx, tenant, declared).await?;
    // A live row is answered whatever the request's state is now: a repeated begin of an upload
    // in flight must not meet a refusal or an expiry that came after it started (a row begun
    // before migration 0016 has no request and is answered the same way). A row that this begin
    // would replace is not answered but given up, and the request admits that as it admits a new
    // upload (ADR-526).
    let needs_request = row
        .as_ref()
        .is_none_or(|row| row.verdict(agent, declared) == Verdict::Replace);
    if needs_request
        && declared.kind == COMM_LOG_KIND
        && !is_requested(&mut tx, tenant, agent, declared).await?
    {
        return Ok(JobLookup::NotRequested);
    }
    // The cap counts only for a begin that would start an upload. This read spares the store a
    // begin that is over it already; the insert judges the cap again under the slot's lock, which
    // is what holds it against a racing begin (ADR-531). A live row that appeared or changed since
    // the read above is not judged here: the begin goes on, and the insert or the replacement
    // meets that row and answers by it.
    if needs_request {
        let slot = slot_uploads(&mut tx, tenant, declared).await?;
        if slot.live == row.as_ref().map(|r| r.id.clone()) && slot.over_cap() {
            return Ok(JobLookup::OverCap);
        }
    }
    Ok(JobLookup::Found(row.map(Box::new)))
}

/// Whether the agent has a request for the declared job's communication log at the declared
/// generation that admits a begin: a row in state `requested` (not yet answered), `accepted`
/// (the agent has queued the log and may begin before its answer is applied) or `expired` (the
/// server stopped asking, but an agent that queued the log just before, or whose answer was
/// lost, may still send it). A `refused` row admits nothing.
async fn is_requested(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    agent: &str,
    declared: &Declared,
) -> Result<bool, sqlx::Error> {
    let generation = db::bigint(declared.generation)?;
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM comm_log_requests WHERE tenant_id = $1::uuid \
         AND job_id = $2::uuid AND generation = $3 AND agent_id = $4::uuid \
         AND state <> 'refused')",
    )
    .bind(tenant)
    .bind(&declared.job_id)
    .bind(generation)
    .bind(agent)
    .fetch_one(tx)
    .await
}

/// The SQL condition, as a string literal, for a `job_objects` row (named by `$alias`) that is
/// live: any state but `failed` and `removing` (a row the retention pass is deleting, ADR-590).
/// The begin gate ([`live_row`]), the delivery of a log request ([`crate::comm_log_requests`]) and
/// the cleanup of unfinished uploads ([`crate::upload_cleanup`]) judge a stored object by it
/// (ADR-397), as does the partial index `job_objects_live`.
macro_rules! live_state {
    ($alias:literal) => {
        concat!($alias, ".state NOT IN ('failed','removing')")
    };
}
pub(crate) use live_state;

/// The declared job, generation and kind as one statement reads them: how many uploads they have
/// started (rows in any state but `removing`, which count no more) and the ID of the live row, if any.
struct Slot {
    started: i64,
    live: Option<String>,
}

impl Slot {
    fn over_cap(&self) -> bool {
        self.started >= i64::from(MAX_UPLOADS)
    }
}

async fn slot_uploads(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    declared: &Declared,
) -> Result<Slot, sqlx::Error> {
    let generation = db::bigint(declared.generation)?;
    let (started, live): (i64, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FILTER (WHERE state <> 'removing'), \
             (array_agg(id::text) FILTER (WHERE {}))[1] FROM job_objects \
         WHERE tenant_id = $1::uuid AND job_id = $2::uuid AND generation = $3 AND kind = $4",
        live_state!("job_objects")
    )))
    .bind(tenant)
    .bind(&declared.job_id)
    .bind(generation)
    .bind(declared.kind)
    .fetch_one(tx)
    .await?;
    Ok(Slot { started, live })
}

/// The [`live_row`] of the declaration's job, generation and kind.
async fn declared_row(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    declared: &Declared,
) -> Result<Option<Row>, sqlx::Error> {
    live_row(
        tx,
        tenant,
        &declared.job_id,
        declared.generation,
        declared.kind,
    )
    .await
}

/// The live row ([`live_state!`]) of the job, generation and kind.
async fn live_row(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    job: &str,
    generation: u64,
    kind: &str,
) -> Result<Option<Row>, sqlx::Error> {
    let generation = db::bigint(generation)?;
    let raw: Option<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM job_objects WHERE tenant_id = $1::uuid AND job_id = $2::uuid \
         AND generation = $3 AND kind = $4 AND {}",
        live_state!("job_objects")
    )))
    .bind(tenant)
    .bind(job)
    .bind(generation)
    .bind(kind)
    .fetch_optional(tx)
    .await?;
    Ok(raw.and_then(Row::from_raw))
}

/// An uploaded object whose completion was verified, as its row names it.
pub(crate) struct FinishedObject {
    pub(crate) storage_key: String,
    pub(crate) size: u64,
    pub(crate) digest: String,
    /// What the completion judged it to be, if it judged it (ADR-583).
    pub(crate) verdict: Option<String>,
}

/// The `result` object of the job's ownership generation, if its upload is `finished`.
pub(crate) async fn finished_result(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    job: &str,
    generation: u64,
) -> Result<Option<FinishedObject>, sqlx::Error> {
    finished_object(tx, tenant, job, generation, RESULT_KIND).await
}

/// The object of `kind` of the job's ownership generation, if its upload is `finished`.
pub(crate) async fn finished_object(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    job: &str,
    generation: u64,
    kind: &str,
) -> Result<Option<FinishedObject>, sqlx::Error> {
    let row = live_row(tx, tenant, job, generation, kind).await?;
    Ok(row
        .filter(|row| row.state == "finished")
        .map(|row| FinishedObject {
            storage_key: row.storage_key,
            size: row.size_bytes,
            digest: row.digest,
            verdict: row.verdict,
        }))
}

/// Why [`insert_row`] failed. The two differ in what is known of the row: a failed statement (or
/// one that never ran) left nothing, while a failed commit may have committed, the answer lost.
enum InsertFailure {
    Statement(sqlx::Error),
    Commit(sqlx::Error),
}

/// Inserts the row as `open`, unless the retention pass has removed the job's details (ADR-590):
/// the job's row is held shared until the commit, so that the pass's batch waits for the insert or
/// the insert sees its mark. The conflict is the partial unique index's: a live row already holds
/// the declaration, which `DO NOTHING` answers as no row, whatever the
/// concurrent transaction's progress (READ COMMITTED waits for it to end). `Some` is the new ID.
async fn insert_row(
    pool: &PgPool,
    tenant: &str,
    agent: &str,
    declared: &Declared,
    upload: &Upload,
    part_bytes: u64,
) -> Result<Inserted, InsertFailure> {
    insert_statement(pool, tenant, agent, declared, upload, part_bytes).await
}

async fn insert_statement(
    pool: &PgPool,
    tenant: &str,
    agent: &str,
    declared: &Declared,
    upload: &Upload,
    part_bytes: u64,
) -> Result<Inserted, InsertFailure> {
    use InsertFailure::{Commit, Statement};
    let generation = db::bigint(declared.generation).map_err(Statement)?;
    let part_bytes = db::bigint(part_bytes).map_err(Statement)?;
    let size = db::bigint(declared.size).map_err(Statement)?;
    let mut tx = pool.begin().await.map_err(Statement)?;
    db::statement_timeouts(&mut tx).await.map_err(Statement)?;
    // The slot's lock, held to the end of the transaction, orders the inserts of one job,
    // generation and kind, so the count below sees every row an earlier insert committed and the
    // slot never starts more than `MAX_UPLOADS` uploads (ADR-531). Two slots whose names hash
    // alike only wait for each other.
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended( \
             'job_objects:' || $1 || ':' || $2 || ':' || $3::text || ':' || $4, 0))",
    )
    .bind(tenant)
    .bind(&declared.job_id)
    .bind(generation)
    .bind(declared.kind)
    .execute(&mut *tx)
    .await
    .map_err(Statement)?;
    // No object is admitted for a job that no later pass would visit.
    if job_removed(&mut tx, tenant, &declared.job_id, agent, JobLock::Shared)
        .await
        .map_err(Statement)?
    {
        return Ok(Inserted::Removed);
    }
    // A live row means the insert below meets it and changes nothing, and the request is
    // answered by that row (the same declaration's 200 among them), never by the cap.
    let slot = slot_uploads(&mut tx, tenant, declared)
        .await
        .map_err(Statement)?;
    if slot.live.is_none() && slot.over_cap() {
        return Ok(Inserted::OverCap);
    }
    let id: Option<(String,)> = sqlx::query_as(concat!(
        "INSERT INTO job_objects (tenant_id, id, job_id, generation, kind, agent_id, storage_key, \
             upload_id, part_bytes, size_bytes, digest, state) \
         VALUES ($1::uuid, gen_random_uuid(), $2::uuid, $3, $4, $5::uuid, $6, $7, $8, $9, $10, 'open') \
         ON CONFLICT (tenant_id, job_id, generation, kind) WHERE ",
        live_state!("job_objects"),
        " DO NOTHING RETURNING id::text"
    ))
    .bind(tenant)
    .bind(&declared.job_id)
    .bind(generation)
    .bind(declared.kind)
    .bind(agent)
    .bind(upload.key.as_str())
    .bind(upload.id.expose())
    .bind(part_bytes)
    .bind(size)
    .bind(&declared.digest)
    .fetch_optional(&mut *tx)
    .await
    .map_err(Statement)?;
    tx.commit().await.map_err(Commit)?;
    Ok(id.map_or(Inserted::Taken, |(id,)| Inserted::Row(id)))
}

/// What [`insert_row`] made of the slot.
enum Inserted {
    /// The new row's ID.
    Row(String),
    /// Another request's live row holds the slot: nothing was inserted.
    Taken,
    /// The slot has started [`MAX_UPLOADS`] uploads: nothing was inserted.
    OverCap,
    /// The retention pass has removed the job's details: nothing was inserted.
    Removed,
}

/// Whether [`job_removed`] holds the job's row until the transaction ends.
#[derive(Clone, Copy)]
enum JobLock {
    None,
    Shared,
}

/// Whether the retention pass has removed the details of the agent's job (ADR-590); `true` for a
/// job that is not there.
async fn job_removed(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    job: &str,
    agent: &str,
    lock: JobLock,
) -> Result<bool, sqlx::Error> {
    macro_rules! mark {
        () => {
            "SELECT details_removed_at IS NOT NULL FROM jobs WHERE tenant_id = $1::uuid \
             AND id = $2::uuid AND agent_id = $3::uuid"
        };
    }
    let removed: Option<bool> = sqlx::query_scalar(match lock {
        JobLock::None => mark!(),
        JobLock::Shared => concat!(mark!(), " FOR SHARE"),
    })
    .bind(tenant)
    .bind(job)
    .bind(agent)
    .fetch_optional(tx)
    .await?;
    Ok(removed.unwrap_or(true))
}

/// The ID of the row that names `storage_key`, if one does.
async fn row_of_key(
    pool: &PgPool,
    tenant: &str,
    storage_key: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let id: Option<(String,)> = sqlx::query_as(
        "SELECT id::text FROM job_objects WHERE tenant_id = $1::uuid AND storage_key = $2",
    )
    .bind(tenant)
    .bind(storage_key)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(id.map(|(id,)| id))
}

/// Re-reads the declaration's row after a lost insert.
async fn reread(
    pool: &PgPool,
    tenant: &str,
    declared: &Declared,
) -> Result<Option<Row>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    declared_row(&mut tx, tenant, declared).await
}

/// The caller's row by its ID: `None` for an unknown ID, for another agent's or tenant's, and for
/// a row the retention pass is deleting.
async fn upload_row(
    pool: &PgPool,
    tenant: &str,
    agent: &str,
    id: &str,
) -> Result<Option<Row>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let raw: Option<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM job_objects WHERE tenant_id = $1::uuid AND id = $2::uuid \
         AND agent_id = $3::uuid AND state <> 'removing'"
    )))
    .bind(tenant)
    .bind(id)
    .bind(agent)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(raw.and_then(Row::from_raw))
}

/// Moves the row from state `from` to `to` in a transaction of its own; `false` when the row was
/// not in `from` (or is not there). `finished_at` follows the CHECK: set with `finished`, else
/// empty.
async fn transition(
    pool: &PgPool,
    tenant: &str,
    id: &str,
    from: &str,
    to: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let done = move_row(&mut tx, tenant, id, from, to, None).await?;
    tx.commit().await?;
    Ok(done)
}

/// [`transition`]'s write, in the caller's transaction, with the row's verdict.
async fn move_row(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    id: &str,
    from: &str,
    to: &str,
    verdict: Option<DatasetVerdict>,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE job_objects SET state = $4::text, verdict = $5, \
             finished_at = CASE WHEN $4::text = 'finished' THEN now() END \
         WHERE tenant_id = $1::uuid AND id = $2::uuid AND state = $3::text",
    )
    .bind(tenant)
    .bind(id)
    .bind(from)
    .bind(to)
    .bind(verdict.map(DatasetVerdict::name))
    .execute(tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The final write of a verified `result` upload: under the job's row lock, the row becomes
/// `finished` with its verdict and, if the job has completed, the dataset is made (ADR-583).
/// `false` as [`transition`].
async fn finish_result(
    pool: &PgPool,
    tenant: &str,
    id: &str,
    job: &str,
    verdict: Option<DatasetVerdict>,
) -> Result<bool, sqlx::Error> {
    // Read committed, so that the settlement sees what the job's end committed while this
    // transaction waited for the lock.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    datasets::lock_job(&mut tx, tenant, job).await?;
    let done = move_row(&mut tx, tenant, id, "completing", "finished", verdict).await?;
    let settled = if done {
        datasets::settle_dataset(&mut tx, tenant, job).await?
    } else {
        Settled::Done
    };
    tx.commit().await?;
    settled.log(job);
    Ok(done)
}

/// The kind of the job, if the tenant has it.
async fn job_kind(pool: &PgPool, tenant: &str, job: &str) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query_scalar("SELECT kind FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid")
        .bind(tenant)
        .bind(job)
        .fetch_optional(&mut *tx)
        .await
}

/// The state of a row by its ID, whoever owns it; `None` for a row that is gone or that the
/// retention pass is deleting.
async fn row_state(pool: &PgPool, tenant: &str, id: &str) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let state: Option<(String,)> = sqlx::query_as(
        "SELECT state FROM job_objects WHERE tenant_id = $1::uuid AND id = $2::uuid \
         AND state <> 'removing'",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(state.map(|(state,)| state))
}

/// The 32 bytes of a row's digest (64 lowercase hex digits; the column's CHECK).
pub(crate) fn parse_sha256(text: &str) -> Option<[u8; 32]> {
    if !is_digest(text) {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// The caller

/// Judges the caller for the routes of this module; see [`agent_caller::authenticate`].
async fn authenticate(u: &Uploads, headers: &HeaderMap) -> Result<Caller, Box<Response>> {
    match agent_caller::authenticate(&u.pool, &u.sessions, headers).await {
        Ok(caller) => Ok(caller),
        Err(Refusal::Unauthorized) => Err(Box::new(unauthorized())),
        Err(Refusal::Database(error)) => Err(Box::new(db_failure(u, &error))),
    }
}

/// Reads the body within the bounds; the routes without a body refuse any byte of one (400).
async fn empty_body(body: axum::body::Body) -> Result<(), Box<Response>> {
    let bytes = bounded_body_within(body, MAX_BODY)
        .await
        .map_err(Box::new)?;
    if bytes.is_empty() {
        Ok(())
    } else {
        Err(Box::new(closing(
            StatusCode::BAD_REQUEST,
            "The body must be empty",
        )))
    }
}

// ---------------------------------------------------------------------------------------------
// The shape of begin

/// A number of the body as the visitor sees it: serde_json turns an integer past `u64` into a
/// float, and a length that large is over the limit, not malformed. A number beyond a double is
/// refused by the reader itself, which makes the whole body a 400.
pub(crate) enum Number {
    Int(u64),
    /// An integral value of 2^64 or more (written as a big integer or in exponent form).
    Huge,
    /// Negative, fractional or not finite.
    Bad,
}

impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Number, D::Error> {
        struct NumberVisitor;

        impl Visitor<'_> for NumberVisitor {
            type Value = Number;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Number, E> {
                Ok(Number::Int(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Number, E> {
                Ok(u64::try_from(v).map_or(Number::Bad, Number::Int))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Number, E> {
                // 2^64 as a float.
                Ok(
                    if v.is_finite() && v.fract() == 0.0 && v >= 18_446_744_073_709_551_616.0 {
                        Number::Huge
                    } else {
                        Number::Bad
                    },
                )
            }
        }

        deserializer.deserialize_any(NumberVisitor)
    }
}

/// The five properties of the body, typed; nothing is judged yet.
#[derive(Default)]
struct Raw {
    job_id: Option<String>,
    generation: Option<Number>,
    kind: Option<String>,
    size_bytes: Option<Number>,
    sha256: Option<String>,
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Raw, D::Error> {
        struct RawVisitor;

        impl<'de> Visitor<'de> for RawVisitor {
            type Value = Raw;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an upload declaration")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Raw, A::Error> {
                fn put<T, E: de::Error>(slot: &mut Option<T>, value: T) -> Result<(), E> {
                    match slot.replace(value) {
                        None => Ok(()),
                        Some(_) => Err(E::custom("duplicate property")),
                    }
                }
                let mut raw = Raw::default();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "jobId" => put(&mut raw.job_id, map.next_value()?)?,
                        "generation" => put(&mut raw.generation, map.next_value()?)?,
                        "kind" => put(&mut raw.kind, map.next_value()?)?,
                        "sizeBytes" => put(&mut raw.size_bytes, map.next_value()?)?,
                        "sha256" => put(&mut raw.sha256, map.next_value()?)?,
                        _ => return Err(de::Error::custom("unknown property")),
                    }
                }
                Ok(raw)
            }
        }

        deserializer.deserialize_map(RawVisitor)
    }
}

/// What begin declares, judged for its shape. A length past its kind's limit ([`MAX_SIZE`], or
/// [`MAX_RESULT_SIZE`] for a `result`) is a shape that is valid: the caller answers it 413 once
/// the whole shape has passed.
struct Declared {
    job_id: String,
    generation: u64,
    kind: &'static str,
    size: u64,
    over: bool,
    digest: String,
}

pub(crate) fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn shape(headers: &HeaderMap, body: &[u8]) -> Option<Declared> {
    if !is_json(headers) {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let raw = Raw::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    let job_id = raw.job_id.filter(|id| is_canonical_uuid(id))?;
    let generation = match raw.generation? {
        Number::Int(g) if i64::try_from(g).is_ok() => g,
        _ => return None,
    };
    let kind = match raw.kind?.as_str() {
        "result" => "result",
        "commLog" => "commLog",
        _ => return None,
    };
    let limit = if kind == "result" {
        MAX_RESULT_SIZE
    } else {
        MAX_SIZE
    };
    let (size, over) = match raw.size_bytes? {
        Number::Int(s) => (s, s > limit),
        Number::Huge => (u64::MAX, true),
        Number::Bad => return None,
    };
    let digest = raw.sha256.filter(|d| is_digest(d))?;
    Some(Declared {
        job_id,
        generation,
        kind,
        size,
        over,
        digest,
    })
}

// ---------------------------------------------------------------------------------------------
// Begin

/// Starts the best-effort removal of an upload this request began and will not use. A failure is
/// logged (fixed words) and does not change the answer: the upload is then left for the cleanup
/// the backlog names.
async fn abort(store: &dyn MultipartStore, upload: &Upload) {
    if let Err(error) = store.delete(&upload.key).await {
        tracing::warn!(
            %error,
            "an upload that was begun and not used could not be aborted"
        );
    }
}

/// The answer for a row that holds the declaration, judged by its [`Verdict`]. A row that the
/// begin could replace is answered as a race lost (503): only the first read replaces, so one
/// request makes at most one compare-and-set (ADR-526).
fn existing(row: &Row, agent: &str, declared: &Declared) -> Response {
    answer_for(row, row.verdict(agent, declared))
}

fn answer_for(row: &Row, verdict: Verdict) -> Response {
    match verdict {
        Verdict::Same => row.answer(StatusCode::OK),
        Verdict::Conflict => problem(
            StatusCode::CONFLICT,
            "The job already has an upload with another declaration",
        ),
        Verdict::Repeat | Verdict::Replace => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "The job's upload is changing; repeat the request",
        ),
    }
}

/// The answer for a begin over [`MAX_UPLOADS`] (ADR-531).
fn over_cap() -> Response {
    problem(
        StatusCode::CONFLICT,
        "The job has started as many uploads of this kind as it may",
    )
}

/// `POST /api/v1/agent/uploads`.
pub async fn begin(State(u): State<Uploads>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = match bounded_body_within(body, MAX_BODY).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let Some(declared) = shape(&parts.headers, &bytes) else {
        return bad_request("The body is not the expected JSON object");
    };
    if declared.over {
        return problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The object is over the size limit",
        );
    }
    let asked = match Asked::from_header(&parts) {
        Ok(asked) => asked,
        Err(error) => return error.into_response(),
    };
    let caller = match authenticate(&u, &parts.headers).await {
        Ok(caller) => Arc::new(caller),
        Err(response) => return *response,
    };
    let answer = begin_answer(&u, &caller, Arc::new(declared)).await;
    u.prover
        .prove(asked.as_ref(), &caller.agent, body_digest(&bytes), answer)
        .await
}

/// What begin answers for an authenticated caller and a declaration that passed its shape. The
/// order of a replacement (ADR-526): a store is configured, a new store upload begins, the old row
/// goes `open` to `failed` in a committed transaction, the new row is inserted, and the old store
/// upload is aborted last. From the store's `begin` on this runs as a task of the hub, so that a
/// request dropped meanwhile (a closed connection) does not leave an upload no row names, or a
/// replacement half done (design 14.3); the stop waits for the task within its grace period.
async fn begin_answer(u: &Uploads, caller: &Arc<Caller>, declared: Arc<Declared>) -> Response {
    let agent = caller.agent.0.as_str();
    let replaced = match lookup_job(&u.pool, &caller.tenant, agent, &declared).await {
        Err(error) => return db_failure(u, &error),
        Ok(JobLookup::NoJob | JobLookup::OtherGeneration | JobLookup::NotRequested) => {
            return problem(StatusCode::NOT_FOUND, "No such job");
        }
        Ok(JobLookup::OverCap) => return over_cap(),
        Ok(JobLookup::Undecodable) => {
            u.warn("a stored job instruction does not decode", "");
            return problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed");
        }
        Ok(JobLookup::Found(Some(row))) => match row.verdict(agent, &declared) {
            Verdict::Replace => Some(*row),
            verdict => return answer_for(&row, verdict),
        },
        Ok(JobLookup::Found(None)) => None,
    };
    // The store's `begin` is inside the task too: a request dropped while the store creates the
    // upload would otherwise leave one that nothing ever sees. The hub owns the task, so a stop
    // waits for it within the grace period and cuts it after (it does not end at the stop as a
    // completion does).
    held(&u.backend.begin_pause).await;
    let (sender, receiver) = oneshot::channel();
    let (task_u, caller) = (u.clone(), Arc::clone(caller));
    u.completer.hub.adopt(async move {
        // A send fails only when the request was dropped; the work is done all the same.
        let _ = sender.send(begin_stored(&task_u, &caller, &declared, replaced).await);
    });
    match receiver.await {
        Ok(response) => response,
        // Once the stop has begun: the hub dropped the task unrun (this begin reached it after the
        // stop began, so the store was not called), or a task adopted before the stop panicked
        // during the grace; either way the agent repeats. A task the stop cuts at the end of the
        // grace period never gets here: the server aborts the request's connection first, so the
        // agent sees the connection end without an answer and repeats. Before the stop, a task
        // that panicked is a 500.
        Err(_) if *u.completer.hub.stopping().borrow() => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "The server is stopping; repeat the request",
        ),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed"),
    }
}

/// Waits at the test's pause in `slot`, if one is set, and takes it, so it holds one request.
async fn held(slot: &Mutex<Option<Arc<Pause>>>) {
    let pause = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(pause) = pause {
        pause.entered.notify_one();
        if let Ok(permit) = pause.gate.acquire().await {
            permit.forget();
        }
    }
}

/// The part of begin that has a store upload to account for: begins the upload, makes the
/// replacement's state change, inserts the row and aborts what no row names. `replaced` is the
/// `open` row of another declaration that this begin replaces.
async fn begin_stored(
    u: &Uploads,
    caller: &Caller,
    declared: &Declared,
    replaced: Option<Row>,
) -> Response {
    let agent = caller.agent.0.as_str();
    let Some(store) = u.backend.store.as_deref() else {
        return no_store();
    };
    let upload = match store.begin().await {
        Ok(upload) => upload,
        Err(error) => return store_failure(u, &error),
    };
    let Some(old) = replaced else {
        return insert_answer(u, caller, declared, store, &upload).await;
    };
    match transition(&u.pool, &caller.tenant, &old.id, "open", "failed").await {
        Ok(true) => {}
        Ok(false) => {
            // Another request or the completion moved the row on first: the new upload is not
            // used, and the row's state is the answer.
            abort(store, &upload).await;
            return match reread(&u.pool, &caller.tenant, declared).await {
                Ok(Some(row)) => existing(&row, agent, declared),
                Ok(None) => problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The upload changed while it was begun; repeat the request",
                ),
                Err(error) => db_failure(u, &error),
            };
        }
        Err(error) => {
            // The commit's answer may be lost, so the old row may be `failed` already; neither
            // that row's upload nor the new row's is judged here. Only the new upload, which no row
            // names, is aborted.
            abort(store, &upload).await;
            let (_, what, why) = classify_db_failure(&error);
            tracing::warn!(
                "the state change of a replacement failed ({what}: {why}); the old upload may be \
                 left in the object server"
            );
            return db_failure(u, &error);
        }
    }
    let answer = insert_answer(u, caller, declared, store, &upload).await;
    abort_replaced(store, &old).await;
    answer
}

/// Starts the removal of the upload of a row that a begin has made `failed`. A failure, or a
/// stored key that does not parse, is logged in fixed words and does not change the answer: the
/// upload is then left for the cleanup of unfinished uploads.
async fn abort_replaced(store: &dyn MultipartStore, old: &Row) {
    let Some(upload) = old.upload() else {
        tracing::warn!(
            "a replaced upload has a stored key that does not parse and was not aborted"
        );
        return;
    };
    if let Err(error) = store.delete(&upload.key).await {
        tracing::warn!(
            %error,
            "a replaced upload could not be aborted and is left to the cleanup"
        );
    }
}

/// Inserts the row of the upload this request began and answers it: 201 with the new row, or what
/// the row that won the slot says. The old row of a replacement is already `failed` when this runs.
async fn insert_answer(
    u: &Uploads,
    caller: &Caller,
    declared: &Declared,
    store: &dyn MultipartStore,
    upload: &Upload,
) -> Response {
    let part_bytes = u.backend.part_bytes;
    match insert_row(
        &u.pool,
        &caller.tenant,
        &caller.agent.0,
        declared,
        upload,
        part_bytes,
    )
    .await
    {
        Ok(Inserted::Row(id)) => json_answer(
            StatusCode::CREATED,
            &json!({
                "uploadId": id,
                "partBytes": part_bytes,
                "partCount": part_count(declared.size, part_bytes),
                "state": "open",
            }),
        ),
        Ok(Inserted::OverCap) => {
            // A racing begin started the slot's last upload after this one's lookup: this upload
            // is not used. A replacement's old row is `failed` already and its upload is aborted
            // after this answer, so the slot is left empty, as the cap leaves it (ADR-531).
            abort(store, upload).await;
            over_cap()
        }
        Ok(Inserted::Removed) => {
            // The retention pass marked the job after this begin's lookup.
            abort(store, upload).await;
            problem(StatusCode::NOT_FOUND, "No such job")
        }
        Ok(Inserted::Taken) => {
            // Another request inserted the declaration first: this upload is not used.
            abort(store, upload).await;
            match reread(&u.pool, &caller.tenant, declared).await {
                Ok(Some(row)) => existing(&row, &caller.agent.0, declared),
                Ok(None) => problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The upload changed while it was begun; repeat the request",
                ),
                Err(error) => db_failure(u, &error),
            }
        }
        Err(InsertFailure::Statement(error)) => {
            // The statement did not insert: nothing names the upload.
            abort(store, upload).await;
            db_failure(u, &error)
        }
        Err(InsertFailure::Commit(error)) => {
            // The commit's answer was lost, so the row may exist, or may still come to exist: the
            // database can be finishing the commit while another connection reads. Aborting the
            // upload could then leave a row whose upload is gone, so it is never aborted here.
            // A row that names the key is answered; otherwise the upload is left for the cleanup
            // of unfinished uploads (a logged warning), and the agent's repeated begin finds the
            // row if the commit took effect.
            match row_of_key(&u.pool, &caller.tenant, upload.key.as_str()).await {
                Ok(Some(id)) => json_answer(
                    StatusCode::CREATED,
                    &json!({
                        "uploadId": id,
                        "partBytes": part_bytes,
                        "partCount": part_count(declared.size, part_bytes),
                        "state": "open",
                    }),
                ),
                Ok(None) => {
                    u.warn(
                        "an upload may be left without a row after a failed commit",
                        "the commit failed and no row named the upload yet",
                    );
                    db_failure(u, &error)
                }
                Err(_) => {
                    u.warn(
                        "an upload may be left without a row after a failed commit",
                        "the commit and the read after it failed",
                    );
                    db_failure(u, &error)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The part URL and the status

/// A part number as the route accepts it: canonical decimal digits (no sign, no leading zero) from
/// 1 to the store's limit.
fn parse_part(text: &str) -> Option<u16> {
    if text.is_empty()
        || text.len() > 5
        || !text.bytes().all(|b| b.is_ascii_digit())
        || text.starts_with('0')
    {
        return None;
    }
    let part: u16 = text.parse().ok()?;
    (1..=MAX_PARTS).contains(&part).then_some(part)
}

/// The upload ID and the part of the part URL's path, as sent; an empty text for a segment the
/// path does not have (the router matched the path, so this does not happen).
fn path_segments(path: &str) -> (&str, &str) {
    let rest = path
        .strip_prefix("/api/v1/agent/uploads/")
        .unwrap_or_default();
    let mut segments = rest.split('/');
    let id = segments.next().unwrap_or_default();
    let part = segments.nth(1).unwrap_or_default();
    (id, part)
}

/// The row an upload ID names for the caller, or the answer. An ID that is not a canonical UUID
/// names nothing.
async fn find(u: &Uploads, caller: &Caller, id: &str) -> Result<Row, Box<Response>> {
    if !is_canonical_uuid(id) {
        return Err(Box::new(not_found()));
    }
    match upload_row(&u.pool, &caller.tenant, &caller.agent.0, id).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(Box::new(not_found())),
        Err(error) => Err(Box::new(db_failure(u, &error))),
    }
}

/// `POST /api/v1/agent/uploads/{uploadId}/parts/{part}`.
pub async fn part_url(State(u): State<Uploads>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = empty_body(body).await {
        return *response;
    }
    // The segments are taken as sent, not decoded: a percent-encoded byte that is not UTF-8 in
    // the upload ID is then a name that is no UUID (404 after the token), as in the status route,
    // and one in the part is not a canonical number (400 before it).
    let (id, part) = path_segments(parts.uri.path());
    let Some(part) = parse_part(part) else {
        return bad_request("The part must be a number from 1 to 10000");
    };
    let asked = match Asked::from_header(&parts) {
        Ok(asked) => asked,
        Err(error) => return error.into_response(),
    };
    let caller = match authenticate(&u, &parts.headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let answer = part_url_answer(&u, &caller, id, part).await;
    u.prover
        .prove(asked.as_ref(), &caller.agent, body_digest(&[]), answer)
        .await
}

/// What the part URL route answers for an authenticated caller and a part that passed its shape.
async fn part_url_answer(u: &Uploads, caller: &Caller, id: &str, part: u16) -> Response {
    let row = match find(u, caller, id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    if u64::from(part) > row.count() {
        return bad_request("The part is beyond the upload's part count");
    }
    if row.state != "open" {
        return Problem::with_state(StatusCode::CONFLICT, "The upload is not open", row.state)
            .into_response();
    }
    let Some(store) = u.backend.store.as_deref() else {
        return no_store();
    };
    let Some(upload) = row.upload() else {
        return unparsable(u);
    };
    match store.presign_part(&upload, part) {
        Ok(url) => json_answer(
            StatusCode::OK,
            &json!({
                "url": url.expose(),
                "certificatePin": url.pin().to_string(),
                "expiresInSecs": PART_URL_EXPIRY.as_secs(),
            }),
        ),
        Err(error) => store_failure(u, &error),
    }
}

/// The count of leading parts that exist with the size the row expects.
fn parts_held(parts: &[Part], row: &Row) -> u64 {
    let count = row.count();
    let mut held = 0;
    for number in 1..=count {
        let want = if number == count {
            last_part_size(row.size_bytes, row.part_bytes)
        } else {
            row.part_bytes
        };
        // The listing is in part order and a number occurs once.
        match parts.iter().find(|p| u64::from(p.number) == number) {
            Some(part) if part.size == want => held += 1,
            _ => break,
        }
    }
    held
}

/// `GET /api/v1/agent/uploads/{uploadId}`.
pub async fn status(
    State(u): State<Uploads>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = empty_body(body).await {
        return *response;
    }
    let asked = match Asked::from_header(&parts) {
        Ok(asked) => asked,
        Err(error) => return error.into_response(),
    };
    let caller = match authenticate(&u, &parts.headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let answer = status_answer(&u, &caller, path).await;
    u.prover
        .prove(asked.as_ref(), &caller.agent, body_digest(&[]), answer)
        .await
}

/// What the status route answers for an authenticated caller.
async fn status_answer(
    u: &Uploads,
    caller: &Caller,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let Ok(Path(id)) = path else {
        return not_found();
    };
    let row = match find(u, caller, &id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    let mut answer = status_body(&row, &row.state);
    if row.state == "open" {
        let Some(store) = u.backend.store.clone() else {
            return no_store();
        };
        let Some(upload) = row.upload() else {
            return unparsable(u);
        };
        match store.list_parts(&upload).await {
            Ok(listed) => answer["partsHeld"] = parts_held(&listed, &row).into(),
            // An upload the store no longer has is the sign of a completion that moved the row
            // on, or of an upload the store lost. The row is read once more: a row that is not
            // `open` any more is answered as it is now, and one that still is `open` is handed
            // to the completion task, which decides it (ADR-493 item 30).
            Err(StoreError::NotFound | StoreError::AlreadyFinished) => {
                match upload_row(&u.pool, &caller.tenant, &caller.agent.0, &id).await {
                    Ok(Some(now)) if now.state != "open" => {
                        return json_answer(StatusCode::OK, &status_body(&now, &now.state));
                    }
                    Ok(Some(now)) => return hand_over(u, caller, &now, store).await,
                    Ok(None) => return not_found(),
                    Err(error) => return db_failure(u, &error),
                }
            }
            Err(error) => return store_failure(u, &error),
        }
    }
    json_answer(StatusCode::OK, &answer)
}

/// The status answer's members without `partsHeld`.
fn status_body(row: &Row, state: &str) -> Value {
    json!({
        "state": state,
        "partBytes": row.part_bytes,
        "partCount": row.count(),
    })
}

/// The status of an `open` row whose upload the store lost: starts or joins the upload's
/// completion task (the open to completing compare-and-set is the task's, as for a request to
/// complete) and answers the outcome in the status's shape (ADR-493 item 30). `finished` and
/// `failed` are the task's writes, `open` (a part problem) lists the parts the store holds, and a
/// task still running when the wait is over is `completing`. An error outcome is the complete
/// route's answer: the task has made the move to `completing`, so the row stays `completing` for
/// a repeat, a request to complete or the pass, and nothing more is written.
async fn hand_over(
    u: &Uploads,
    caller: &Caller,
    row: &Row,
    store: Arc<dyn MultipartStore>,
) -> Response {
    let Some(job) = row.completion_job() else {
        return unparsable(u);
    };
    // Kept for the listing after a part problem; the job goes to the task.
    let upload = job.upload.clone();
    let mut outcome = u.completer.completion(
        Start::Request,
        &caller.tenant,
        &row.id,
        Arc::clone(&store),
        job,
    );
    match wait_outcome(u.backend.complete_wait, &mut outcome).await {
        Waited::Done(done @ (Outcome::Finished | Outcome::Failed)) => {
            let state = done.written_state().unwrap_or("completing");
            json_answer(StatusCode::OK, &status_body(row, state))
        }
        Waited::Done(Outcome::Open) => {
            open_after_part_problem(u, row, store.as_ref(), &upload).await
        }
        Waited::Done(other) => other.answer(),
        Waited::Ended => Outcome::StoreUnavailable.answer(),
        Waited::Running => json_answer(StatusCode::OK, &status_body(row, "completing")),
    }
}

/// The status of a row that a completion returned to `open`: its parts are untouched, so the
/// listing gives `partsHeld`, which the agent requires of an `open` answer.
async fn open_after_part_problem(
    u: &Uploads,
    row: &Row,
    store: &dyn MultipartStore,
    upload: &Upload,
) -> Response {
    match store.list_parts(upload).await {
        Ok(listed) => {
            let mut answer = status_body(row, "open");
            answer["partsHeld"] = parts_held(&listed, row).into();
            json_answer(StatusCode::OK, &answer)
        }
        Err(error) => store_failure(u, &error),
    }
}

/// How a wait for a completion task ended.
enum Waited {
    /// The task's outcome.
    Done(Outcome),
    /// The task ended with no outcome (it panicked or the stop ended it): the row is as it was.
    Ended,
    /// The wait ran out; the task goes on.
    Running,
}

/// Waits for the outcome of a completion task at most `wait`.
async fn wait_outcome(wait: Duration, outcome: &mut watch::Receiver<Option<Outcome>>) -> Waited {
    match tokio::time::timeout(wait, outcome.wait_for(|outcome| outcome.is_some())).await {
        Ok(Ok(settled)) => Waited::Done(settled.unwrap_or(Outcome::Internal)),
        Ok(Err(_)) => Waited::Ended,
        Err(_) => Waited::Running,
    }
}

// ---------------------------------------------------------------------------------------------
// Complete

/// `POST /api/v1/agent/uploads/{uploadId}/complete` (ADR-493 items 6 and 19 to 23). The handler
/// reads only: a `finished` or `failed` row is answered as it is, and otherwise the task of this
/// upload (started here if none runs) does the writing while the request waits for its outcome,
/// at most the backend's wait.
pub async fn complete(
    State(u): State<Uploads>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = empty_body(body).await {
        return *response;
    }
    let asked = match Asked::from_header(&parts) {
        Ok(asked) => asked,
        Err(error) => return error.into_response(),
    };
    let caller = match authenticate(&u, &parts.headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let answer = complete_answer(&u, &caller, path).await;
    u.prover
        .prove(asked.as_ref(), &caller.agent, body_digest(&[]), answer)
        .await
}

/// What the completion route answers for an authenticated caller.
async fn complete_answer(
    u: &Uploads,
    caller: &Caller,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let Ok(Path(id)) = path else {
        return not_found();
    };
    let row = match find(u, caller, &id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    match row.state.as_str() {
        "finished" => return Outcome::Finished.answer(),
        "failed" => return Outcome::Failed.answer(),
        _ => {}
    }
    let Some(store) = u.backend.store.clone() else {
        return no_store();
    };
    let Some(job) = row.completion_job() else {
        return unparsable(u);
    };
    held(&u.backend.pause).await;
    let mut outcome = u
        .completer
        .completion(Start::Request, &caller.tenant, &row.id, store, job);
    match wait_outcome(u.backend.complete_wait, &mut outcome).await {
        Waited::Done(outcome) => outcome.answer(),
        // The task ended without an outcome (it panicked or the stop ended it): the row is as it
        // was and a repeat resumes.
        Waited::Ended => Outcome::StoreUnavailable.answer(),
        Waited::Running => json_answer(StatusCode::ACCEPTED, &json!({"state": "completing"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_removes_the_registry_entry_however_the_task_ends() {
        let registry: Registry = Arc::new(Mutex::new(HashMap::new()));
        let key = ("t".to_owned(), "u".to_owned());
        let (_sender, receiver) = watch::channel(None);
        registry.lock().unwrap().insert(key.clone(), receiver);
        let guard = Registered {
            registry: Arc::clone(&registry),
            key,
        };
        assert_eq!(registry.lock().unwrap().len(), 1);
        // A future that is dropped unpolled drops what it captured.
        let never_polled = async move {
            let _guard = guard;
        };
        drop(never_polled);
        assert!(registry.lock().unwrap().is_empty());
    }

    /// With no store the pass has nothing to complete with: it returns at once, instead of
    /// waiting for its ticks (the pool it would read through is never connected).
    #[tokio::test]
    async fn the_completion_pass_returns_at_once_when_the_backend_has_no_store() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            run_completion_pass(pool, Hub::new(), Backend::default(), Completions::default()),
        )
        .await;
        assert!(ended.is_ok(), "the pass kept running with no store");
    }

    #[test]
    fn a_digest_is_32_bytes_and_anything_else_is_none() {
        let mut want = [0u8; 32];
        want[0] = 0xab;
        want[31] = 0x0f;
        let text = format!("ab{}0f", "00".repeat(30));
        assert_eq!(parse_sha256(&text), Some(want));
        assert_eq!(parse_sha256(&"AB".repeat(32)), None);
        assert_eq!(parse_sha256(&"ab".repeat(31)), None);
        assert_eq!(parse_sha256(""), None);
    }

    #[test]
    fn the_stores_errors_map_to_the_outcomes_of_adr_493_item_19() {
        use std::io::ErrorKind;
        let io = || StoreError::Io {
            op: "t",
            kind: ErrorKind::Other,
            source: None,
        };
        assert_eq!(settle(&Ok(())), Outcome::Finished);
        for open in [
            StoreError::NoParts,
            StoreError::MissingPart { part: 1 },
            StoreError::PartTooSmall { part: 1 },
            StoreError::PartsLengthMismatch { stored: 1 },
            StoreError::PartsChanged { source: None },
            StoreError::ObjectTooLarge,
        ] {
            assert_eq!(settle(&Err(open)), Outcome::Open);
        }
        for failed in [
            StoreError::HashMismatch,
            StoreError::LengthMismatch { stored: 1 },
            StoreError::NotFound,
        ] {
            assert_eq!(settle(&Err(failed)), Outcome::Failed);
        }
        assert_eq!(
            settle(&Err(StoreError::Random(shared_crypto::RandomError::new(
                "t"
            )))),
            Outcome::Internal
        );
        for none in [
            io(),
            StoreError::Refused {
                op: "t",
                source: None,
            },
            StoreError::Untrusted {
                op: "t",
                refused: ngr_pinned_tls::Refused::Certificate,
            },
            StoreError::Server {
                op: "t",
                status: 500,
                code: None,
                request_id: None,
                source: None,
            },
            StoreError::AlreadyFinished,
        ] {
            assert_eq!(settle(&Err(none)), Outcome::StoreUnavailable);
            assert_eq!(Outcome::StoreUnavailable.written_state(), None);
        }
    }

    #[test]
    fn the_part_number_is_canonical_decimal_from_1_to_10000() {
        for good in ["1", "9", "10", "820", "9999", "10000"] {
            assert!(parse_part(good).is_some(), "{good}");
        }
        for bad in [
            "", "0", "00", "01", "+1", "-1", " 1", "1 ", "1.0", "1e2", "10001", "65536", "100000",
            "٣", "0x10",
        ] {
            assert_eq!(parse_part(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_part_count_and_the_last_part_follow_one_formula() {
        let p = 10;
        assert_eq!((part_count(0, p), last_part_size(0, p)), (1, 0));
        assert_eq!((part_count(1, p), last_part_size(1, p)), (1, 1));
        assert_eq!((part_count(10, p), last_part_size(10, p)), (1, 10));
        assert_eq!((part_count(11, p), last_part_size(11, p)), (2, 1));
        assert_eq!((part_count(20, p), last_part_size(20, p)), (2, 10));
        assert_eq!(part_count(MAX_SIZE, PART_BYTES), 820);
        // Every size: the full parts and the last add up to the size.
        for size in 0..=65 {
            let count = part_count(size, p);
            assert_eq!((count - 1) * p + last_part_size(size, p), size);
            assert!((1..=p).contains(&last_part_size(size, p)) || size == 0);
        }
    }

    fn headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        h
    }

    const JOB: &str = "0192f3a4-5b6c-7d8e-8f90-123456789abc";

    fn body(kind: &str, size: &str) -> String {
        format!(
            r#"{{"jobId":"{JOB}","generation":1,"kind":"{kind}","sizeBytes":{size},"sha256":"{}"}}"#,
            "ab".repeat(32)
        )
    }

    #[test]
    fn a_number_past_u64_is_over_the_limit_and_not_malformed() {
        let shaped = |size: &str| shape(&headers(), body("commLog", size).as_bytes());
        assert!(!shaped("4294967296").unwrap().over);
        assert!(shaped("4294967297").unwrap().over);
        assert!(shaped("18446744073709551615").unwrap().over);
        assert!(shaped("18446744073709551616").unwrap().over);
        assert!(shaped("99999999999999999999999999").unwrap().over);
        assert!(shaped("1e30").unwrap().over);
        // Beyond a double the reader refuses the number whole: a 400, not a length over the limit.
        let huge_integer = "9".repeat(400);
        for bad in [
            "-1",
            "1.5",
            "1.0",
            "1e3",
            "5e9",
            "1e400",
            huge_integer.as_str(),
            "\"5\"",
            "null",
            "true",
            "[1]",
        ] {
            assert!(shaped(bad).is_none(), "{bad}");
        }
    }
}
