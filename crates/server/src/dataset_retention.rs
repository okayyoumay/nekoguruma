//! The removal of datasets whose retention date has passed (design 4.3, ADR-588): one task of the
//! hub's set that passes as the server starts and then every [`PERIOD`].
//!
//! A dataset is removed once its `retain_until` is before the database's UTC date, so it is kept
//! through the whole of that day; one without a date is kept. The database removes its chunks,
//! work records (with their items and history) and annotations with it. The job of the dataset
//! loses `dataset_id` and gets `dataset_removed_at`, and no dataset is made for it again
//! ([`crate::datasets`]). The job's row, its stored objects, its request rows, its events and every
//! audit row stay.
//!
//! A pass reads the tenants that have a dataset past its date and removes each tenant's in batches
//! of at most [`LIMIT`], oldest date first, one READ COMMITTED transaction with the 5-second
//! timeouts per batch. A batch:
//!
//! 1. takes the tenant's retention-setting lock in the shared form, as a statement of its own, so
//!    that no change of the setting runs beside it (ADR-587);
//! 2. locks the datasets past their date, skipping those another transaction holds;
//! 3. locks their jobs' rows, again skipping held ones, and leaves a dataset whose job row it did
//!    not get; that dataset's row stays locked until the batch ends;
//! 4. deletes the datasets and marks the jobs;
//! 5. writes one `retentionRecordsRemoved` audit row for the batch, and commits.
//!
//! A batch waits only for the tenant's lock, while it holds nothing, and for rows of the records
//! it removes, which an item write holds. A pass goes on with a tenant while a batch locked
//! [`LIMIT`] datasets and removed at least one of them. A batch that fails is undone whole, ends that tenant's part of the pass and is logged
//! at most once in [`LOG_EVERY`]; the pass goes on with the next tenant, and the next pass tries
//! again. A skipped row waits for the next pass too. A pass that removes nothing writes nothing.
//! The task ends when the stop begins, in its wait and in its work, before the pool closes; the
//! open batch rolls back and the committed ones stay.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};

use crate::audit;
use crate::db::{failure, statement_timeouts};
use crate::health::may_log;
use crate::retention_settings;
use crate::session::now;

/// The time between two passes; the first runs at the start.
pub const PERIOD: Duration = Duration::from_secs(60 * 60);
/// The most datasets one transaction removes.
pub const LIMIT: u32 = 1000;
/// A failed batch is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The condition on a dataset row that its retention date has passed: the date is before the
/// database's UTC date, whatever the session's time zone.
macro_rules! past_its_date {
    () => {
        "retain_until < (now() AT TIME ZONE 'UTC')::date"
    };
}

/// The tenants that have a dataset past its date, in the order of their IDs, without locking a
/// row.
const TENANTS_SQL: &str = concat!(
    "SELECT DISTINCT tenant_id::text FROM datasets WHERE ",
    past_its_date!(),
    " ORDER BY 1"
);

/// Locks at most `$2` datasets of the tenant `$1` that are past their date, oldest date first,
/// skipping rows another transaction holds (a record or annotation being made holds its
/// dataset's).
const CANDIDATES_SQL: &str = concat!(
    "SELECT id::text, job_id::text FROM datasets WHERE tenant_id = $1::uuid AND ",
    past_its_date!(),
    " ORDER BY retain_until, id LIMIT $2 FOR UPDATE SKIP LOCKED"
);

/// Locks the rows of the jobs `$2` of the tenant `$1`, skipping held ones, and answers the jobs
/// that exist and were skipped.
const SKIPPED_JOBS_SQL: &str = "WITH held AS ( \
       SELECT id FROM jobs WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[]) \
       FOR NO KEY UPDATE SKIP LOCKED) \
     SELECT id::text FROM jobs WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[]) \
       AND id NOT IN (SELECT id FROM held)";

/// Removes the datasets `$2` of the tenant `$1` and marks the jobs that named them. It answers the
/// number of datasets removed, of their work records and of their annotations, and their first and
/// last retention date; the counts of records and annotations are of the rows before the removal.
const REMOVE_SQL: &str = "WITH records AS ( \
       SELECT count(*) AS n FROM work_records \
       WHERE tenant_id = $1::uuid AND dataset_id = ANY($2::uuid[])), \
     notes AS ( \
       SELECT count(*) AS n FROM annotations \
       WHERE tenant_id = $1::uuid AND dataset_id = ANY($2::uuid[])), \
     gone AS ( \
       DELETE FROM datasets WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[]) \
       RETURNING id, job_id, retain_until), \
     marked AS ( \
       UPDATE jobs SET dataset_id = NULL, dataset_removed_at = now() FROM gone \
       WHERE jobs.tenant_id = $1::uuid AND jobs.id = gone.job_id AND jobs.dataset_id = gone.id) \
     SELECT count(*), (SELECT n FROM records), (SELECT n FROM notes), \
         min(retain_until)::text, max(retain_until)::text \
     FROM gone";

/// When the task passes and how much a transaction removes. Tests shorten the period, lower the
/// limit and count the passes.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct Settings {
    /// The time between two passes.
    pub period: Duration,
    /// The most datasets one transaction removes.
    pub limit: u32,
    /// Counts the passes that removed all they were to (a test waits on it).
    pub passes: Option<Arc<AtomicU64>>,
    /// Counts the passes in which something failed (a test waits on it).
    pub failures: Option<Arc<AtomicU64>>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            period: PERIOD,
            limit: LIMIT,
            passes: None,
            failures: None,
        }
    }
}

