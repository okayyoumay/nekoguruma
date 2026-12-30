//! VIN deletion requests (design 4.3, 15.2, ADR-604): `POST /api/v1/vin-deletions`,
//! `GET /api/v1/vin-deletions/{id}` and the task that carries the requests out. An administrator
//! (the role `admin` with no scope) asks for the VIN to be deleted from what the server holds of
//! its own tenant.
//!
//! The request's transaction records what it targets: the tenant's jobs that name the VIN at that
//! moment (`vin_deletion_jobs`) and the request's time. A job created afterwards with the same VIN
//! is not targeted. So that no job created before is missed, the request and every creation of a
//! job with a VIN take one advisory lock of the tenant and the VIN, the request's exclusive and a
//! creation's shared, held until their transactions end ([`lock_for_creation`]). While a request is in progress, a second one for the same VIN answers the
//! first.
//!
//! The task passes as the server starts and then every [`PERIOD`]. All it needs is in the rows, so
//! a restarted server goes on. A pass takes each request in progress:
//!
//! 1. Every targeted job that has ended and is not done yet, in a READ COMMITTED transaction of
//!    its own with the 5-second timeouts. The transaction takes the tenant's retention-setting
//!    lock in the shared form and then the job's row, skipping a held one, as a batch of
//!    [`crate::job_retention`] does, and removes the job's details with the same function and so
//!    in the same lock order: events and failure detail, stored objects (handed to the sweep),
//!    log requests and procedure dataset. Then it nulls the VIN of the job's audit rows and the
//!    job's `vin`, `request_hash` and `signed_job`. A job that has not ended, and one with an
//!    upload that may still finish, is left for a later pass.
//! 2. A sweep of the `removing` objects, as the retention pass makes.
//! 3. Transactions over the request: while a targeted job has not ended it is `waiting`; while
//!    one is not done, or an object of one is still to be deleted from the store, it is `pending`.
//!    Otherwise each removes a batch of the datasets of the VIN that have no job, and nulls the
//!    VIN of a batch of audit rows: those without a job (both only of what was stored before the
//!    request) and those of the targeted jobs that still hold it. The one whose batches are not
//!    full also nulls the VIN of the targeted jobs' checkpoints, deletes the vehicle's lock
//!    unless a job that is not targeted and has not ended holds it, writes the
//!    `vinDeletionCompleted` audit row and completes the request, which drops the VIN from the
//!    request's own row.
//!
//! Neither an answer nor a log line holds the VIN.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use shared_proto::{is_canonical_uuid, is_well_formed_vin};
use sqlx::{PgConnection, PgPool};
use tokio::sync::watch;

use crate::audit;
use crate::dataset_retention;
use crate::db;
use crate::health::may_log;
use crate::job_retention::{self, Sweep, SweepCursor};
use crate::operator_session::SessionOperator;
use crate::problem::{Problem, database_failure};
use crate::record_templates::template::Object;
use crate::register::closing;
use crate::retention_pass::{self, Gate};
use crate::storage::MultipartStore;
use crate::work_records::parsed_body;

/// The path requests are made at.
pub const PATH: &str = "/api/v1/vin-deletions";
/// The path of one request.
pub const REQUEST_PATH: &str = "/api/v1/vin-deletions/{id}";
/// The largest body of a `POST`, in bytes.
pub const MAX_BODY: usize = 1024;
/// The time between two passes of the task; the first runs at the start.
pub const PERIOD: Duration = Duration::from_secs(10);
/// A refusal, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

const ADMIN_SQL: &str = concat!("SELECT ", db::unscoped_role!("admin"));

