//! `GET /api/v1/jobs/{jobId}/comm-logs` and `.../comm-logs/{generation}`: what is known of a
//! job's communication logs, and one stored log's bytes (design 8.11, ADR-601).
//!
//! Both are judged in this order, and the first step that applies answers: the request guard
//! (before routing), the method (405), the session layer (401, 503, 500), the job under the rule
//! of `GET /api/v1/jobs/{jobId}` (ADR-567: the same 404 for every job the caller may not read).
//! The list then answers every ownership generation that has a request row or a stored log, in
//! generation order. The body then asks for the finished `commLog` object of the generation (404
//! `COMM_LOG_NOT_AVAILABLE`, which a generation that is no canonical decimal number gets too),
//! the row's storage key and digest (500 when one does not parse), the object store (503), the
//! reads that run at once (at most [`MAX_CONCURRENT`], else 503 with `Retry-After`), the object's
//! opening (when the store holds no finished object under the key, the row is read once more:
//! 500 if it still names the object, else 404, for the retention pass deleted it, ADR-590; any
//! other failure 503) and the length the store announces (500 when it is not the row's). A path
//! segment that does not decode as text gets the job read's 404 in place of the job step. Nothing
//! is written.
//!
//! The body is sent as it is read from the store, so its memory does not grow with the log. The
//! answer carries the recorded length, and the last piece read is held back until the store has
//! ended and the length and SHA-256 are those of the row. When the object ends early, runs long,
//! has another digest or cannot be read, the body ends with an error: the client gets fewer bytes
//! than the length says, and the cause goes to the log. An empty log has no piece to hold back,
//! so it is checked before the answer (500, or 503 for the store). A read holds its slot until
//! its body is dropped, a client that is slow to receive it included.
//!
//! Never logged: the content, a digest or an object key.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::health::may_log;
use crate::job_results::{POLICY, object_address, store_unavailable, too_many_reads};
use crate::jobs::{no_such_job, path_job_id, read_listed};
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::{Problem, database_failure};
use crate::storage::{MultipartStore, StoreError};
use crate::uploads::{
    Backend, COMM_LOG_KIND, FinishedObject, finished_object, store_error_response,
};

/// The list route's path.
pub const LIST_PATH: &str = "/api/v1/jobs/{jobId}/comm-logs";
/// The body route's path.
pub const PATH: &str = "/api/v1/jobs/{jobId}/comm-logs/{generation}";
/// The most log bodies sent at once; one more request is turned away with 503. They are counted
/// apart from the results' reads, which a slow download must not hold up.
pub const MAX_CONCURRENT: usize = 2;
/// The most bytes read from the store into one piece of the answer.
const PIECE: usize = 64 * 1024;
/// A refusal reason, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The routes' state: the pool, the object store, the slots and the log gates of this router.
#[derive(Clone)]
pub struct CommLogs(Arc<Inner>);

impl std::fmt::Debug for CommLogs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommLogs").finish_non_exhaustive()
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

/// Why the routes warn, besides the database; each reason has its own log gate.
#[derive(Clone, Copy)]
enum Warning {
    /// Every slot is taken (503).
    Busy = 0,
    /// The object store failed.
    Store = 1,
    /// What the server holds of the log is wrong.
    Damaged = 2,
}