/// What a pass did.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// The datasets removed, by committed batches.
    pub datasets: u64,
    /// The tenants whose part of the pass a failed batch ended.
    pub failed_tenants: u64,
}

/// The log gate of the failed batches, shared by the passes of one task.
type Gate = Mutex<Option<Instant>>;

/// The tenants [`TENANTS_SQL`] names.
async fn due_tenants(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    sqlx::query_scalar(TENANTS_SQL).fetch_all(&mut *tx).await
}

/// What one batch did.
#[derive(Default)]
struct Batch {
    /// The datasets it locked as past their date, those it then left included.
    candidates: usize,
    /// The datasets it removed.
    removed: u64,
}

/// One batch of `tenant`, committed if it removed something.
async fn remove_batch(pool: &PgPool, tenant: &str, limit: u32) -> Result<Batch, sqlx::Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    retention_settings::lock_shared(&mut tx, tenant).await?;
    let candidates: Vec<(String, Option<String>)> = sqlx::query_as(CANDIDATES_SQL)
        .bind(tenant)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
    let mut batch = Batch {
        candidates: candidates.len(),
        removed: 0,
    };
    if candidates.is_empty() {
        return Ok(batch);
    }
    let jobs: Vec<&str> = candidates
        .iter()
        .filter_map(|(_, job)| job.as_deref())
        .collect();
    let skipped: HashSet<String> = sqlx::query_scalar(SKIPPED_JOBS_SQL)
        .bind(tenant)
        .bind(&jobs)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let datasets: Vec<&str> = candidates
        .iter()
        .filter(|(_, job)| !job.as_ref().is_some_and(|job| skipped.contains(job)))
        .map(|(dataset, _)| dataset.as_str())
        .collect();
    if datasets.is_empty() {
        return Ok(batch);
    }
    type Removed = (i64, i64, i64, Option<String>, Option<String>);
    let (removed, work_records, annotations, oldest, newest): Removed = sqlx::query_as(REMOVE_SQL)
        .bind(tenant)
        .bind(&datasets)
        .fetch_one(&mut *tx)
        .await?;
    // No row was removed only if there is no oldest date.
    let (Some(oldest), Some(newest)) = (oldest, newest) else {
        return Ok(batch);
    };
    audit::retention_records_removed(
        &mut tx,
        tenant,
        &audit::RetentionRemoval {
            datasets: removed,
            work_records,
            annotations,
            oldest_retain_until: &oldest,
            newest_retain_until: &newest,
        },
    )
    .await?;
    tx.commit().await?;
    batch.removed = u64::try_from(removed).unwrap_or(0);
    Ok(batch)
}

/// One pass over every tenant that has a dataset past its date. A failed batch is counted and
/// warned about (through `gate`); only the failure of the read of the tenants is returned.
async fn pass(pool: &PgPool, limit: u32, gate: &Gate) -> Result<Report, sqlx::Error> {
    let mut report = Report::default();
    for tenant in due_tenants(pool).await? {
        loop {
            match remove_batch(pool, &tenant, limit).await {
                Ok(batch) => {
                    report.datasets += batch.removed;
                    // A full batch may have more behind it, even when it left some of its
                    // datasets; one that removed nothing would only lock the same ones again.
                    let full = u32::try_from(batch.candidates).is_ok_and(|n| n >= limit);
                    if !full || batch.removed == 0 {
                        break;
                    }
                }
                Err(error) => {
                    report.failed_tenants += 1;
                    if may_log(gate, now(), LOG_EVERY) {
                        let what = failure(&error);
                        tracing::warn!(
                            tenant_id = %tenant,
                            ?what,
                            "a batch of expired datasets was not removed; the next pass tries again"
                        );
                    }
                    break;
                }
            }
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

/// Resolves when the stop has begun (or the hub is gone).
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Runs the passes until the stop, the first at once. A stop during a pass drops it, which rolls
/// its open transaction back.
pub(crate) async fn run(pool: PgPool, mut stopping: watch::Receiver<bool>, settings: Settings) {
    // A tick missed because the pass was slow gives one pass, not a burst.
    let mut ticks = interval(settings.period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let gate = Gate::default();
    loop {
        tokio::select! {
            () = stopped(&mut stopping) => return,
            _ = ticks.tick() => {}
        }
        let result = tokio::select! {
            () = stopped(&mut stopping) => return,
            result = pass(&pool, settings.limit, &gate) => result,
        };
        let counter = match result {
            Ok(report) => {
                if report.datasets > 0 {
                    tracing::info!(datasets = report.datasets, "expired datasets were removed");
                }
                if report.failed_tenants == 0 {
                    &settings.passes
                } else {
                    &settings.failures
                }
            }
            Err(error) => {
                if may_log(&gate, now(), LOG_EVERY) {
                    let what = failure(&error);
                    tracing::warn!(
                        ?what,
                        "the pass over expired datasets failed; it is tried again at the next tick"
                    );
                }
                &settings.failures
            }
        };
        if let Some(counter) = counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}