/// The request's document, without the VIN.
const DOCUMENT_SQL: &str = concat!(
    "SELECT json_strip_nulls(json_build_object( \
         'id', r.id, 'state', r.state, 'requestedAt', ",
    db::utc_micros!("r.requested_at"),
    ", 'completedAt', ",
    db::utc_micros!("r.completed_at"),
    ", 'counts', json_build_object( \
             'jobsRedacted', r.jobs_redacted, 'eventsDeleted', r.events_deleted, \
             'failureDetailsRemoved', r.failure_details_removed, \
             'objectsRemoved', r.objects_removed, \
             'commLogRequestsRemoved', r.comm_log_requests_removed, \
             'datasetsRemoved', r.datasets_removed, \
             'workRecordsRemoved', r.work_records_removed, \
             'annotationsRemoved', r.annotations_removed, \
             'auditRowsRedacted', r.audit_rows_redacted, 'locksRemoved', r.locks_removed, \
             'jobsWaiting', (SELECT count(*) FROM vin_deletion_jobs d \
                 JOIN jobs j ON j.tenant_id = d.tenant_id AND j.id = d.job_id \
                 WHERE d.tenant_id = r.tenant_id AND d.request_id = r.id \
                     AND d.done_at IS NULL AND j.finished_at IS NULL))))::text \
     FROM vin_deletion_requests r WHERE r.tenant_id = $1::uuid AND r.id = $2::uuid"
);

/// The state of the two routes: the pool and the log gates.
#[derive(Debug, Clone)]
pub struct VinDeletions(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    pool: PgPool,
    not_admin: Mutex<Option<Instant>>,
    database: [Mutex<Option<Instant>>; 2],
}

impl VinDeletions {
    pub fn new(pool: PgPool) -> VinDeletions {
        VinDeletions(Arc::new(Inner {
            pool,
            not_admin: Mutex::new(None),
            database: [Mutex::new(None), Mutex::new(None)],
        }))
    }
}

impl Inner {
    fn database_failure(&self, error: &sqlx::Error) -> Response {
        database_failure(
            error,
            "VIN deletions",
            ["VIN deletions unavailable", "The request failed"],
            [&self.database[0], &self.database[1]],
            Instant::now(),
            LOG_EVERY,
        )
        .into_response()
    }

    fn not_permitted(&self, operator: &SessionOperator) -> Response {
        if may_log(&self.not_admin, Instant::now(), LOG_EVERY) {
            tracing::warn!(
                operator_id = %operator.operator_id,
                "VIN deletion refused: the caller is not an admin with an empty scope"
            );
        }
        closing(
            StatusCode::FORBIDDEN,
            "Not permitted to delete the data of a vehicle",
        )
    }

    /// The answer that refuses the caller before the body or the ID is looked at.
    async fn refuse_non_admin(&self, operator: &SessionOperator) -> Result<(), Response> {
        match db::holds_role(
            &self.pool,
            ADMIN_SQL,
            &operator.tenant_id,
            &operator.operator_id,
        )
        .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(self.not_permitted(operator)),
            Err(error) => Err(self.database_failure(&error)),
        }
    }
}

/// The body of a `POST`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDeletion {
    vin: String,
}

/// The VIN of a body that is an object of exactly one text `vin`.
fn new_deletion(body: &[u8]) -> Option<String> {
    // The parser's error is not logged: it can quote the body, which may hold a VIN.
    serde_json::from_slice::<Object<NewDeletion>>(body)
        .ok()
        .map(|Object(new)| new.vin)
}

fn answer(status: StatusCode, document: String) -> Response {
    let mut response = (status, document).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// What the creating transaction did.
enum Creation {
    /// The caller is no unscoped administrator; nothing was written.
    Refused,
    /// The request's document, whether this call made it or one in progress was there.
    Accepted(String),
    /// The request that was in the way completed each time before it could be read.
    Contended,
}

/// The SQL expression, as a string literal, for the key of the advisory lock of the VIN `$2` of
/// the tenant `$1`. The key is a hash that PostgreSQL holds in memory while the lock is held;
/// nothing derived from the VIN is stored.
macro_rules! vin_lock_key {
    () => {
        "hashtextextended('vinDeletion/' || $1 || '/' || $2, 0)"
    };
}

/// Takes the lock of `vin` of `tenant` in the shared form until the transaction ends. A
/// transaction that creates a job with a VIN takes it before it inserts the job, while it holds
/// no row lock, so that a VIN deletion request either targets the job or was made before it. Public
/// for a test that holds it at a moment it chooses.
#[doc(hidden)]
pub async fn lock_for_creation(
    tx: &mut PgConnection,
    tenant: &str,
    vin: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "SELECT pg_advisory_xact_lock_shared(",
        vin_lock_key!(),
        ")"
    ))
    .bind(tenant)
    .bind(vin)
    .execute(tx)
    .await?;
    Ok(())
}

