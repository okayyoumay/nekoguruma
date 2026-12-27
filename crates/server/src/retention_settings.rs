//! The retention setting per tenant and record kind (design 4.3, ADR-237, ADR-587):
//! `GET /api/v1/retention-settings`, `PUT` and `DELETE /api/v1/retention-settings/{kind}`, and the
//! retention date that a job's end writes from it. The one kind is `jobResult`.
//!
//! An administrator (the role `admin` with no scope) sets, removes and lists the settings. A
//! job's `retain_until` is the UTC date of its `finished_at` plus the setting's months (a month
//! end is clamped, as PostgreSQL adds months), and is null for an open job or a tenant without
//! the setting. A change recomputes, in its own transaction, the date of every ended job of the
//! tenant and then of the `procedure` datasets, which follow their job.
//!
//! A change takes a per-tenant advisory lock in the exclusive form; every transaction that writes
//! `finished_at` takes it in the shared form, as a statement of its own before the statement that
//! reads the setting, in a READ COMMITTED transaction. No transaction waits for the shared form
//! while it holds the row lock of a job that is already committed as ended.
//!
//! A request is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (403 for the Origin, 401, 503, 500), the caller's
//! permission (403), the kind (404), the body of a `PUT` (at most [`MAX_BODY`] bytes, 413; 408;
//! broken, 400), its Content-Type and members (400), the months (422
//! `RETENTION_MONTHS_OUT_OF_BOUNDS`) and the transaction, which judges the permission again
//! (403, 503, 500).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool};

use crate::audit;
use crate::db;
use crate::health::may_log;
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::{Problem, database_failure};
use crate::record_templates::template::Object;
use crate::register::closing;
use crate::work_records::parsed_body;

/// The path of the list.
pub const PATH: &str = "/api/v1/retention-settings";
/// The path of one record kind's setting.
pub const SETTING_PATH: &str = "/api/v1/retention-settings/{kind}";
/// The largest body of a `PUT`, in bytes; exactly this many pass.
pub const MAX_BODY: usize = 1024;
/// The bounds of a period, in months; the table's CHECK holds the same.
const MONTHS: std::ops::RangeInclusive<i64> = 1..=1200;
/// The record kind of a job's result (ADR-557), the only one there is a setting for.
const JOB_RESULT: &str = "jobResult";
/// A refusal, or a database failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The SQL expression, as a string literal, for the retention date of a job of the tenant
/// `$tenant` that ended at `$finished` (both SQL expressions): null without a `jobResult` setting
/// or without an end. Every statement that writes `jobs.retain_until` from a setting uses it.
macro_rules! job_retain_until {
    ($finished:literal, $tenant:literal) => {
        concat!(
            "(((",
            $finished,
            ") AT TIME ZONE 'UTC')::date + (SELECT months FROM retention_settings \
              WHERE tenant_id = ",
            $tenant,
            " AND kind = 'jobResult') * interval '1 month')::date"
        )
    };
}
pub(crate) use job_retain_until;

/// The SQL expression, as a string literal, for the key of the advisory lock of the setting of
/// the tenant whose ID is the text `$tenant`.
macro_rules! lock_key {
    ($tenant:literal) => {
        concat!("hashtextextended('retentionSetting/' || ", $tenant, ", 0)")
    };
}

/// Takes the setting's lock of `tenant` in the shared form until the transaction ends. It is to
/// run before the statement that reads the setting, and before the transaction locks the row of a
/// job that may have ended.
pub(crate) async fn lock_shared(tx: &mut PgConnection, tenant: &str) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "SELECT pg_advisory_xact_lock_shared(",
        lock_key!("$1"),
        ")"
    ))
    .bind(tenant)
    .execute(tx)
    .await?;
    Ok(())
}

/// [`lock_shared`] for the tenant of the agent `agent`; nothing is locked for an unknown agent.
pub(crate) async fn lock_shared_of_agent(
    tx: &mut PgConnection,
    agent: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "SELECT pg_advisory_xact_lock_shared(",
        lock_key!("tenant_id::text"),
        ") FROM agents WHERE id = $1::uuid"
    ))
    .bind(agent)
    .execute(tx)
    .await?;
    Ok(())
}

/// A job that a statement ended: its tenant's ID and its own.
pub(crate) type EndedJob = (String, String);

