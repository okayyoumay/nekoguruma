//! The removal of datasets whose retention date has passed (design 4.3, ADR-588): one task of the
//! hub's set that passes as the server starts and then every
//! [`PERIOD`](crate::retention_pass::PERIOD).
//!
//! A dataset is removed once its `retain_until` is before the database's UTC date, so it is kept
//! through the whole of that day; one without a date is kept. The database removes its chunks,
//! work records (with their items and history) and annotations with it, and the removal deletes its
//! change-feed rows ([`crate::change_feed`]). The job of the dataset
//! loses `dataset_id` and gets `dataset_removed_at`, and no dataset is made for it again
//! ([`crate::datasets`]). The job's row, its stored objects, its request rows, its events and every
//! audit row stay here; [`crate::job_retention`] removes what it holds of them by the job's date.
//!
//! A pass reads the tenants that have a dataset past its date and removes each tenant's in batches
//! of at most [`LIMIT`](crate::retention_pass::LIMIT), oldest date first, one READ COMMITTED transaction with the 5-second
//! timeouts per batch. A batch:
//!
//! 1. takes the tenant's retention-setting lock in the shared form, as a statement of its own, so
//!    that no change of the setting runs beside it (ADR-587);
//! 2. locks the datasets past their date, skipping those another transaction holds;
//! 3. locks their jobs' rows, again skipping held ones, and leaves a dataset whose job row it did
//!    not get; that dataset's row stays locked until the batch ends;
//! 4. deletes the datasets and marks the jobs, then deletes the datasets' change-feed rows;
//! 5. writes one `retentionRecordsRemoved` audit row for the batch, and commits.
//!
//! A batch waits only for the tenant's lock, while it holds nothing, and for rows of the records
//! it removes, which an item write holds. A pass goes on with a tenant while a batch locked
//! `LIMIT` datasets and removed at least one of them. A batch that fails is undone whole, ends that tenant's part of the pass and is logged
//! at most once a minute; the pass goes on with the next tenant, and the next pass tries
//! again. A skipped row waits for the next pass too. A pass that removes nothing writes nothing.
//! The task ends when the stop begins, in its wait and in its work, before the pool closes; the
//! open batch rolls back and the committed ones stay.

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::{PgConnection, PgPool};
use tokio::sync::watch;

use crate::audit;
use crate::retention_pass::{self, Gate, Settings};
use crate::retention_settings::past_its_date;

/// The tenants that have a dataset past its date, in the order of their IDs, without locking a
/// row.
const TENANTS_SQL: &str = concat!(
    "SELECT DISTINCT tenant_id::text FROM datasets WHERE ",
    past_its_date!("retain_until"),
    " ORDER BY 1"
);

/// Locks at most `$2` datasets of the tenant `$1` that are past their date, oldest date first,
/// skipping rows another transaction holds (a record or annotation being made holds its
/// dataset's).
const CANDIDATES_SQL: &str = concat!(
    "SELECT id::text, job_id::text FROM datasets WHERE tenant_id = $1::uuid AND ",
    past_its_date!("retain_until"),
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

/// Removes the change-feed rows of the datasets `$2` of the tenant `$1` (ADR-597). It is a
/// statement after [`REMOVE_SQL`] so that, at read committed, it sees the rows that writers
/// committed while that statement waited for them.
const REMOVE_CHANGES_SQL: &str =
    "DELETE FROM change_feed WHERE tenant_id = $1::uuid AND dataset_id = ANY($2::uuid[])";

/// What [`remove_datasets`] removed, and the first and last retention date (`YYYY-MM-DD`) of the
/// datasets; a date is `None` when none of them had one.
pub(crate) struct RemovedDatasets {
    pub(crate) datasets: i64,
    pub(crate) work_records: i64,
    pub(crate) annotations: i64,
    pub(crate) oldest_retain_until: Option<String>,
    pub(crate) newest_retain_until: Option<String>,
}

/// Removes the datasets `datasets` of `tenant`, whose rows and whose jobs' rows this transaction
/// holds, with everything under them, and marks the jobs that named them.
pub(crate) async fn remove_datasets<S: AsRef<str> + Sync>(
    tx: &mut PgConnection,
    tenant: &str,
    datasets: &[S],
) -> Result<RemovedDatasets, sqlx::Error> {
    let ids: Vec<&str> = datasets.iter().map(AsRef::as_ref).collect();
    type Removed = (i64, i64, i64, Option<String>, Option<String>);
    let (datasets, work_records, annotations, oldest, newest): Removed = sqlx::query_as(REMOVE_SQL)
        .bind(tenant)
        .bind(&ids)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(REMOVE_CHANGES_SQL)
        .bind(tenant)
        .bind(&ids)
        .execute(tx)
        .await?;
    Ok(RemovedDatasets {
        datasets,
        work_records,
        annotations,
        oldest_retain_until: oldest,
        newest_retain_until: newest,
    })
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
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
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
    let done = remove_datasets(&mut tx, tenant, &datasets).await?;
    // No row was removed only if there is no oldest date.
    let (Some(oldest), Some(newest)) = (done.oldest_retain_until, done.newest_retain_until) else {
        return Ok(batch);
    };
    audit::retention_records_removed(
        &mut tx,
        tenant,
        &audit::RetentionRemoval {
            datasets: done.datasets,
            work_records: done.work_records,
            annotations: done.annotations,
            oldest_retain_until: &oldest,
            newest_retain_until: &newest,
        },
    )
    .await?;
    tx.commit().await?;
    batch.removed = u64::try_from(done.datasets).unwrap_or(0);
    Ok(batch)
}

/// One pass over every tenant that has a dataset past its date. A failed batch is counted and
/// warned about (through `gate`); only the failure of the read of the tenants is returned.
async fn pass(pool: &PgPool, limit: u32, gate: &Gate) -> Result<Report, sqlx::Error> {
    let mut report = Report::default();
    for tenant in retention_pass::tenants(pool, TENANTS_SQL).await? {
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
                    retention_pass::batch_failed(
                        gate,
                        &tenant,
                        &error,
                        "a batch of expired datasets was not removed; the next pass tries again",
                    );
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

/// Runs the passes until the stop ([`retention_pass::run`]).
pub(crate) async fn run(pool: PgPool, stopping: watch::Receiver<bool>, settings: Settings) {
    retention_pass::run(
        stopping,
        settings,
        "the pass over expired datasets failed; it is tried again at the next tick",
        move |limit, gate: Arc<Gate>| {
            let pool = pool.clone();
            async move {
                let report = pass(&pool, limit, &gate).await?;
                if report.datasets > 0 {
                    tracing::info!(datasets = report.datasets, "expired datasets were removed");
                }
                Ok(report.failed_tenants == 0)
            }
        },
    )
    .await;
}