/// Takes the lock of [`lock_for_creation`] exclusively: a request reads its targets after every
/// creation that inserted a job of the VIN has ended. Public as that function is.
#[doc(hidden)]
pub async fn lock_for_request(
    tx: &mut PgConnection,
    tenant: &str,
    vin: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "SELECT pg_advisory_xact_lock(",
        vin_lock_key!(),
        ")"
    ))
    .bind(tenant)
    .bind(vin)
    .execute(tx)
    .await?;
    Ok(())
}

/// Makes the request for `vin`, or finds the one in progress. A request made records its targets
/// and its `vinDeletionRequested` audit row in the same transaction. Read committed is stated:
/// the read after an insert that found the VIN taken must see the row another request committed.
async fn make(
    pool: &PgPool,
    operator: &SessionOperator,
    vin: &str,
) -> Result<Creation, sqlx::Error> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    if !db::holds_role_in(&mut tx, ADMIN_SQL, tenant, &operator.operator_id).await? {
        return Ok(Creation::Refused);
    }
    // Before the targets are read, which at read committed sees what committed while this waited.
    lock_for_request(&mut tx, tenant, vin).await?;
    // The request in the way can complete between the insert and the read; then it is made anew.
    for _ in 0..3 {
        let made: Option<String> = sqlx::query_scalar(
            "INSERT INTO vin_deletion_requests (tenant_id, id, requested_by, vin) \
             VALUES ($1::uuid, gen_random_uuid(), $2::uuid, $3) \
             ON CONFLICT (tenant_id, vin) WHERE state <> 'completed' DO NOTHING \
             RETURNING id::text",
        )
        .bind(tenant)
        .bind(&operator.operator_id)
        .bind(vin)
        .fetch_optional(&mut *tx)
        .await?;
        let id = match &made {
            Some(id) => {
                let jobs = sqlx::query(
                    "INSERT INTO vin_deletion_jobs (tenant_id, request_id, job_id) \
                     SELECT tenant_id, $2::uuid, id FROM jobs \
                     WHERE tenant_id = $1::uuid AND vin = $3",
                )
                .bind(tenant)
                .bind(id)
                .bind(vin)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                audit::vin_deletion_requested(&mut tx, tenant, &operator.operator_id, id, jobs)
                    .await?;
                id.clone()
            }
            None => {
                let open: Option<String> = sqlx::query_scalar(
                    "SELECT id::text FROM vin_deletion_requests \
                     WHERE tenant_id = $1::uuid AND vin = $2 AND state <> 'completed'",
                )
                .bind(tenant)
                .bind(vin)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(open) = open else {
                    continue;
                };
                open
            }
        };
        let document: String = sqlx::query_scalar(DOCUMENT_SQL)
            .bind(tenant)
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(Creation::Accepted(document));
    }
    Ok(Creation::Contended)
}

/// `POST /api/v1/vin-deletions`: 202 with the request.
pub async fn create(
    State(deletions): State<VinDeletions>,
    Extension(operator): Extension<SessionOperator>,
    request: Request,
) -> Response {
    let inner = &*deletions.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    let vin = match parsed_body(
        request,
        MAX_BODY,
        new_deletion,
        "The body is not a VIN deletion request",
    )
    .await
    {
        Ok(vin) => vin,
        Err(response) => return response,
    };
    if !is_well_formed_vin(&vin) {
        return Problem::new(StatusCode::BAD_REQUEST, "Invalid vin").into_response();
    }
    match make(&inner.pool, &operator, &vin).await {
        Ok(Creation::Accepted(document)) => answer(StatusCode::ACCEPTED, document),
        Ok(Creation::Refused) => inner.not_permitted(&operator),
        Ok(Creation::Contended) => {
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, "VIN deletions unavailable")
                .into_response()
        }
        Err(error) => inner.database_failure(&error),
    }
}

/// The request's document for a caller of its tenant, or `None`.
async fn find(pool: &PgPool, tenant: &str, id: &str) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query_scalar(DOCUMENT_SQL)
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
}

fn no_such_request() -> Response {
    Problem::new(StatusCode::NOT_FOUND, "No such VIN deletion request").into_response()
}

