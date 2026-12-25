//! `GET /api/v1/jobs/{jobId}/result`: the `result` object a job's agent uploaded (design 5.2,
//! 6.8; ADR-571), as the bytes the agent sent.
//!
//! A request is judged in this order, and the first step that applies answers: the request guard
//! (before routing), the method (405), the session layer (401, 503, 500), the job under the rule
//! of `GET /api/v1/jobs/{jobId}` (ADR-567: the same 404 for every job the caller may not read),
//! the job's finished result (404 `RESULT_NOT_AVAILABLE`), the recorded size (over
//! [`MAX_RESULT_SIZE`], which begin refuses, 500), the object store (503), the reads that run at
//! once (at most [`MAX_CONCURRENT`], else 503 with `Retry-After`), the object's read (500 when
//! the store holds no finished object under the key, else 503) and its length and SHA-256
//! against the row (500). Nothing is written.
//!
//! The result is the one of the ownership generation that the job's stored instruction names;
//! the job's state plays no part. The whole object is read and verified before the first byte of
//! the answer, so an object that is not what was uploaded is never sent in part. The bytes hold
//! their read's slot until they are dropped, which bounds the memory they take, a client that is
//! slow to receive them included.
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
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::AsyncReadExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::health::may_log;
use crate::jobs::{no_such_job, path_job_id, read_listed};
use crate::operator_session::SessionOperator;
use crate::problem::{Problem, database_failure};
use crate::storage::{MultipartStore, ObjectKey, StoreError};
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
const POLICY: &str = "default-src 'none'; sandbox";
/// The spare room `read_to_end` asks for before each read, the one that finds the end included.
const READ_SPARE: usize = 32;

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

    /// The answer for a stored value that cannot be right: 500, with the cause in the log.
    fn damaged(&self, job: &str, what: &str, why: &str) -> Response {
        self.warn(Warning::Damaged, job, what, why);
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "The request failed").into_response()
    }
}

fn store_unavailable() -> Response {
    Problem::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "The object store is unavailable",
    )
    .into_response()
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
    let inner = &*results.0;
    let job_id = match path_job_id(job_id) {
        Ok(job_id) => job_id,
        Err(problem) => return problem.into_response(),
    };
    match lookup(&inner.pool, &operator, &job_id).await {
        Ok(Found::Result(object)) => serve(inner, &job_id, object).await,
        Ok(Found::NoSuchJob) => no_such_job().into_response(),
        Ok(Found::NoResult) => Problem::with_code(
            StatusCode::NOT_FOUND,
            "The job has no result",
            "RESULT_NOT_AVAILABLE",
        )
        .into_response(),
        Ok(Found::Undecodable) => {
            inner.damaged(&job_id, "the stored job instruction does not decode", "")
        }
        Err(error) => database_failure(
            &error,
            "job result read",
            ["Job result unavailable", "The request failed"],
            inner.database_gates.each_ref(),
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

/// Reads the object, checks it against its row and answers with it.
async fn serve(inner: &Inner, job: &str, object: FinishedObject) -> Response {
    if object.size > MAX_RESULT_SIZE {
        return inner.damaged(
            job,
            "the recorded result is too large to serve",
            &format!("{} bytes", object.size),
        );
    }
    let key = match ObjectKey::parse(&object.storage_key) {
        Ok(key) => key,
        Err(error) => {
            return inner.damaged(
                job,
                "the stored object key does not parse",
                &error.to_string(),
            );
        }
    };
    let Some(digest) = parse_sha256(&object.digest) else {
        return inner.damaged(job, "the recorded digest does not parse", "");
    };
    let Some(store) = inner.store.as_deref() else {
        return store_unavailable();
    };
    let Ok(slot) = Arc::clone(&inner.slots).try_acquire_owned() else {
        inner.warn(
            Warning::Busy,
            job,
            "refused: too many results are being read",
            "",
        );
        let mut response = Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many results are being read",
        )
        .into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECS));
        return response;
    };
    let body = match store.get(&key).await {
        Ok(body) => body,
        // The row says the object is finished, so no later request can find it either.
        Err(error @ (StoreError::NotFound | StoreError::NotFinished)) => {
            return inner.damaged(
                job,
                "the store does not hold the recorded result",
                &error.to_string(),
            );
        }
        Err(error) => {
            // The store's messages are fixed text: no key or URL.
            inner.warn(
                Warning::Store,
                job,
                "the object store failed",
                &error.to_string(),
            );
            return store_error_response(&error);
        }
    };
    // One byte more than recorded shows an object that is longer than its row says.
    let mut bytes = match usize::try_from(object.size) {
        Ok(size) => Vec::with_capacity(size + READ_SPARE),
        Err(error) => {
            return inner.damaged(job, "the recorded size does not fit", &error.to_string());
        }
    };
    if let Err(error) = body
        .reader
        .take(object.size + 1)
        .read_to_end(&mut bytes)
        .await
    {
        inner.warn(
            Warning::Store,
            job,
            "the object could not be read to its end",
            &error.to_string(),
        );
        return store_unavailable();
    }
    if bytes.len() as u64 != object.size {
        return inner.damaged(
            job,
            "the stored result does not match its record",
            &format!(
                "the object has {} bytes or more, the row records {}",
                bytes.len(),
                object.size
            ),
        );
    }
    // Hashing up to 64 MiB is CPU work: off the runtime's threads.
    // The slot goes with the buffer: a request dropped meanwhile does not free it while the
    // task still holds the bytes.
    let hashed = tokio::task::spawn_blocking(move || {
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        (Held { bytes, _slot: slot }, hash)
    })
    .await;
    let (held, hash) = match hashed {
        Ok(hashed) => hashed,
        Err(error) => {
            return inner.damaged(job, "the result could not be hashed", &error.to_string());
        }
    };
    if hash != digest {
        return inner.damaged(
            job,
            "the stored result does not match its record",
            "the SHA-256 differs",
        );
    }
    let body = Body::from(Bytes::from_owner(held));
    let mut response = (StatusCode::OK, body).into_response();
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
