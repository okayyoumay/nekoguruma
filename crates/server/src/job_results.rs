//! `GET /api/v1/jobs/{jobId}/result`: the `result` object a job's agent uploaded (design 5.2,
//! 6.8; ADR-571), as the bytes the agent sent.
//!
//! A request is judged in this order, and the first step that applies answers: the request guard
//! (before routing), the method (405), the session layer (401, 503, 500), the job under the rule
//! of `GET /api/v1/jobs/{jobId}` (ADR-567: the same 404 for every job the caller may not read),
//! the job's finished result (404 `RESULT_NOT_AVAILABLE`), the recorded size (over
//! [`MAX_RESULT_SIZE`], which begin refuses, 500), the object store (503), the reads that run at
//! once (at most [`MAX_CONCURRENT`], else 503 with `Retry-After`), the object's read (when the
//! store holds no finished object under the key, the row is read once more: 500 if it still names
//! the object, else 404, for the retention pass deleted it, ADR-590; any other failure 503) and
//! its length and SHA-256 against the row (500). Nothing is written.
//!
//! The result is the one of the ownership generation that the job's stored instruction names;
//! the job's state plays no part. The whole object is read and verified before the first byte of
//! the answer, so an object that is not what was uploaded is never sent in part. The bytes hold
//! their read's slot until they are dropped, which bounds the memory they take, a client that is
//! slow to receive them included.
//!
//! `GET /api/v1/datasets/{datasetId}` ([`crate::datasets`]) reads a result the same way and takes
//! its slots from the same ones.
//!
//! Never logged: the content, a digest or an object key.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use sqlx::PgPool;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::health::may_log;
use crate::jobs::{no_such_job, path_job_id, read_listed};
use crate::operator_session::SessionOperator;
use crate::problem::{Problem, database_failure};
use crate::storage::{
    MultipartStore, ObjectKey, ReadWholeError, StoreError, has_digest, read_whole,
};
use crate::uploads::{
    Backend, FinishedObject, MAX_RESULT_SIZE, StoredInstruction, finished_result, parse_sha256,
    store_error_response, stored_instruction,
};

/// The route's path.
pub const PATH: &str = "/api/v1/jobs/{jobId}/result";
/// The most results held in memory at once; one more request is turned away with 503.
pub const MAX_CONCURRENT: usize = 2;
/// The `Retry-After` of the 503 for a read beyond [`MAX_CONCURRENT`], in seconds.
pub const RETRY_AFTER_SECS: u64 = 5;
/// A refusal reason, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// The answer's policy: a browser that opens the bytes as a page runs and loads nothing of them.
pub(crate) const POLICY: &str = "default-src 'none'; sandbox";

/// The route's state: the pool, the object store, the slots and the log gates of this router.
#[derive(Clone)]
pub struct JobResults(Arc<Inner>);

impl std::fmt::Debug for JobResults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobResults").finish_non_exhaustive()
    }
}

struct Inner {
    pool: PgPool,
    store: Option<Arc<dyn MultipartStore>>,
    slots: Arc<Semaphore>,
    /// The log gates of the database failures: unavailable, then internal.
    database_gates: [Mutex<Option<Instant>>; 2],
    /// The log gates of [`Warning`].
    gates: [Mutex<Option<Instant>>; 3],
}

/// Why the route warns, besides the database; each reason has its own log gate.
#[derive(Clone, Copy)]
enum Warning {
    /// Every slot is taken (503).
    Busy = 0,
    /// The object store failed (503).
    Store = 1,
    /// What the server holds of the result is wrong (500).
    Damaged = 2,
}

impl JobResults {
    pub fn new(pool: PgPool, backend: &Backend) -> JobResults {
        JobResults(Arc::new(Inner {
            pool,
            store: backend.shared_store(),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            database_gates: std::array::from_fn(|_| Mutex::new(None)),
            gates: std::array::from_fn(|_| Mutex::new(None)),
        }))
    }
}

impl Inner {
    fn warn(&self, reason: Warning, job: &str, what: &str, why: &str) {
        if may_log(&self.gates[reason as usize], Instant::now(), LOG_EVERY) {
            tracing::warn!(job_id = %job, why, "job result: {what}");
        }
    }
}

pub(crate) fn store_unavailable() -> Response {
    Problem::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "The object store is unavailable",
    )
    .into_response()
}