/// `GET /api/v1/vin-deletions/{id}`: 200 with the request.
pub async fn read(
    State(deletions): State<VinDeletions>,
    Extension(operator): Extension<SessionOperator>,
    id: Result<Path<String>, PathRejection>,
) -> Response {
    let inner = &*deletions.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    let id = match id {
        Ok(Path(id)) if is_canonical_uuid(&id) => id,
        Ok(_) => return no_such_request(),
        Err(rejection) => {
            tracing::debug!(error = %rejection, "a VIN deletion's path does not decode as text");
            return no_such_request();
        }
    };
    match find(&inner.pool, &operator.tenant_id, &id).await {
        Ok(Some(document)) => answer(StatusCode::OK, document),
        Ok(None) => no_such_request(),
        Err(error) => inner.database_failure(&error),
    }
}

/// What a pass did.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// The jobs redacted.
    pub jobs: u64,
    /// The requests completed.
    pub completed: u64,
    /// The transactions that failed.
    pub failures: u64,
    /// The uploads the sweep removed, object and row.
    pub swept: u64,
    /// The uploads the sweep had to leave.
    pub sweep_failures: u64,
}

/// The requests in progress of every tenant, oldest first.
const OPEN_SQL: &str = "SELECT tenant_id::text, id::text FROM vin_deletion_requests \
     WHERE state <> 'completed' ORDER BY requested_at, tenant_id, id";

/// At most `$4` ended jobs of the request `$2` of the tenant `$1` that are not done, after the
/// job ID `$3`.
const DUE_SQL: &str = "SELECT d.job_id::text FROM vin_deletion_jobs d \
     JOIN jobs j ON j.tenant_id = d.tenant_id AND j.id = d.job_id \
     WHERE d.tenant_id = $1::uuid AND d.request_id = $2::uuid AND d.done_at IS NULL \
         AND d.job_id > $3::uuid AND j.finished_at IS NOT NULL \
     ORDER BY d.job_id LIMIT $4";

/// Redacts the job `$3` of the request `$2` of the tenant `$1`, in a transaction of its own.
/// Answers whether it did; a job held by another transaction, one that has not ended, one with
/// an upload that may still finish and one already done are left.
async fn redact_job(
    pool: &PgPool,
    tenant: &str,
    request: &str,
    job: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
    let ended: Option<bool> = sqlx::query_scalar(
        "SELECT finished_at IS NOT NULL FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid \
         FOR NO KEY UPDATE SKIP LOCKED",
    )
    .bind(tenant)
    .bind(job)
    .fetch_optional(&mut *tx)
    .await?;
    if ended != Some(true) {
        return Ok(false);
    }
    // Read after the job's lock, so that another server's redaction of it is seen.
    let vin: Option<String> = sqlx::query_scalar(
        "SELECT r.vin FROM vin_deletion_requests r JOIN vin_deletion_jobs d \
             ON d.tenant_id = r.tenant_id AND d.request_id = r.id \
         WHERE r.tenant_id = $1::uuid AND r.id = $2::uuid AND d.job_id = $3::uuid \
             AND d.done_at IS NULL AND r.vin IS NOT NULL",
    )
    .bind(tenant)
    .bind(request)
    .bind(job)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(vin) = vin else {
        return Ok(false);
    };
    let jobs = [job.to_owned()];
    // The events and the failure detail go before the job's VIN (design 4.3).
    let Some(removed) = job_retention::remove_job_details(&mut tx, tenant, &jobs).await? else {
        return Ok(false);
    };
    // By the VIN too, which the audit table's index leads with.
    let audit_rows = sqlx::query(
        "UPDATE audit_log SET vin = NULL \
         WHERE tenant_id = $1::uuid AND vin = $2 AND job_id = $3::uuid",
    )
    .bind(tenant)
    .bind(&vin)
    .bind(job)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE jobs SET vin = NULL, request_hash = NULL, signed_job = NULL, \
             vin_redacted_at = now() \
         WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant)
    .bind(job)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE vin_deletion_jobs SET done_at = now() \
         WHERE tenant_id = $1::uuid AND request_id = $2::uuid AND job_id = $3::uuid",
    )
    .bind(tenant)
    .bind(request)
    .bind(job)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE vin_deletion_requests SET jobs_redacted = jobs_redacted + 1, \
             events_deleted = events_deleted + $3, objects_removed = objects_removed + $4, \
             datasets_removed = datasets_removed + $5, \
             audit_rows_redacted = audit_rows_redacted + $6, \
             failure_details_removed = failure_details_removed + $7, \
             comm_log_requests_removed = comm_log_requests_removed + $8, \
             work_records_removed = work_records_removed + $9, \
             annotations_removed = annotations_removed + $10 \
         WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant)
    .bind(request)
    .bind(removed.events)
    .bind(removed.objects)
    .bind(removed.datasets.datasets)
    .bind(db::bigint(audit_rows)?)
    .bind(removed.failure_details)
    .bind(removed.comm_log_requests)
    .bind(removed.datasets.work_records)
    .bind(removed.datasets.annotations)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Redacts every ended job of the request that is not done. A job's failure is counted and warned
