//! The removal of what the server holds of jobs whose retention date has passed (design 4.3,
//! ADR-589, ADR-590): one task of the hub's set that passes as the server starts and then every
//! [`PERIOD`](crate::retention_pass::PERIOD).
//!
//! What is removed of a job is its events (`agent_events`), its `failure_detail`, its stored
//! objects (`job_objects` and what the object store holds under them), its communication log
//! requests and its procedure dataset with everything under it. They are removed once the job's
//! `retain_until` is before the database's UTC date, and the job is marked with
//! `details_removed_at`, so that no later pass looks at it and no upload or log request of it is
//! admitted. The job's row, its failure and procedure codes and every audit row stay. A report
//! that ends or reopens a marked job clears the mark ([`crate::agent_events`]).
//!
//! An object is removed in two steps, since the store is not part of the database's transaction: the
//! job's batch moves its row to `removing`, which no reader sees, and the sweep then deletes the
//! object and after it the row, so that a pass cut short at any point is repeated by a later one.
//! A job with an upload that may still finish (a `completing` row, or an `open` one younger than
//! [`UNFINISHED_AGE`]) is left for a later pass; an older `open` upload is taken as abandoned.
//!
//! An event that no unmarked job holds (it names no job, a job the tenant has no row of, or a
//! marked job) is dated by its receipt: it is removed once the UTC date of `received_at` plus the
//! setting's months is before the UTC date. An event of an unmarked job follows its job, however
//! old it is. No event's removal moves the agent's cursor, so an agent that sends a removed event
//! again is answered with the cursor.
//!
//! A pass sweeps the `removing` rows, takes each tenant that has a `jobResult` setting in turn
//! (first batches of jobs, then batches of receipt-dated events) and sweeps again. A batch holds at
//! most [`LIMIT`](crate::retention_pass::LIMIT) jobs or events, oldest first, in a READ COMMITTED
//! transaction of its own with the 5-second timeouts. It takes the tenant's retention-setting lock
//! in the shared form as a statement of its own (ADR-587), then locks its job or event rows,
//! skipping those another transaction holds. It waits for that lock while it holds nothing; a job
//! batch waits for the rows of its jobs' procedure datasets, and its delete of its jobs' events
//! can also wait for an event row a receipt-dated batch holds, which waits for no job row. A batch
//! of jobs commits when it marked one, also when there was nothing to remove. A batch that removed
//! something writes one `retentionJobDetailsRemoved` audit row. The pass goes on with a tenant's
//! jobs while a batch was full, each batch taking those behind the last one's, so that jobs it
//! leaves do not keep it from the others, and with the tenant's events while a batch was full.
//! A batch that fails is undone whole, ends that tenant's part of the pass and is logged at most
//! once a minute; the pass goes on with the next tenant, and the next pass tries again.
//!
//! The sweep reads the `removing` rows of every tenant in pages, outside any transaction while it
//! calls the store, and tries each row once a pass. A row whose object could not be deleted stays,
//! and [`STORE_FAILURES`] such failures in a row end the pass's sweeping. The task's next pass
//! starts after the last row tried and wraps round to the first ([`SweepCursor`]), so that rows
//! the store keeps refusing do not keep it from the others. A server without a store sweeps
//! nothing; its rows wait.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;

use crate::audit;
use crate::dataset_retention::{self, RemovedDatasets};
use crate::db::{failure, statement_timeouts};
use crate::health::may_log;
use crate::retention_pass::{self, Gate, LOG_EVERY, Settings};
use crate::retention_settings::{job_retain_until, past_its_date};
use crate::session::now;
use crate::storage::{MultipartStore, ObjectKey};
use crate::upload_cleanup::UNFINISHED_AGE;

