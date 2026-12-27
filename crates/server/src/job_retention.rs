//! The removal of the details of jobs whose retention date has passed (design 4.3, ADR-589): one
//! task of the hub's set that passes as the server starts and then every
//! [`PERIOD`](crate::retention_pass::PERIOD).
//!
//! A job's details are its events (`agent_events`) and its `failure_detail`. They are removed once
//! the job's `retain_until` is before the database's UTC date, and the job is marked with
//! `details_removed_at`, so that no later pass looks at it. The job's row, its failure and
//! procedure codes, its stored objects and every audit row stay. A report that ends or reopens a
//! marked job clears the mark ([`crate::agent_events`]).
//!
//! An event that no unmarked job holds (it names no job, a job the tenant has no row of, or a
//! marked job) is dated by its receipt: it is removed once the UTC date of `received_at` plus the
//! setting's months is before the UTC date. An event of an unmarked job follows its job, however
//! old it is. No event's removal moves the agent's cursor, so an agent that sends a removed event
//! again is answered with the cursor.
//!
//! A pass takes each tenant that has a `jobResult` setting in turn: first batches of jobs, then
//! batches of receipt-dated events, each of at most [`LIMIT`](crate::retention_pass::LIMIT) rows,
//! oldest first, in a READ COMMITTED transaction of its own with the 5-second timeouts. A batch
//! takes the tenant's retention-setting lock in the shared form as a statement of its own
//! (ADR-587), then locks its job or event rows, skipping those another transaction holds. It waits
//! for that lock while it holds nothing; a job batch's delete of its jobs' events can also wait for
//! an event row a receipt-dated batch holds, which waits for no job row. A batch of jobs commits
//! when it marked one, also when there was nothing to remove. A batch that removed something writes
//! one `retentionJobDetailsRemoved` audit row. The pass goes on with a tenant's jobs, or events,
//! while a batch was full. A batch that fails is undone whole, ends that tenant's part of the pass
//! and is logged at most once a minute; the pass goes on with the next tenant, and the next pass
//! tries again.

use std::sync::Arc;

use sqlx::PgPool;
use tokio::sync::watch;

use crate::audit;
use crate::retention_pass::{self, Gate, Settings};
use crate::retention_settings::{job_retain_until, past_its_date};

/// The SQL expression, as a string literal, for midnight UTC after the date that is `$months`
/// months before the date `$today` (both SQL expressions). Every instant whose UTC date plus
/// `$months` months is before `$today` is before it, and at a month end so are some whose date has
/// not passed.
macro_rules! midnight_after {
    ($today:literal, $months:literal) => {
        concat!(
            "(((",
            $today,
            " - ",
            $months,
            " * interval '1 month')::date + 1)::timestamp AT TIME ZONE 'UTC')"
        )
    };
}

/// The SQL expression, as a string literal, for the instant before which a job of the tenant `$1`
/// must have ended, or an event been received, for its date to have passed; null without a
/// setting. It lets an index on the instant bound the rows, and the date itself is judged too.
macro_rules! date_may_have_passed {
    () => {
        concat!(
            "(SELECT ",
            midnight_after!("(now() AT TIME ZONE 'UTC')::date", "months"),
            " FROM retention_settings WHERE tenant_id = $1::uuid AND kind = 'jobResult')"
        )
    };
}

/// The bound of the pass's two candidate statements, over the columns `today` and `months`.
/// Tests only.
#[doc(hidden)]
pub const BOUND_SQL: &str = midnight_after!("today", "months");

/// The retention date of an end or a receipt at the column `instant`, for the tenant `$1`, as the
/// pass computes it. Tests only.
#[doc(hidden)]
pub const DATE_SQL: &str = job_retain_until!("instant", "$1::uuid");

/// The tenants that have a `jobResult` setting, in the order of their IDs.
const TENANTS_SQL: &str =
    "SELECT tenant_id::text FROM retention_settings WHERE kind = 'jobResult' ORDER BY 1";