/// about, and the others are taken all the same.
async fn redact_jobs(
    pool: &PgPool,
    tenant: &str,
    request: &str,
    limit: u32,
    gate: &Gate,
    report: &mut Report,
) -> Result<(), sqlx::Error> {
    let mut after = "00000000-0000-0000-0000-000000000000".to_owned();
    loop {
        let mut tx = pool.begin().await?;
        db::statement_timeouts(&mut tx).await?;
        let jobs: Vec<String> = sqlx::query_scalar(DUE_SQL)
            .bind(tenant)
            .bind(request)
            .bind(&after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        drop(tx);
        for job in &jobs {
            match redact_job(pool, tenant, request, job).await {
                Ok(done) => report.jobs += u64::from(done),
                Err(error) => failed(gate, tenant, &error, report),
            }
        }
        let full = jobs.len() as u64 >= u64::from(limit);
        match jobs.into_iter().next_back() {
            Some(last) if full => after = last,
            _ => return Ok(()),
        }
    }
}

/// Sets the state of the request `$2` of the tenant `$1` while it is in progress.
async fn set_state(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    request: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE vin_deletion_requests SET state = $3 \
         WHERE tenant_id = $1::uuid AND id = $2::uuid AND state <> $3",
    )
    .bind(tenant)
    .bind(request)
    .bind(state)
    .execute(tx)
    .await?;
    Ok(())
}

/// At most `$4` datasets of the VIN `$2` of the tenant `$1` that have no job and were stored
/// before `$3`.
const JOBLESS_DATASETS_SQL: &str = "SELECT id::text FROM datasets \
     WHERE tenant_id = $1::uuid AND vin = $2 AND job_id IS NULL AND created_at < $3::timestamptz \
     ORDER BY id LIMIT $4 FOR UPDATE";

/// Nulls the VIN of at most `$5` audit rows of the VIN `$2` of the tenant `$1`: those without a
/// job recorded before `$3`, and those of the jobs the request `$4` targets. The latter is a second
/// line of defence: a writer copies a job's VIN only under the job row's lock ([`crate::audit`]),
/// so a job's redaction leaves none.
const AUDIT_SQL: &str = "UPDATE audit_log SET vin = NULL \
     WHERE tenant_id = $1::uuid AND vin = $2 AND id IN ( \
         SELECT a.id FROM audit_log a WHERE a.tenant_id = $1::uuid AND a.vin = $2 \
             AND ((a.job_id IS NULL AND a.recorded_at < $3::timestamptz) \
                 OR a.job_id IN (SELECT d.job_id FROM vin_deletion_jobs d \
                     WHERE d.tenant_id = $1::uuid AND d.request_id = $4::uuid)) \
         LIMIT $5)";

/// What one transaction of [`finish`] did.
enum Finished {
    /// The request is completed.
    Completed,
    /// A batch was removed and there may be more: the next transaction goes on.
    More,
    /// Nothing to do in this pass: a targeted job or an object of one is left, or another server
    /// holds the request.
    Left,
}

