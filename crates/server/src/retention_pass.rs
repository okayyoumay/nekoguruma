//! What the hourly retention passes share (design 4.3, ADR-588, ADR-589): when a pass runs, how
//! the server's stop ends it, and how a batch of one tenant begins and fails. The passes are
//! [`crate::dataset_retention`] and [`crate::job_retention`].

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};

use crate::db::{failure, statement_timeouts};
use crate::health::may_log;
use crate::retention_settings;
use crate::session::now;

/// The time between two passes; the first runs at the start.
pub const PERIOD: Duration = Duration::from_secs(60 * 60);
/// The most records one transaction removes or marks.
pub const LIMIT: u32 = 1000;
/// A failed batch is logged at most this often.
pub(crate) const LOG_EVERY: Duration = Duration::from_secs(60);

/// When a pass's task passes and how much a transaction removes. Tests shorten the period, lower
/// the limit and count the passes.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct Settings {
    /// The time between two passes.
    pub period: Duration,
    /// The most records one transaction removes or marks.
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

/// The log gate of the failures, shared by the passes of one task.
pub(crate) type Gate = Mutex<Option<Instant>>;

/// The tenant IDs that `sql` names, read in a transaction with the statement timeouts.
pub(crate) async fn tenants(pool: &PgPool, sql: &'static str) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    sqlx::query_scalar(sql).fetch_all(&mut *tx).await
}

/// The transaction of one batch of `tenant`: READ COMMITTED, with the statement timeouts and the
/// tenant's retention-setting lock in the shared form (ADR-587).
pub(crate) async fn begin_batch(
    pool: &PgPool,
    tenant: &str,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    retention_settings::lock_shared(&mut tx, tenant).await?;
    Ok(tx)
}

/// Warns, through `gate`, that a batch of `tenant` failed; `message` says of what.
pub(crate) fn batch_failed(gate: &Gate, tenant: &str, error: &sqlx::Error, message: &'static str) {
    if may_log(gate, now(), LOG_EVERY) {
        let what = failure(error);
        tracing::warn!(tenant_id = %tenant, ?what, "{message}");
    }
}

/// Resolves when the stop has begun (or the hub is gone).
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Runs `pass` until the stop, the first time at once. A stop during a pass drops it, which rolls
/// its open transaction back. `pass` is given the limit and the task's log gate and answers
/// whether no tenant's batch failed; `message` is the warning for a pass that fails as a whole.
pub(crate) async fn run<P, F>(
    mut stopping: watch::Receiver<bool>,
    settings: Settings,
    message: &'static str,
    pass: P,
) where
    P: Fn(u32, Arc<Gate>) -> F,
    F: Future<Output = Result<bool, sqlx::Error>>,
{
    // A tick missed because the pass was slow gives one pass, not a burst.
    let mut ticks = interval(settings.period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let gate = Arc::new(Gate::default());
    loop {
        tokio::select! {
            () = stopped(&mut stopping) => return,
            _ = ticks.tick() => {}
        }
        let result = tokio::select! {
            () = stopped(&mut stopping) => return,
            result = pass(settings.limit, Arc::clone(&gate)) => result,
        };
        let counter = match result {
            Ok(true) => &settings.passes,
            Ok(false) => &settings.failures,
            Err(error) => {
                if may_log(&gate, now(), LOG_EVERY) {
                    let what = failure(&error);
                    tracing::warn!(?what, "{message}");
                }
                &settings.failures
            }
        };
        if let Some(counter) = counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}