/// The 503 of a read refused because as many run as may run at once, with `Retry-After`.
pub(crate) fn too_many_reads(title: &'static str) -> Response {
    let mut response = Problem::new(StatusCode::SERVICE_UNAVAILABLE, title).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECS));
    response
}

/// Where a finished object is and what it has to hash to, from its row. `Err` says which of the
/// two the row holds wrongly, and why.
pub(crate) fn object_address(
    object: &FinishedObject,
) -> Result<(ObjectKey, [u8; 32]), (&'static str, String)> {
    let key = ObjectKey::parse(&object.storage_key)
        .map_err(|error| ("the stored object key does not parse", error.to_string()))?;
    let digest = parse_sha256(&object.digest)
        .ok_or(("the recorded digest does not parse", String::new()))?;
    Ok((key, digest))
}

/// What the database says of the job's result for a caller.
enum Found {
    NoSuchJob,
    /// The job's stored instruction does not decode.
    Undecodable,
    NoResult,
    Result(FinishedObject),
}

/// The job under the read's rule, its instruction's ownership generation and that generation's
/// finished result, in one transaction.
async fn lookup(
    pool: &PgPool,
    operator: &SessionOperator,
    job_id: &str,
) -> Result<Found, sqlx::Error> {
    let Some((mut tx, job)) = read_listed(pool, operator, job_id).await? else {
        return Ok(Found::NoSuchJob);
    };
    let tenant = &operator.tenant_id;
    let generation = match stored_instruction(&mut tx, tenant, job_id, &job.agent_id).await? {
        StoredInstruction::NoJob => return Ok(Found::NoSuchJob),
        StoredInstruction::Undecodable => return Ok(Found::Undecodable),
        // The result was removed with the VIN.
        StoredInstruction::Redacted => return Ok(Found::NoResult),
        StoredInstruction::Instruction(instruction) => instruction.ownership_generation,
    };
    let result = finished_result(&mut tx, tenant, job_id, generation).await?;
    Ok(result.map_or(Found::NoResult, Found::Result))
}

/// `GET /api/v1/jobs/{jobId}/result`: 200 with the result's bytes as `application/json`.
pub async fn read(
    State(results): State<JobResults>,
    Extension(operator): Extension<SessionOperator>,
    job_id: Result<Path<String>, PathRejection>,
) -> Response {
    let job_id = match path_job_id(job_id) {
        Ok(job_id) => job_id,
        Err(problem) => return problem.into_response(),
    };
    match lookup(results.pool(), &operator, &job_id).await {
        Ok(Found::Result(object)) => serve(&results, &operator, &job_id, &object).await,
        found => unfound(&results, &job_id, found),
    }
}

/// The answer for a lookup that gives no result to read.
fn unfound(results: &JobResults, job_id: &str, found: Result<Found, sqlx::Error>) -> Response {
    match found {
        Ok(Found::NoSuchJob) => no_such_job().into_response(),
        Ok(Found::Result(_) | Found::NoResult) => Problem::with_code(
            StatusCode::NOT_FOUND,
            "The job has no result",
            "RESULT_NOT_AVAILABLE",
        )
        .into_response(),
        Ok(Found::Undecodable) => {
            results.damaged(job_id, "the stored job instruction does not decode", "")
        }
        Err(error) => database_failure(
            &error,
            "job result read",
            ["Job result unavailable", "The request failed"],
            results.database_gates(),
            Instant::now(),
            LOG_EVERY,
        )
        .into_response(),
    }
}