/// Sets the request's state, or removes a batch of at most `limit` datasets and audit rows of
/// what has no job, and completes the request when nothing is left, in one transaction.
async fn finish(
    pool: &PgPool,
    tenant: &str,
    request: &str,
    limit: u32,
) -> Result<Finished, sqlx::Error> {
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
    let open: Option<(String, String)> = sqlx::query_as(
        "SELECT vin, requested_at::text FROM vin_deletion_requests \
         WHERE tenant_id = $1::uuid AND id = $2::uuid AND state <> 'completed' \
         FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant)
    .bind(request)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((vin, requested_at)) = open else {
        return Ok(Finished::Left);
    };
    let (unended, undone, removing): (i64, i64, bool) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE j.finished_at IS NULL), \
             count(*) FILTER (WHERE d.done_at IS NULL), \
             EXISTS (SELECT 1 FROM job_objects o JOIN vin_deletion_jobs t \
                     ON t.tenant_id = o.tenant_id AND t.job_id = o.job_id \
                 WHERE o.tenant_id = $1::uuid AND o.state = 'removing' \
                     AND t.request_id = $2::uuid) \
         FROM vin_deletion_jobs d \
         JOIN jobs j ON j.tenant_id = d.tenant_id AND j.id = d.job_id AND d.done_at IS NULL \
         WHERE d.tenant_id = $1::uuid AND d.request_id = $2::uuid",
    )
    .bind(tenant)
    .bind(request)
    .fetch_one(&mut *tx)
    .await?;
    if undone > 0 || removing {
        let state = if unended > 0 { "waiting" } else { "pending" };
        set_state(&mut tx, tenant, request, state).await?;
        tx.commit().await?;
        return Ok(Finished::Left);
    }
    let datasets: Vec<String> = sqlx::query_scalar(JOBLESS_DATASETS_SQL)
        .bind(tenant)
        .bind(&vin)
        .bind(&requested_at)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
    let full_of_datasets = datasets.len() as u64 >= u64::from(limit);
    let datasets = dataset_retention::remove_datasets(&mut tx, tenant, &datasets).await?;
    let audit_rows = sqlx::query(AUDIT_SQL)
        .bind(tenant)
        .bind(&vin)
        .bind(&requested_at)
        .bind(request)
        .bind(i64::from(limit))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query(
        "UPDATE vin_deletion_requests SET datasets_removed = datasets_removed + $3, \
             work_records_removed = work_records_removed + $4, \
             annotations_removed = annotations_removed + $5, \
             audit_rows_redacted = audit_rows_redacted + $6 \
         WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant)
    .bind(request)
    .bind(datasets.datasets)
    .bind(datasets.work_records)
    .bind(datasets.annotations)
    .bind(db::bigint(audit_rows)?)
    .execute(&mut *tx)
    .await?;
    if full_of_datasets || audit_rows >= u64::from(limit) {
        set_state(&mut tx, tenant, request, "pending").await?;
        tx.commit().await?;
        return Ok(Finished::More);
    }
    sqlx::query(
        "UPDATE job_checkpoints c SET vin = NULL FROM vin_deletion_jobs d \
         WHERE d.tenant_id = $1::uuid AND d.request_id = $2::uuid \
             AND c.tenant_id = d.tenant_id AND c.job_id = d.job_id AND c.vin IS NOT NULL",
    )
    .bind(tenant)
    .bind(request)
    .execute(&mut *tx)
    .await?;
    // The lock's row is locked first: the delete is then a later statement, which sees the job of
    // a take it waited for.
    sqlx::query("SELECT 1 FROM vehicle_locks WHERE tenant_id = $1::uuid AND vin = $2 FOR UPDATE")
        .bind(tenant)
        .bind(&vin)
        .execute(&mut *tx)
        .await?;
    let locks = sqlx::query(
        "DELETE FROM vehicle_locks l WHERE l.tenant_id = $1::uuid AND l.vin = $2 \
             AND NOT EXISTS (SELECT 1 FROM jobs j \
                 WHERE j.tenant_id = l.tenant_id AND j.id = l.job_id AND j.finished_at IS NULL \
                     AND NOT EXISTS (SELECT 1 FROM vin_deletion_jobs d \
                         WHERE d.tenant_id = j.tenant_id AND d.request_id = $3::uuid \
                             AND d.job_id = j.id))",
    )
    .bind(tenant)
    .bind(&vin)
    .bind(request)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE vin_deletion_requests SET state = 'completed', completed_at = now(), vin = NULL, \
             locks_removed = $3 \
         WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant)
    .bind(request)
    .bind(db::bigint(locks)?)
    .execute(&mut *tx)
    .await?;
    audit::vin_deletion_completed(&mut tx, tenant, request).await?;
    tx.commit().await?;
    Ok(Finished::Completed)
}