impl CommLogs {
    pub fn new(pool: PgPool, backend: &Backend) -> CommLogs {
        CommLogs(Arc::new(Inner {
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
            tracing::warn!(job_id = %job, why, "communication log read: {what}");
        }
    }

    fn damaged(&self, job: &str, what: &str, why: &str) -> Response {
        self.warn(Warning::Damaged, job, what, why);
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "The request failed").into_response()
    }

    fn unavailable(&self, error: &sqlx::Error) -> Response {
        database_failure(
            error,
            "communication log read",
            ["Communication log unavailable", "The request failed"],
            self.database_gates.each_ref(),
            Instant::now(),
            LOG_EVERY,
        )
        .into_response()
    }
}

/// The job's generations that have a request row or a stored log, with both. `$1` is the tenant,
/// `$2` the job.
const LIST_SQL: &str = "SELECT g.generation, r.state, o.size_bytes, o.digest \
     FROM (SELECT generation FROM comm_log_requests \
            WHERE tenant_id = $1::uuid AND job_id = $2::uuid \
           UNION \
           SELECT generation FROM job_objects \
            WHERE tenant_id = $1::uuid AND job_id = $2::uuid AND kind = $3 \
              AND state = 'finished') g \
     LEFT JOIN comm_log_requests r ON r.tenant_id = $1::uuid AND r.job_id = $2::uuid \
          AND r.generation = g.generation \
     LEFT JOIN job_objects o ON o.tenant_id = $1::uuid AND o.job_id = $2::uuid \
          AND o.generation = g.generation AND o.kind = $3 AND o.state = 'finished' \
     ORDER BY g.generation";

/// A row of [`LIST_SQL`].
#[derive(sqlx::FromRow)]
struct Listed {
    generation: i64,
    state: Option<String>,
    size_bytes: Option<i64>,
    digest: Option<String>,
}

impl Listed {
    fn document(self) -> Value {
        let mut entry = Map::new();
        entry.insert("generation".to_owned(), json!(self.generation));
        if let Some(state) = self.state {
            entry.insert("requestState".to_owned(), json!(state));
        }
        if let (Some(size), Some(digest)) = (self.size_bytes, self.digest) {
            entry.insert("sizeBytes".to_owned(), json!(size));
            entry.insert("sha256".to_owned(), json!(digest));
        }
        Value::Object(entry)
    }
}

/// The entries of the job `job_id`, or `None` when the operator may not read it.
async fn entries(
    pool: &PgPool,
    operator: &SessionOperator,
    job_id: &str,
) -> Result<Option<Vec<Listed>>, sqlx::Error> {
    let Some((mut tx, _)) = read_listed(pool, operator, job_id).await? else {
        return Ok(None);
    };
    sqlx::query_as(LIST_SQL)
        .bind(&operator.tenant_id)
        .bind(job_id)
        .bind(COMM_LOG_KIND)
        .fetch_all(&mut *tx)
        .await
        .map(Some)
}

/// `GET /api/v1/jobs/{jobId}/comm-logs`: 200 with `{"commLogs": [...]}`.
pub async fn list(
    State(logs): State<CommLogs>,
    Extension(operator): Extension<SessionOperator>,
    job_id: Result<Path<String>, PathRejection>,
) -> Response {
    let job_id = match path_job_id(job_id) {
        Ok(job_id) => job_id,
        Err(problem) => return problem.into_response(),
    };
    match entries(&logs.0.pool, &operator, &job_id).await {
        Ok(Some(rows)) => {
            let logs: Vec<Value> = rows.into_iter().map(Listed::document).collect();
            ok_json(json!({ "commLogs": logs }))
        }
        Ok(None) => no_such_job().into_response(),
        Err(error) => logs.0.unavailable(&error),
    }
}

/// What the database says of one generation's log for a caller.
enum Found {
    NoSuchJob,
    NoLog,
    /// The finished log, with its generation.
    Log(u64, FinishedObject),
}

/// The job under the read's rule and the finished log of `generation`, in one transaction.
async fn lookup(
    pool: &PgPool,
    operator: &SessionOperator,
    job_id: &str,
    generation: Option<u64>,
) -> Result<Found, sqlx::Error> {
    let Some((mut tx, _)) = read_listed(pool, operator, job_id).await? else {
        return Ok(Found::NoSuchJob);
    };
    let Some(generation) = generation else {
        return Ok(Found::NoLog);
    };
    let tenant = &operator.tenant_id;
    let log = finished_object(&mut tx, tenant, job_id, generation, COMM_LOG_KIND).await?;
    Ok(log.map_or(Found::NoLog, |log| Found::Log(generation, log)))
}

/// The generation a path names: decimal digits without a leading zero that the database's column
/// can hold.
fn parse_generation(text: &str) -> Option<u64> {
    let leading_zero = text.len() > 1 && text.starts_with('0');
    if leading_zero || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let generation = text.parse::<i64>().ok()?;
    u64::try_from(generation).ok()
}

fn not_available() -> Response {
    Problem::with_code(
        StatusCode::NOT_FOUND,
        "The job has no stored communication log of this generation",
        "COMM_LOG_NOT_AVAILABLE",
    )
    .into_response()
}

/// `GET /api/v1/jobs/{jobId}/comm-logs/{generation}`: 200 with the log as
/// `application/x-ndjson`, sent as it is read.
pub async fn read(
    State(logs): State<CommLogs>,
    Extension(operator): Extension<SessionOperator>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let (job_id, generation) = match path_job_id(path) {
        Ok(path) => path,
        Err(problem) => return problem.into_response(),
    };
    let generation = parse_generation(&generation);
    let inner = &*logs.0;
    match lookup(&inner.pool, &operator, &job_id, generation).await {
        Ok(Found::Log(generation, object)) => {
            serve(&logs, &operator, &job_id, generation, &object).await
        }
        Ok(Found::NoSuchJob) => no_such_job().into_response(),
        Ok(Found::NoLog) => not_available(),
        Err(error) => inner.unavailable(&error),
    }
}

/// Opens the object and answers with it.
async fn serve(
    logs: &CommLogs,
    operator: &SessionOperator,
    job: &str,
    generation: u64,
    object: &FinishedObject,
) -> Response {
    let inner = &*logs.0;
    let (key, digest) = match object_address(object) {
        Ok(address) => address,
        Err((what, why)) => return inner.damaged(job, what, &why),
    };
    let Some(store) = inner.store.as_deref() else {
        return store_unavailable();
    };
    let Ok(slot) = Arc::clone(&inner.slots).try_acquire_owned() else {
        inner.warn(
            Warning::Busy,
            job,
            "refused: too many logs are being read",
            "",
        );
        return too_many_reads("Too many communication logs are being read");
    };
    let body = match store.get(&key).await {
        Ok(body) => body,
        Err(error @ (StoreError::NotFound | StoreError::NotFinished)) => {
            // The retention pass may have deleted the object after its row was read.
            return match lookup(&inner.pool, operator, job, Some(generation)).await {
                Ok(Found::Log(_, now)) if now.storage_key == object.storage_key => inner.damaged(
                    job,
                    "the store does not hold the recorded log",
                    &error.to_string(),
                ),
                Ok(Found::NoSuchJob) => no_such_job().into_response(),
                Ok(Found::Log(..) | Found::NoLog) => not_available(),
                Err(error) => inner.unavailable(&error),
            };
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
    if body.length != object.size {
        return inner.damaged(
            job,
            "the stored log does not match its record",
            &format!(
                "the store announces {} bytes, {} are recorded",
                body.length, object.size
            ),
        );
    }
    let mut transfer = Transfer {
        reader: body.reader,
        hasher: Sha256::new(),
        left: object.size,
        digest,
        held: None,
        ended: false,
        _slot: slot,
    };
    if object.size == 0 {
        // No piece could be held back: the answer's head would already be the whole answer.
        return match transfer.next().await {
            Ok(_) => log_response(Body::empty(), job, generation, 0, inner),
            Err(broken @ Broken::Read(_)) => {
                inner.warn(
                    Warning::Store,
                    job,
                    "the object could not be read",
                    &broken.to_string(),
                );
                store_unavailable()
            }
            Err(broken) => inner.damaged(
                job,
                "the stored log does not match its record",
                &broken.to_string(),
            ),
        };
    }
    let pieces = stream::try_unfold(
        (transfer, logs.clone(), job.to_owned()),
        |(mut transfer, logs, job)| async move {
            match transfer.next().await {
                Ok(piece) => Ok(piece.map(|piece| (piece, (transfer, logs, job)))),
                Err(broken) => {
                    let reason = match broken {
                        Broken::Read(_) => Warning::Store,
                        Broken::Short { .. } | Broken::Long | Broken::Digest => Warning::Damaged,
                    };
                    logs.0.warn(
                        reason,
                        &job,
                        "the answer was broken off",
                        &broken.to_string(),
                    );
                    Err(io::Error::other(broken))
                }
            }
        },
    );
    log_response(
        Body::from_stream(pieces),
        job,
        generation,
        object.size,
        inner,
    )
}

/// The 200 of a log of `size` bytes: a download that is not cached, and that a browser which
/// opens it as a page runs and loads nothing of.
fn log_response(body: Body, job: &str, generation: u64, size: u64, inner: &Inner) -> Response {
    // The job's ID is a canonical UUID, or it would not have been found.
    let disposition = match HeaderValue::from_str(&format!(
        "attachment; filename=\"{job}.g{generation}.commlog.jsonl\""
    )) {
        Ok(value) => value,
        Err(error) => {
            return inner.damaged(job, "the file name is no header value", &error.to_string());
        }
    };
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(POLICY),
    );
    response
}

/// Why a log's bytes cannot be sent to their end.
#[derive(Debug, thiserror::Error)]
enum Broken {
    #[error("the object could not be read to its end: {0}")]
    Read(#[source] io::Error),
    #[error("the object ends {missing} bytes before the recorded length")]
    Short { missing: u64 },
    #[error("the object is longer than the recorded length")]
    Long,
    #[error("the SHA-256 differs")]
    Digest,
}

/// One object being read and judged, a piece behind what was read.
struct Transfer {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    hasher: Sha256,
    /// The bytes the row records that have not been read.
    left: u64,
    /// The SHA-256 the row records.
    digest: [u8; 32],
    /// The last piece read, which is given out once another follows it or the whole object has
    /// been judged.
    held: Option<Bytes>,
    ended: bool,
    _slot: OwnedSemaphorePermit,
}

impl Transfer {
    /// The next piece to send, or `None` after the last one.
    async fn next(&mut self) -> Result<Option<Bytes>, Broken> {
        while !self.ended {
            let mut piece = Vec::with_capacity(PIECE);
            let read = self
                .reader
                .read_buf(&mut piece)
                .await
                .map_err(Broken::Read)? as u64;
            if read == 0 {
                self.ended = true;
                if self.left != 0 {
                    return Err(Broken::Short { missing: self.left });
                }
                if <[u8; 32]>::from(self.hasher.finalize_reset()) != self.digest {
                    return Err(Broken::Digest);
                }
                return Ok(self.held.take());
            }
            self.left = self.left.checked_sub(read).ok_or(Broken::Long)?;
            self.hasher.update(&piece);
            if let Some(before) = self.held.replace(Bytes::from(piece)) {
                return Ok(Some(before));
            }
        }
        Ok(None)
    }
}