/// A verified result in memory, with the slot it occupies until it is dropped.
struct Held {
    bytes: Vec<u8>,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Reads the object, checks it against its row and answers with it. The retention pass may
/// delete the object after the row was read (ADR-590), so an object the store does not hold has
/// the row read once more: it is damage only if the row still names it.
async fn serve(
    results: &JobResults,
    operator: &SessionOperator,
    job: &str,
    object: &FinishedObject,
) -> Response {
    match results.read_verified(job, object, Vec::new(), b"").await {
        Ok(bytes) => json_bytes_response(bytes),
        Err(Unread::Refused(refusal)) => refusal,
        Err(Unread::Gone(error)) => match lookup(results.pool(), operator, job).await {
            Ok(Found::Result(now)) if now.storage_key == object.storage_key => {
                results.not_held(job, &error)
            }
            found => unfound(results, job, found),
        },
    }
}

/// Why [`JobResults::read_verified`] gave no bytes.
pub(crate) enum Unread {
    /// The store holds no finished object under the row's key.
    Gone(StoreError),
    /// The answer to give instead.
    Refused(Response),
}

/// A 200 of JSON bytes that are partly or wholly the agent's: not cached, and a browser that opens
/// them as a page runs and loads nothing of them.
pub(crate) fn json_bytes_response(bytes: Bytes) -> Response {
    let mut response = (StatusCode::OK, Body::from(bytes)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(POLICY),
    );
    response
}

impl JobResults {
    /// The verified bytes of `object`, between `prefix` and `suffix`, which hold one of the
    /// [`MAX_CONCURRENT`] slots until they are dropped. `Err` is the answer to give instead (500
    /// for what the server holds wrongly, 503 for the store or the slots), or an object that is
    /// not in the store, which the caller judges.
    pub(crate) async fn read_verified(
        &self,
        job: &str,
        object: &FinishedObject,
        prefix: Vec<u8>,
        suffix: &'static [u8],
    ) -> Result<Bytes, Unread> {
        let inner = &*self.0;
        if object.size > MAX_RESULT_SIZE {
            return Err(Unread::Refused(self.damaged(
                job,
                "the recorded result is too large to serve",
                &format!("{} bytes", object.size),
            )));
        }
        let (key, digest) = object_address(object)
            .map_err(|(what, why)| Unread::Refused(self.damaged(job, what, &why)))?;
        let Some(store) = inner.store.as_deref() else {
            return Err(Unread::Refused(store_unavailable()));
        };
        let Ok(slot) = Arc::clone(&inner.slots).try_acquire_owned() else {
            inner.warn(
                Warning::Busy,
                job,
                "refused: too many results are being read",
                "",
            );
            return Err(Unread::Refused(too_many_reads(
                "Too many results are being read",
            )));
        };
        let start = prefix.len();
        let mut bytes = read_whole(store, &key, object.size, prefix, suffix.len())
            .await
            .map_err(|error| match error {
                ReadWholeError::Get(error @ (StoreError::NotFound | StoreError::NotFinished)) => {
                    Unread::Gone(error)
                }
                ReadWholeError::Get(error) => {
                    // The store's messages are fixed text: no key or URL.
                    inner.warn(
                        Warning::Store,
                        job,
                        "the object store failed",
                        &error.to_string(),
                    );
                    Unread::Refused(store_error_response(&error))
                }
                ReadWholeError::Read(error) => {
                    inner.warn(
                        Warning::Store,
                        job,
                        "the object could not be read to its end",
                        &error.to_string(),
                    );
                    Unread::Refused(store_unavailable())
                }
                error @ (ReadWholeError::Length { .. } | ReadWholeError::Size(_)) => {
                    Unread::Refused(self.damaged(
                        job,
                        "the stored result does not match its record",
                        &error.to_string(),
                    ))
                }
            })?;
        // Hashing up to 64 MiB is CPU work: off the runtime's threads.
        // The slot goes with the buffer: a request dropped meanwhile does not free it while the
        // task still holds the bytes.
        let hashed = tokio::task::spawn_blocking(move || {
            let matches = has_digest(&bytes[start..], &digest);
            bytes.extend_from_slice(suffix);
            (Held { bytes, _slot: slot }, matches)
        })
        .await;
        let (held, matches) = hashed.map_err(|error| {
            Unread::Refused(self.damaged(job, "the result could not be hashed", &error.to_string()))
        })?;
        if !matches {
            return Err(Unread::Refused(self.damaged(
                job,
                "the stored result does not match its record",
                "the SHA-256 differs",
            )));
        }
        Ok(Bytes::from_owner(held))
    }

    /// The answer for an object that a row still names and the store does not hold: 500.
    pub(crate) fn not_held(&self, job: &str, error: &StoreError) -> Response {
        self.damaged(
            job,
            "the store does not hold the recorded result",
            &error.to_string(),
        )
    }

    /// The answer for a stored value that cannot be right: 500, with the cause in the log.
    pub(crate) fn damaged(&self, job: &str, what: &str, why: &str) -> Response {
        self.0.warn(Warning::Damaged, job, what, why);
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "The request failed").into_response()
    }

    pub(crate) fn pool(&self) -> &PgPool {
        &self.0.pool
    }

    /// The log gates of the database failures: unavailable, then internal.
    pub(crate) fn database_gates(&self) -> [&Mutex<Option<Instant>>; 2] {
        self.0.database_gates.each_ref()
    }
}