/// Locks at most `$2` unmarked jobs of the tenant `$1` that are past their date, oldest end
/// first (and so oldest date first), skipping rows another transaction holds.
const JOBS_SQL: &str = concat!(
    "SELECT id::text FROM jobs WHERE tenant_id = $1::uuid AND details_removed_at IS NULL \
     AND finished_at < ",
    date_may_have_passed!(),
    " AND ",
    past_its_date!("retain_until"),
    " ORDER BY finished_at, id LIMIT $2 FOR NO KEY UPDATE SKIP LOCKED"
);

/// Removes the events and the failure detail of the jobs `$2` of the tenant `$1`, which this
/// transaction has locked, and marks them. It answers the number of events removed and of failure
/// details cleared, and the jobs' first and last retention date.
const REMOVE_SQL: &str = "WITH due AS ( \
       SELECT retain_until, failure_detail IS NOT NULL AS had_detail FROM jobs \
       WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])), \
     gone AS ( \
       DELETE FROM agent_events WHERE tenant_id = $1::uuid AND job_id = ANY($2::uuid[]) \
       RETURNING 1), \
     marked AS ( \
       UPDATE jobs SET failure_detail = NULL, details_removed_at = now() \
       WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])) \
     SELECT (SELECT count(*) FROM gone), count(*) FILTER (WHERE had_detail), \
         min(retain_until)::text, max(retain_until)::text \
     FROM due";

/// Removes at most `$2` events of the tenant `$1` that are dated by their receipt and past that
/// date, oldest receipt first, skipping rows another transaction holds. It answers their number
/// and their first and last date.
const RECEIVED_SQL: &str = concat!(
    "WITH due AS ( \
       SELECT e.agent_id, e.seq, ",
    job_retain_until!("e.received_at", "$1::uuid"),
    " AS date FROM agent_events e WHERE e.tenant_id = $1::uuid AND e.received_at < ",
    date_may_have_passed!(),
    " AND ",
    past_its_date!(job_retain_until!("e.received_at", "$1::uuid")),
    " AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.tenant_id = e.tenant_id \
           AND j.id = e.job_id AND j.details_removed_at IS NULL) \
       ORDER BY e.received_at, e.agent_id, e.seq LIMIT $2 FOR UPDATE OF e SKIP LOCKED), \
     gone AS ( \
       DELETE FROM agent_events e USING due \
       WHERE e.tenant_id = $1::uuid AND e.agent_id = due.agent_id AND e.seq = due.seq \
       RETURNING due.date) \
     SELECT count(*), min(date)::text, max(date)::text FROM gone"
);

/// What a pass did, by committed batches.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// The jobs marked.
    pub jobs: u64,
    /// The events removed with their jobs.
    pub events: u64,
    /// The events removed by the date of their receipt.
    pub events_without_job: u64,
    /// The failure details cleared.
    pub failure_details: u64,
    /// The tenants whose part of the pass a failed batch ended.
    pub failed_tenants: u64,
}