/// Writes the retention date of the jobs a statement over several jobs has just ended in this
/// READ COMMITTED transaction: it takes each tenant's lock ([`lock_shared`]) in the order of the
/// IDs, then writes the dates. The rows were open before this transaction, so a change that holds
/// a lock does not wait for them.
pub(crate) async fn date_ended(
    tx: &mut PgConnection,
    ended: &[EndedJob],
) -> Result<(), sqlx::Error> {
    if ended.is_empty() {
        return Ok(());
    }
    let tenants: BTreeSet<&str> = ended.iter().map(|(tenant, _)| tenant.as_str()).collect();
    for tenant in tenants {
        lock_shared(tx, tenant).await?;
    }
    let (tenants, jobs): (Vec<&str>, Vec<&str>) = ended
        .iter()
        .map(|(tenant, job)| (tenant.as_str(), job.as_str()))
        .unzip();
    sqlx::query(concat!(
        "UPDATE jobs SET retain_until = ",
        job_retain_until!("jobs.finished_at", "jobs.tenant_id"),
        " FROM unnest($1::uuid[], $2::uuid[]) AS e(tenant_id, id) \
          WHERE jobs.tenant_id = e.tenant_id AND jobs.id = e.id"
    ))
    .bind(tenants)
    .bind(jobs)
    .execute(tx)
    .await?;
    Ok(())
}

/// The dates of the tenant's ended jobs, from its setting as this transaction sees it; a row that
/// keeps its date is not written.
const RECOMPUTE_JOBS_SQL: &str = concat!(
    "UPDATE jobs SET retain_until = ",
    job_retain_until!("jobs.finished_at", "$1::uuid"),
    " WHERE tenant_id = $1::uuid AND finished_at IS NOT NULL AND retain_until IS DISTINCT FROM ",
    job_retain_until!("jobs.finished_at", "$1::uuid"),
);

/// The `procedure` datasets take their job's date (design 4.3, ADR-583). A statement after
/// [`RECOMPUTE_JOBS_SQL`], so that it sees a dataset made while that one waited for its job.
const RECOMPUTE_DATASETS_SQL: &str = "UPDATE datasets d SET retain_until = j.retain_until \
     FROM jobs j WHERE d.tenant_id = $1::uuid AND j.tenant_id = d.tenant_id AND j.id = d.job_id \
     AND d.kind = 'procedure' AND d.retain_until IS DISTINCT FROM j.retain_until";

const ADMIN_SQL: &str = concat!("SELECT ", db::unscoped_role!("admin"));

/// The state of the three routes: the pool and the log gates.
#[derive(Debug, Clone)]
pub struct RetentionSettings(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    pool: PgPool,
    not_admin: Mutex<Option<Instant>>,
    database: [Mutex<Option<Instant>>; 2],
}