/// The most `removing` rows one read of the sweep takes.
const SWEEP_PAGE: u32 = 500;
/// The store failures in a row that end a pass's sweeping.
const STORE_FAILURES: u32 = 3;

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
/// first (and so oldest date first), skipping rows another transaction holds. Only the jobs after
/// the end and ID `$3` and `$4` are taken; both are null for all of them. It answers each job's
/// ID and end. The order names the table's columns, since the bare names would be the answer's
/// texts, which no index gives the order of.
const JOBS_SQL: &str = concat!(
    "SELECT id::text, finished_at::text FROM jobs \
     WHERE tenant_id = $1::uuid AND details_removed_at IS NULL \
     AND (finished_at, id) > (coalesce($3::timestamptz, '-infinity'), \
         coalesce($4::uuid, '00000000-0000-0000-0000-000000000000')) \
     AND finished_at < ",
    date_may_have_passed!(),
    " AND ",
    past_its_date!("retain_until"),
    " ORDER BY jobs.finished_at, jobs.id LIMIT $2 FOR NO KEY UPDATE SKIP LOCKED"
);

/// Hands to the sweep the `open` uploads of the jobs `$2` of the tenant `$1` that were begun more
/// than `$3` seconds ago.
const ABANDONED_SQL: &str = "UPDATE job_objects SET state = 'removing' \
     WHERE tenant_id = $1::uuid AND job_id = ANY($2::uuid[]) AND state = 'open' \
     AND created_at < now() - $3 * interval '1 second'";

/// The jobs among `$2` of the tenant `$1` that have no upload which may still finish.
const KEPT_SQL: &str = "SELECT j.id::text FROM unnest($2::uuid[]) AS j(id) \
     WHERE NOT EXISTS (SELECT 1 FROM job_objects o WHERE o.tenant_id = $1::uuid \
         AND o.job_id = j.id AND o.state IN ('open','completing'))";

/// Locks the procedure datasets of the jobs `$2` of the tenant `$1`, waiting for another holder:
/// the dataset pass holds datasets while it looks for their jobs' rows, finds them held here and
/// lets go, so skipping them could leave both passes with nothing each time.
const DATASETS_SQL: &str = "SELECT id::text FROM datasets \
     WHERE tenant_id = $1::uuid AND job_id = ANY($2::uuid[]) AND kind = 'procedure' \
     ORDER BY id FOR UPDATE";

/// Hands to the sweep the stored and failed uploads of the jobs `$2` of the tenant `$1`.
const OBJECTS_SQL: &str = "UPDATE job_objects \
     SET state = 'removing', verdict = NULL, finished_at = NULL \
     WHERE tenant_id = $1::uuid AND job_id = ANY($2::uuid[]) AND state IN ('finished','failed')";

/// Removes the communication log requests of the jobs `$2` of the tenant `$1`. Its rows are locked
/// in the order of their keys, as the request task's statements that write several lock them.
const REQUESTS_SQL: &str = "WITH due AS MATERIALIZED ( \
       SELECT tenant_id, job_id, generation FROM comm_log_requests \
       WHERE tenant_id = $1::uuid AND job_id = ANY($2::uuid[]) \
       ORDER BY tenant_id, job_id, generation FOR UPDATE) \
     DELETE FROM comm_log_requests r USING due \
     WHERE r.tenant_id = due.tenant_id AND r.job_id = due.job_id \
       AND r.generation = due.generation";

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

/// What a pass did: what its committed batches removed, and what its sweeps did.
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
    /// The uploads handed to the sweep.
    pub objects: u64,
    /// The communication log requests removed.
    pub comm_log_requests: u64,
    /// The datasets removed.
    pub datasets: u64,
    /// The uploads the sweeps removed, object and row.
    pub swept: u64,
    /// The uploads the sweeps had to leave, and the sweeps the database ended.
    pub sweep_failures: u64,
    /// The tenants whose part of the pass a failed batch ended.
    pub failed_tenants: u64,
}