fn counted(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// One batch of jobs of `tenant`, committed if it marked one; its counts are added to `report`.
/// Answers the number of jobs marked.
async fn job_batch(
    pool: &PgPool,
    tenant: &str,
    limit: u32,
    report: &mut Report,
) -> Result<u64, sqlx::Error> {
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
    let jobs: Vec<String> = sqlx::query_scalar(JOBS_SQL)
        .bind(tenant)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
    if jobs.is_empty() {
        return Ok(0);
    }
    type Removed = (i64, i64, Option<String>, Option<String>);
    let (events, failure_details, oldest, newest): Removed = sqlx::query_as(REMOVE_SQL)
        .bind(tenant)
        .bind(&jobs)
        .fetch_one(&mut *tx)
        .await?;
    if let (Some(oldest), Some(newest)) = (oldest, newest)
        && (events > 0 || failure_details > 0)
    {
        audit::retention_job_details_removed(
            &mut tx,
            tenant,
            &audit::JobDetailsRemoval {
                events,
                events_without_job: 0,
                failure_details,
                oldest_retain_until: &oldest,
                newest_retain_until: &newest,
            },
        )
        .await?;
    }
    tx.commit().await?;
    let marked = jobs.len() as u64;
    report.jobs += marked;
    report.events += counted(events);
    report.failure_details += counted(failure_details);
    Ok(marked)
}

/// One batch of receipt-dated events of `tenant`, committed if it removed one. Answers the number
/// removed.
async fn received_batch(pool: &PgPool, tenant: &str, limit: u32) -> Result<u64, sqlx::Error> {
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
    let (events, oldest, newest): (i64, Option<String>, Option<String>) =
        sqlx::query_as(RECEIVED_SQL)
            .bind(tenant)
            .bind(i64::from(limit))
            .fetch_one(&mut *tx)
            .await?;
    // No row was removed only if there is no oldest date.
    let (Some(oldest), Some(newest)) = (oldest, newest) else {
        return Ok(0);
    };
    audit::retention_job_details_removed(
        &mut tx,
        tenant,
        &audit::JobDetailsRemoval {
            events: 0,
            events_without_job: events,
            failure_details: 0,
            oldest_retain_until: &oldest,
            newest_retain_until: &newest,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(counted(events))
}

/// The batches of one tenant: the jobs', then the receipt-dated events'.
async fn remove_of(
    pool: &PgPool,
    tenant: &str,
    limit: u32,
    report: &mut Report,
) -> Result<(), sqlx::Error> {
    // A batch that was not full, or took nothing, has nothing behind it.
    let more = |taken: u64| taken > 0 && taken >= u64::from(limit);
    while more(job_batch(pool, tenant, limit, report).await?) {}
    loop {
        let events = received_batch(pool, tenant, limit).await?;
        report.events_without_job += events;
        if !more(events) {
            return Ok(());
        }
    }
}

/// One pass over every tenant that has a setting. A failed batch is counted and warned about
/// (through `gate`); only the failure of the read of the tenants is returned.
async fn pass(pool: &PgPool, limit: u32, gate: &Gate) -> Result<Report, sqlx::Error> {
    let mut report = Report::default();
    for tenant in retention_pass::tenants(pool, TENANTS_SQL).await? {
        if let Err(error) = remove_of(pool, &tenant, limit, &mut report).await {
            report.failed_tenants += 1;
            retention_pass::batch_failed(
                gate,
                &tenant,
                &error,
                "a batch of expired job details was not removed; the next pass tries again",
            );
        }
    }
    Ok(report)
}

/// One pass with batches of at most `limit`, for a test that needs it at a moment it chooses.
/// Tests only.
#[doc(hidden)]
pub async fn remove_expired(pool: &PgPool, limit: u32) -> Result<Report, sqlx::Error> {
    pass(pool, limit, &Gate::default()).await
}

/// Runs the passes until the stop ([`retention_pass::run`]).
pub(crate) async fn run(pool: PgPool, stopping: watch::Receiver<bool>, settings: Settings) {
    retention_pass::run(
        stopping,
        settings,
        "the pass over expired job details failed; it is tried again at the next tick",
        move |limit, gate: Arc<Gate>| {
            let pool = pool.clone();
            async move {
                let report = pass(&pool, limit, &gate).await?;
                // A pass that only marked jobs removed nothing.
                if report.events > 0 || report.events_without_job > 0 || report.failure_details > 0
                {
                    tracing::info!(
                        jobs = report.jobs,
                        events = report.events,
                        events_without_job = report.events_without_job,
                        failure_details = report.failure_details,
                        "expired job details were removed"
                    );
                }
                Ok(report.failed_tenants == 0)
            }
        },
    )
    .await;
}