fn failed(gate: &Gate, tenant: &str, error: &sqlx::Error, report: &mut Report) {
    report.failures += 1;
    retention_pass::batch_failed(
        gate,
        tenant,
        error,
        "a step of a VIN deletion failed; the next pass tries again",
    );
}

/// One pass over the requests in progress. A failed transaction is counted and warned about
/// (through `gate`, and an upload left through `store_gate`); only the failure of the read of the
/// requests is returned.
async fn pass(
    pool: &PgPool,
    store: Option<&dyn MultipartStore>,
    limit: u32,
    gate: &Gate,
    store_gate: &Gate,
    cursor: &SweepCursor,
) -> Result<Report, sqlx::Error> {
    let mut report = Report::default();
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let open: Vec<(String, String)> = sqlx::query_as(OPEN_SQL).fetch_all(&mut *tx).await?;
    drop(tx);
    if open.is_empty() {
        return Ok(report);
    }
    for (tenant, request) in &open {
        if let Err(error) = redact_jobs(pool, tenant, request, limit, gate, &mut report).await {
            failed(gate, tenant, &error, &mut report);
        }
    }
    // Before the requests are finished: one is not completed while an object of its jobs is left.
    let mut swept = job_retention::Report::default();
    let mut sweep = store.map(|store| Sweep::new(pool, store, store_gate, cursor));
    job_retention::swept(&mut sweep, gate, &mut swept).await;
    report.swept = swept.swept;
    report.sweep_failures = swept.sweep_failures;
    for (tenant, request) in &open {
        loop {
            match finish(pool, tenant, request, limit).await {
                Ok(Finished::More) => continue,
                Ok(Finished::Completed) => report.completed += 1,
                Ok(Finished::Left) => {}
                Err(error) => failed(gate, tenant, &error, &mut report),
            }
            break;
        }
    }
    Ok(report)
}

/// One pass with pages of at most `limit` jobs and batches of at most `limit` rows, for a test that needs it at a moment it chooses.
/// Tests only.
#[doc(hidden)]
pub async fn delete_requested(
    pool: &PgPool,
    store: Option<&dyn MultipartStore>,
    limit: u32,
) -> Result<Report, sqlx::Error> {
    let (gate, store_gate) = (Gate::default(), Gate::default());
    pass(
        pool,
        store,
        limit,
        &gate,
        &store_gate,
        &SweepCursor::default(),
    )
    .await
}

/// The task's settings on a server that runs.
pub(crate) fn default_settings() -> retention_pass::Settings {
    retention_pass::Settings {
        period: PERIOD,
        ..retention_pass::Settings::default()
    }
}

/// Runs the passes until the stop ([`retention_pass::run`]).
pub(crate) async fn run(
    pool: PgPool,
    store: Option<Arc<dyn MultipartStore>>,
    stopping: watch::Receiver<bool>,
    settings: retention_pass::Settings,
) {
    let store_gate = Arc::new(Gate::default());
    let cursor = Arc::new(SweepCursor::default());
    retention_pass::run(
        stopping,
        settings,
        "the pass over VIN deletion requests failed; it is tried again at the next tick",
        move |limit, gate: Arc<Gate>| {
            let pool = pool.clone();
            let store = store.clone();
            let store_gate = Arc::clone(&store_gate);
            let cursor = Arc::clone(&cursor);
            async move {
                let store = store.as_deref();
                let report = pass(&pool, store, limit, &gate, &store_gate, &cursor).await?;
                if report.jobs > 0 || report.completed > 0 {
                    tracing::info!(
                        jobs = report.jobs,
                        completed = report.completed,
                        swept = report.swept,
                        "VIN deletions went on"
                    );
                }
                Ok(report.failures == 0 && report.sweep_failures == 0)
            }
        },
    )
    .await;
}