fn counted(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// The number of rows `sql` changes, with the tenant and the jobs it is over.
async fn changed(
    tx: &mut Transaction<'_, Postgres>,
    sql: &'static str,
    tenant: &str,
    jobs: &[String],
) -> Result<i64, sqlx::Error> {
    let done = sqlx::query(sql)
        .bind(tenant)
        .bind(jobs)
        .execute(&mut **tx)
        .await?;
    Ok(i64::try_from(done.rows_affected()).unwrap_or(i64::MAX))
}

/// A job's place in the order of [`JOBS_SQL`].
struct JobPlace {
    finished_at: String,
    id: String,
}

/// One batch of the jobs of `tenant` after `after`, committed if it marked one; its counts are
/// added to `report`. Answers the place of the last job it took if it took `limit`, so that there
/// may be more behind it.
async fn job_batch(
    pool: &PgPool,
    tenant: &str,
    after: Option<&JobPlace>,
    limit: u32,
    report: &mut Report,
) -> Result<Option<JobPlace>, sqlx::Error> {
    let mut tx = retention_pass::begin_batch(pool, tenant).await?;
    let taken: Vec<(String, String)> = sqlx::query_as(JOBS_SQL)
        .bind(tenant)
        .bind(i64::from(limit))
        .bind(after.map(|place| place.finished_at.as_str()))
        .bind(after.map(|place| place.id.as_str()))
        .fetch_all(&mut *tx)
        .await?;
    let full = taken.len() as u64 >= u64::from(limit);
    let next = taken
        .last()
        .filter(|_| full)
        .map(|(id, finished_at)| JobPlace {
            finished_at: finished_at.clone(),
            id: id.clone(),
        });
    let jobs: Vec<String> = taken.into_iter().map(|(id, _)| id).collect();
    if jobs.is_empty() {
        return Ok(None);
    }
    let Some(removed) = remove_job_details(&mut tx, tenant, &jobs).await? else {
        return Ok(next);
    };
    let datasets = &removed.datasets;
    let removed_something = [
        removed.events,
        removed.failure_details,
        removed.objects,
        removed.comm_log_requests,
        datasets.datasets,
    ]
    .iter()
    .any(|&n| n > 0);
    if let (Some(oldest), Some(newest)) = (&removed.oldest, &removed.newest)
        && removed_something
    {
        audit::retention_job_details_removed(
            &mut tx,
            tenant,
            &audit::JobDetailsRemoval {
                events: removed.events,
                events_without_job: 0,
                failure_details: removed.failure_details,
                objects: removed.objects,
                comm_log_requests: removed.comm_log_requests,
                datasets: datasets.datasets,
                work_records: datasets.work_records,
                annotations: datasets.annotations,
                oldest_retain_until: oldest,
                newest_retain_until: newest,
            },
        )
        .await?;
    }
    tx.commit().await?;
    report.jobs += removed.jobs;
    report.events += counted(removed.events);
    report.failure_details += counted(removed.failure_details);
    report.objects += counted(removed.objects);
    report.comm_log_requests += counted(removed.comm_log_requests);
    report.datasets += counted(datasets.datasets);
    Ok(next)
}

/// What [`remove_job_details`] removed.
pub(crate) struct RemovedDetails {
    /// The jobs it removed the details of and marked.
    pub(crate) jobs: u64,
    pub(crate) events: i64,
    pub(crate) failure_details: i64,
    /// The uploads handed to the sweep.
    pub(crate) objects: i64,
    pub(crate) comm_log_requests: i64,
    pub(crate) datasets: RemovedDatasets,
    /// The first and last retention date of the marked jobs that have one.
    oldest: Option<String>,
    newest: Option<String>,
}

/// Removes what the server holds of the ended jobs `jobs` of `tenant` (their events, failure
/// detail, stored objects, log requests and procedure datasets) and marks them with
/// `details_removed_at`; the objects go to the sweep. This transaction holds the jobs' rows. A job
/// with an upload that may still finish is left as it is; `None` says every job was left, and
/// then the transaction is to be dropped. The retention pass and the VIN deletion
/// ([`crate::vin_deletion`]) both remove a job's details with it.
pub(crate) async fn remove_job_details(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &str,
    jobs: &[String],
) -> Result<Option<RemovedDetails>, sqlx::Error> {
    let abandoned = sqlx::query(ABANDONED_SQL)
        .bind(tenant)
        .bind(jobs)
        .bind(UNFINISHED_AGE.as_secs_f64())
        .execute(&mut **tx)
        .await?
        .rows_affected();
    // A statement of its own, after the jobs are locked: a begin holds its job's row shared, so no
    // kept job gets another upload before the commit.
    let kept: Vec<String> = sqlx::query_scalar(KEPT_SQL)
        .bind(tenant)
        .bind(jobs)
        .fetch_all(&mut **tx)
        .await?;
    if kept.is_empty() {
        return Ok(None);
    }
    let datasets: Vec<String> = sqlx::query_scalar(DATASETS_SQL)
        .bind(tenant)
        .bind(&kept)
        .fetch_all(&mut **tx)
        .await?;
    let objects = changed(tx, OBJECTS_SQL, tenant, &kept).await?
        + i64::try_from(abandoned).unwrap_or(i64::MAX);
    let comm_log_requests = changed(tx, REQUESTS_SQL, tenant, &kept).await?;
    // Apart from the statement that marks: each writes the jobs' rows.
    let datasets = dataset_retention::remove_datasets(tx, tenant, &datasets).await?;
    type Removed = (i64, i64, Option<String>, Option<String>);
    let (events, failure_details, oldest, newest): Removed = sqlx::query_as(REMOVE_SQL)
        .bind(tenant)
        .bind(&kept)
        .fetch_one(&mut **tx)
        .await?;
    Ok(Some(RemovedDetails {
        jobs: kept.len() as u64,
        events,
        failure_details,
        objects,
        comm_log_requests,
        datasets,
        oldest,
        newest,
    }))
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
            objects: 0,
            comm_log_requests: 0,
            datasets: 0,
            work_records: 0,
            annotations: 0,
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
    let full = |taken: u64| taken > 0 && taken >= u64::from(limit);
    // Each batch goes on behind the one before it, so that jobs that are left do not keep the pass
    // from the ones behind them.
    let mut after = None;
    loop {
        after = job_batch(pool, tenant, after.as_ref(), limit, report).await?;
        if after.is_none() {
            break;
        }
    }
    loop {
        let events = received_batch(pool, tenant, limit).await?;
        report.events_without_job += events;
        // A batch that was not full has nothing behind it.
        if !full(events) {
            return Ok(());
        }
    }
}

/// Where one task's sweeps are in the `removing` rows: the tenant and ID of the last row tried,
/// or `None` when the next sweep starts at the first. Tests only.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct SweepCursor(Mutex<Option<(String, String)>>);

impl SweepCursor {
    fn get(&self) -> Option<(String, String)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, at: Option<(String, String)>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }
}

