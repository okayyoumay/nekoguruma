//! The server's end of a job that was not started by its deadline (design 5.3, 8.8, 16.3;
//! ADR-487, ADR-520 item 5): one task of the hub's set that, every [`PERIOD`], ends as `expired`
//! the jobs still `received` that are past their time, and deletes the vehicle lock each of them
//! holds in the same statement.
//!
//! A job's time is its start deadline while its delivery was never acknowledged (`delivered_at`
//! null), and its run limit `run_until` (the deadline plus the kind's allowance, the lock's
//! expiry) once it was: the agent then holds the job and judges its deadline itself, so a job it
//! started while its first report past `received` has not reached the server keeps its lock until
//! that report arrives or the run limit passes (a row without a run limit is judged by its
//! deadline). The end marks the row `expired_at_deadline`, which lets a later report from the
//! agent replace it ([`crate::job_state`]).
//!
//! A pass is one transaction: it reads the tenants that have a job to end, takes each one's
//! retention-setting lock (ADR-587), and then one statement ends the jobs of those tenants and
//! writes their retention dates; with no such tenant no statement is run. A job of another tenant is left for the next pass. A pass judges
//! only the database's `now()`; the
//! process's clock paces the tick and nothing else. The rows are locked with `FOR UPDATE SKIP
//! LOCKED`, as the retired-key sweep's are ([`crate::job_queue`]): a row a delivery's take, an
//! answer or an event holds is left for the next pass, since waiting for it could deadlock with
//! the transaction that holds it and waits for another row. A delivered job's `delivered_at`,
//! `last_reported_at` and mark stay as they are, and no failure code is written.
//!
//! The end writes no `agent_events` row (the server's end is not an agent's event, so the agent's
//! cursor does not move) and no `change_feed` row (ADR-487); it writes each job's `jobEnded`
//! audit row in the same statement (8.2.3). A failed pass
//! writes nothing, is logged at most once in [`LOG_EVERY`] and is tried again at the next tick.
//! The task ends when the stop begins, in its wait and in the statement, before the pool closes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::audit::{ended_columns, insert_job_ended};
use crate::db::{delete_own_lock, failure, statement_timeouts};
use crate::health::may_log;
use crate::retention_settings::{self, job_retain_until};
use crate::session::now;

/// The time between two passes (the maintainer's decision, ADR-487).
pub const PERIOD: Duration = Duration::from_secs(30);
/// A failed pass is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The condition on a job row that the deadline has ended: `received`, not finished and at or
/// past its time (the start deadline, or the run limit once the delivery was acknowledged).
macro_rules! overdue {
    () => {
        "state = 'received' AND finished_at IS NULL \
         AND CASE WHEN delivered_at IS NULL THEN start_deadline \
                  ELSE coalesce(run_until, start_deadline) END <= now()"
    };
}

/// The tenants that have a job [`EXPIRE_SQL`] would end, in the order of their IDs, without
/// locking a row.
#[doc(hidden)]
pub const EXPIRING_TENANTS_SQL: &str = concat!(
    "SELECT DISTINCT tenant_id::text FROM jobs WHERE ",
    overdue!(),
    " ORDER BY 1"
);

/// Ends the jobs of the tenants `$1` that are past their time, marking the end as the deadline's,
/// writing the retention date (ADR-587) and the audit row, skipping rows another transaction holds; the result
/// counts the ended jobs, as the delete's rows do not. A job that names a VIN
/// loses the lock row that names it (design 8.8); another job's row, or none, stays.
#[doc(hidden)]
pub const EXPIRE_SQL: &str = concat!(
    "\
WITH ended AS ( \
  UPDATE jobs SET state = 'expired', finished_at = now(), expired_at_deadline = true, \
      retain_until = ",
    job_retain_until!("now()", "jobs.tenant_id"),
    " \
  WHERE (tenant_id, id) IN ( \
    SELECT tenant_id, id FROM jobs \
    WHERE tenant_id = ANY($1::uuid[]) AND ",
    overdue!(),
    " \
    FOR UPDATE SKIP LOCKED) \
  RETURNING ",
    ended_columns!(),
    "), audited AS (",
    insert_job_ended!("true", "NULL", ""),
    "), released AS ( ",
    delete_own_lock!(),
    ") \
SELECT count(*) FROM ended"
);

/// When the task passes. Tests shorten the period and count the passes.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct Settings {
    /// The time between two passes.
    pub period: Duration,
    /// Counts the passes that committed (a test waits on it).
    pub passes: Option<Arc<AtomicU64>>,
    /// Counts the passes that failed (a test waits on it).
    pub failures: Option<Arc<AtomicU64>>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            period: PERIOD,
            passes: None,
            failures: None,
        }
    }
}

/// One pass: the tenants' retention-setting locks and the statement (ADR-587), in a READ
/// COMMITTED transaction with the 5-second timeouts, committed. Returns how many jobs it ended.
#[doc(hidden)]
pub async fn expire(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    let tenants: Vec<String> = sqlx::query_scalar(EXPIRING_TENANTS_SQL)
        .fetch_all(&mut *tx)
        .await?;
    // The statement ends only jobs of these tenants. With none it is not run, so that a pass with
    // nothing to end never waits for `audit_log`.
    if tenants.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    retention_settings::lock_shared_each(&mut tx, &tenants).await?;
    let (ended,): (i64,) = sqlx::query_as(EXPIRE_SQL)
        .bind(&tenants)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(u64::try_from(ended).unwrap_or(0))
}

/// Resolves when the stop has begun (or the hub is gone).
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Runs the passes until the stop. A stop during the statement drops it, which rolls the
/// transaction back.
pub(crate) async fn run(pool: PgPool, mut stopping: watch::Receiver<bool>, settings: Settings) {
    // A tick missed because the task was slow gives one pass, not a burst.
    let mut ticks = interval_at(Instant::now() + settings.period, settings.period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let gate = Mutex::new(None);
    loop {
        tokio::select! {
            () = stopped(&mut stopping) => return,
            _ = ticks.tick() => {}
        }
        let result = tokio::select! {
            () = stopped(&mut stopping) => return,
            result = expire(&pool) => result,
        };
        match result {
            Ok(ended) => {
                if ended > 0 {
                    tracing::info!(
                        jobs = ended,
                        "jobs past their start deadline or run limit were expired"
                    );
                }
                if let Some(passes) = &settings.passes {
                    passes.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(error) => {
                if may_log(&gate, now(), LOG_EVERY) {
                    let what = failure(&error);
                    tracing::warn!(
                        ?what,
                        "the job expiry pass failed; it is tried again at the next tick"
                    );
                }
                if let Some(failures) = &settings.failures {
                    failures.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