impl RetentionSettings {
    pub fn new(pool: PgPool) -> RetentionSettings {
        RetentionSettings(Arc::new(Inner {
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
            "retention settings",
            ["Retention settings unavailable", "The request failed"],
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
                "retention settings refused: the caller is not an admin with an empty scope"
            );
        }
        closing(
            StatusCode::FORBIDDEN,
            "Not permitted to manage retention settings",
        )
    }

    /// The answer that refuses the caller before the kind and the body are looked at.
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

/// A setting as the API gives it.
#[derive(Debug, sqlx::FromRow, Serialize)]
struct Setting {
    kind: String,
    months: i32,
}

/// The body of a `PUT`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSetting {
    months: i64,
}

/// The months of a body that is an object of exactly one integer `months`.
fn new_setting(body: &[u8]) -> Option<i64> {
    serde_json::from_slice::<Object<NewSetting>>(body)
        // At `debug`: the client's own mistake.
        .inspect_err(|error| tracing::debug!(error = %error, "a retention setting is refused"))
        .ok()
        .map(|Object(new)| new.months)
}

/// What the writing transaction did.
enum Change {
    /// The caller is no unscoped administrator; nothing was written.
    Refused,
    /// The setting already was as asked; nothing was written.
    Unchanged,
    Changed {
        jobs: u64,
        datasets: u64,
    },
}

/// Stores `months` as the tenant's `jobResult` setting, or removes it when `months` is `None`,
/// recomputes the dates and writes the audit row, in one transaction. Read committed is stated,
/// so that each statement after the lock sees what was committed before the lock was granted.
async fn change(
    pool: &PgPool,
    operator: &SessionOperator,
    months: Option<i32>,
) -> Result<Change, sqlx::Error> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query(concat!(
        "SELECT pg_advisory_xact_lock(",
        lock_key!("$1"),
        ")"
    ))
    .bind(tenant)
    .execute(&mut *tx)
    .await?;
    if !db::holds_role_in(&mut tx, ADMIN_SQL, tenant, &operator.operator_id).await? {
        return Ok(Change::Refused);
    }
    let previous: Option<(i32,)> = sqlx::query_as(
        "SELECT months FROM retention_settings WHERE tenant_id = $1::uuid AND kind = $2",
    )
    .bind(tenant)
    .bind(JOB_RESULT)
    .fetch_optional(&mut *tx)
    .await?;
    let previous = previous.map(|(months,)| months);
    if previous == months {
        return Ok(Change::Unchanged);
    }
    match months {
        Some(months) => {
            sqlx::query(
                "INSERT INTO retention_settings (tenant_id, kind, months) \
                 VALUES ($1::uuid, $2, $3) ON CONFLICT (tenant_id, kind) \
                 DO UPDATE SET months = EXCLUDED.months, updated_at = clock_timestamp()",
            )
            .bind(tenant)
            .bind(JOB_RESULT)
            .bind(months)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM retention_settings WHERE tenant_id = $1::uuid AND kind = $2")
                .bind(tenant)
                .bind(JOB_RESULT)
                .execute(&mut *tx)
                .await?;
        }
    }
    let jobs = sqlx::query(RECOMPUTE_JOBS_SQL)
        .bind(tenant)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let datasets = sqlx::query(RECOMPUTE_DATASETS_SQL)
        .bind(tenant)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    audit::retention_setting_changed(
        &mut tx,
        tenant,
        &operator.operator_id,
        &audit::RetentionChange {
            kind: JOB_RESULT,
            previous_months: previous,
            months,
            jobs,
            datasets,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Change::Changed { jobs, datasets })
}

/// [`change`] with its log line and its refusals answered; `done` answers a request that left the
/// setting as asked.
async fn apply(
    inner: &Inner,
    operator: &SessionOperator,
    months: Option<i32>,
    done: Response,
) -> Response {
    match change(&inner.pool, operator, months).await {
        Ok(Change::Refused) => inner.not_permitted(operator),
        Ok(Change::Unchanged) => done,
        Ok(Change::Changed { jobs, datasets }) => {
            tracing::info!(
                operator_id = %operator.operator_id,
                jobs,
                datasets,
                "retention setting changed"
            );
            done
        }
        Err(error) => inner.database_failure(&error),
    }
}

/// Refuses every kind but `jobResult`, spelled exactly so. The body of a request refused here is
/// not read, so the connection ends.
fn known_kind(kind: Result<Path<String>, PathRejection>) -> Result<(), Response> {
    let known = match kind {
        Ok(Path(kind)) => kind == JOB_RESULT,
        Err(rejection) => {
            // At `debug`: any signed-in caller can send one.
            tracing::debug!(error = %rejection, "a retention setting's path is refused");
            false
        }
    };
    if known {
        Ok(())
    } else {
        Err(closing(StatusCode::NOT_FOUND, "No such record kind"))
    }
}

/// `PUT /api/v1/retention-settings/{kind}`: 200 with the setting, whether it was made, changed or
/// already so.
pub async fn put(
    State(settings): State<RetentionSettings>,
    Extension(operator): Extension<SessionOperator>,
    kind: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let inner = &*settings.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    if let Err(response) = known_kind(kind) {
        return response;
    }
    let months = match parsed_body(
        request,
        MAX_BODY,
        new_setting,
        "The body is not a retention setting",
    )
    .await
    {
        Ok(months) => months,
        Err(response) => return response,
    };
    let Some(months) = i32::try_from(months)
        .ok()
        .filter(|_| MONTHS.contains(&months))
    else {
        return Problem::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The months are not 1 to 1200",
            "RETENTION_MONTHS_OUT_OF_BOUNDS",
        )
        .into_response();
    };
    let done = ok_json(json!({ "kind": JOB_RESULT, "months": months }));
    apply(inner, &operator, Some(months), done).await
}

/// `DELETE /api/v1/retention-settings/{kind}`: 204, whether or not there was a setting.
pub async fn delete(
    State(settings): State<RetentionSettings>,
    Extension(operator): Extension<SessionOperator>,
    kind: Result<Path<String>, PathRejection>,
) -> Response {
    let inner = &*settings.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    if let Err(response) = known_kind(kind) {
        return response;
    }
    let mut done = StatusCode::NO_CONTENT.into_response();
    done.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    apply(inner, &operator, None, done).await
}

/// The tenant's settings, or `None` when the caller is no unscoped administrator.
async fn read_all(
    pool: &PgPool,
    operator: &SessionOperator,
) -> Result<Option<Vec<Setting>>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let admin = db::holds_role_in(
        &mut tx,
        ADMIN_SQL,
        &operator.tenant_id,
        &operator.operator_id,
    )
    .await?;
    if !admin {
        return Ok(None);
    }
    sqlx::query_as(
        "SELECT kind, months FROM retention_settings WHERE tenant_id = $1::uuid \
         ORDER BY kind COLLATE \"C\"",
    )
    .bind(&operator.tenant_id)
    .fetch_all(&mut *tx)
    .await
    .map(Some)
}

/// `GET /api/v1/retention-settings`: 200 with the settings of the caller's tenant.
pub async fn list(
    State(settings): State<RetentionSettings>,
    Extension(operator): Extension<SessionOperator>,
) -> Response {
    let inner = &*settings.0;
    match read_all(&inner.pool, &operator).await {
        Ok(Some(rows)) => ok_json(json!({ "settings": rows })),
        Ok(None) => inner.not_permitted(&operator),
        Err(error) => inner.database_failure(&error),
    }
}