/// The deleting of the `removing` uploads' objects and rows within one pass.
pub(crate) struct Sweep<'a> {
    pool: &'a PgPool,
    store: &'a dyn MultipartStore,
    /// The log gate of the uploads left.
    gate: &'a Gate,
    /// The IDs of the rows left, which this pass does not try again.
    left: HashSet<String>,
    /// The store failures since the last delete that worked.
    failures_in_a_row: u32,
    cursor: &'a SweepCursor,
}

/// The rows to sweep after the tenant and ID `$1` and `$2`, at most `$3`.
const REMOVING_SQL: &str = "SELECT tenant_id::text, id::text, storage_key FROM job_objects \
     WHERE state = 'removing' AND (tenant_id, id) > ($1::uuid, $2::uuid) \
     ORDER BY job_objects.tenant_id, job_objects.id LIMIT $3";

impl<'a> Sweep<'a> {
    /// A sweep of the `removing` rows of every tenant, from `store`; a row it leaves is warned
    /// about through `gate`.
    pub(crate) fn new(
        pool: &'a PgPool,
        store: &'a dyn MultipartStore,
        gate: &'a Gate,
        cursor: &'a SweepCursor,
    ) -> Sweep<'a> {
        Sweep {
            pool,
            store,
            gate,
            left: HashSet::new(),
            failures_in_a_row: 0,
            cursor,
        }
    }

    /// Sweeps the rows not left yet, once round from the cursor, adding to `report`. It stops
    /// early after [`STORE_FAILURES`] store failures in a row, the cursor at the last row tried.
    async fn run(&mut self, report: &mut Report) -> Result<(), sqlx::Error> {
        const NIL: &str = "00000000-0000-0000-0000-000000000000";
        let first = || (NIL.to_owned(), NIL.to_owned());
        // The rows after `start`, then, once wrapped, those up to it.
        let start = self.cursor.get();
        let mut after = start.clone().unwrap_or_else(first);
        let mut wrapped = false;
        while self.failures_in_a_row < STORE_FAILURES {
            let mut tx = self.pool.begin().await?;
            statement_timeouts(&mut tx).await?;
            let rows: Vec<(String, String, String)> = sqlx::query_as(REMOVING_SQL)
                .bind(&after.0)
                .bind(&after.1)
                .bind(i64::from(SWEEP_PAGE))
                .fetch_all(&mut *tx)
                .await?;
            drop(tx);
            let full = rows.len() as u64 == u64::from(SWEEP_PAGE);
            let mut last = None;
            for (tenant, id, key) in rows {
                if self.failures_in_a_row >= STORE_FAILURES {
                    return Ok(());
                }
                if wrapped && start.as_ref().is_some_and(|(t, i)| (&tenant, &id) > (t, i)) {
                    self.cursor.set(None);
                    return Ok(());
                }
                if !self.left.contains(&id) {
                    self.remove(&tenant, &id, &key, report).await?;
                    self.cursor.set(Some((tenant.clone(), id.clone())));
                }
                last = Some((tenant, id));
            }
            match last {
                Some(last) if full => after = last,
                _ if !wrapped && start.is_some() => {
                    wrapped = true;
                    after = first();
                }
                _ => {
                    // A sweep the failures ended on the last row keeps its place.
                    if self.failures_in_a_row < STORE_FAILURES {
                        self.cursor.set(None);
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// Deletes one row's object and then the row. Another server may have done either first.
    async fn remove(
        &mut self,
        tenant: &str,
        id: &str,
        key: &str,
        report: &mut Report,
    ) -> Result<(), sqlx::Error> {
        let Ok(key) = ObjectKey::parse(key) else {
            if may_log(self.gate, now(), LOG_EVERY) {
                tracing::warn!(
                    tenant_id = %tenant,
                    "the stored key of an expired upload does not parse; its row is left"
                );
            }
            self.leave(id, report);
            return Ok(());
        };
        if let Err(error) = self.store.delete(&key).await {
            if may_log(self.gate, now(), LOG_EVERY) {
                tracing::warn!(
                    tenant_id = %tenant,
                    %error,
                    "the object of an expired upload was not deleted; the next pass tries again"
                );
            }
            self.failures_in_a_row += 1;
            self.leave(id, report);
            return Ok(());
        }
        self.failures_in_a_row = 0;
        let mut tx = self.pool.begin().await?;
        statement_timeouts(&mut tx).await?;
        sqlx::query(
            "DELETE FROM job_objects WHERE tenant_id = $1::uuid AND id = $2::uuid \
             AND state = 'removing'",
        )
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        report.swept += 1;
        Ok(())
    }

    fn leave(&mut self, id: &str, report: &mut Report) {
        self.left.insert(id.to_owned());
        report.sweep_failures += 1;
    }
}

/// Runs `sweep`, if the server has a store. A failure of the database is counted and warned about.
pub(crate) async fn swept(sweep: &mut Option<Sweep<'_>>, gate: &Gate, report: &mut Report) {
    let Some(sweep) = sweep else { return };
    if let Err(error) = sweep.run(report).await {
        report.sweep_failures += 1;
        if may_log(gate, now(), LOG_EVERY) {
            let what = failure(&error);
            tracing::warn!(
                ?what,
                "the sweep of expired uploads failed; the next pass tries again"
            );
        }
    }
}

/// One pass: a sweep, the batches of every tenant that has a setting, and a sweep of what they
/// handed over. A failed batch or sweep is counted and warned about (through `gate`, and an upload
/// left through `store_gate`); only the failure of the read of the tenants is returned.
async fn pass(
    pool: &PgPool,
    store: Option<&dyn MultipartStore>,
    limit: u32,
    gate: &Gate,
    store_gate: &Gate,
    cursor: &SweepCursor,
) -> Result<Report, sqlx::Error> {
    let mut report = Report::default();
    let mut sweep = store.map(|store| Sweep::new(pool, store, store_gate, cursor));
    // First what an earlier pass left, whatever tenants have a setting now.
    swept(&mut sweep, gate, &mut report).await;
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
    swept(&mut sweep, gate, &mut report).await;
    Ok(report)
}

/// One pass with batches of at most `limit`, for a test that needs it at a moment it chooses.
/// Tests only.
#[doc(hidden)]
pub async fn remove_expired(
    pool: &PgPool,
    store: Option<&dyn MultipartStore>,
    limit: u32,
) -> Result<Report, sqlx::Error> {
    remove_expired_from(pool, store, &SweepCursor::default(), limit).await
}

/// [`remove_expired`] whose sweep goes on where the last one with `cursor` stopped, as the task's
/// passes do. Tests only.
#[doc(hidden)]
pub async fn remove_expired_from(
    pool: &PgPool,
    store: Option<&dyn MultipartStore>,
    cursor: &SweepCursor,
    limit: u32,
) -> Result<Report, sqlx::Error> {
    let (gate, store_gate) = (Gate::default(), Gate::default());
    pass(pool, store, limit, &gate, &store_gate, cursor).await
}

/// Runs the passes until the stop ([`retention_pass::run`]).
pub(crate) async fn run(
    pool: PgPool,
    store: Option<Arc<dyn MultipartStore>>,
    stopping: watch::Receiver<bool>,
    settings: Settings,
) {
    let store_gate = Arc::new(Gate::default());
    let cursor = Arc::new(SweepCursor::default());
    retention_pass::run(
        stopping,
        settings,
        "the pass over expired job details failed; it is tried again at the next tick",
        move |limit, gate: Arc<Gate>| {
            let pool = pool.clone();
            let store = store.clone();
            let store_gate = Arc::clone(&store_gate);
            let cursor = Arc::clone(&cursor);
            async move {
                let store = store.as_deref();
                let report = pass(&pool, store, limit, &gate, &store_gate, &cursor).await?;
                let ok = report.failed_tenants == 0 && report.sweep_failures == 0;
                // A pass that only marked jobs removed nothing.
                let nothing = Report {
                    jobs: report.jobs,
                    sweep_failures: report.sweep_failures,
                    failed_tenants: report.failed_tenants,
                    ..Report::default()
                };
                if report != nothing {
                    tracing::info!(
                        jobs = report.jobs,
                        events = report.events,
                        events_without_job = report.events_without_job,
                        failure_details = report.failure_details,
                        objects = report.objects,
                        comm_log_requests = report.comm_log_requests,
                        datasets = report.datasets,
                        swept = report.swept,
                        "expired job details were removed"
                    );
                }
                Ok(ok)
            }
        },
    )
    .await;
}
