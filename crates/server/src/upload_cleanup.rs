//! The cleanup of unfinished multipart uploads (design 14.3; ADR-533): one task of the hub's set
//! that lists the uploads the object store holds unfinished and aborts the old ones that no row
//! names.
//!
//! An upload is the store's; a row of `job_objects`, `artifacts` or `ir_documents` names it by
//! `storage_key`. A begin that lost its insert (a commit that failed after the store call), a row
//! that was deleted, or a replaced upload whose abort failed (ADR-526) leave an upload that no
//! row will ever use. A pass aborts an upload when both hold:
//!
//! - it was initiated at least [`UNFINISHED_AGE`] ago, which keeps out of reach the upload a begin
//!   has started and not yet written a row for; and
//! - no row names its key. Every row of the three tables protects its key, except a `job_objects`
//!   row in state `failed` or `removing`: the upload of a failed row is never used again, and the
//!   abort of a replaced upload that failed is left to this pass; a `removing` row's object is
//!   being deleted (ADR-590). Keys are
//!   unique across tenants, so the read does not look at the tenant.
//!
//! A key counts as old only when every upload listed for it is. The abort is
//! [`MultipartStore::delete`], which takes the key's lock, aborts the key's uploads and treats
//! what is gone as done. The rows are read once per batch of keys, after the listing, in a
//! transaction that ends before any store call.
//!
//! A pass logs one line with the counts (aborted, failed, protected by a row, too young) and, when
//! the store left some listed uploads out because they are not its own, a count of those. A
//! failed abort is a rate-limited warning with the store's error, and the pass goes on with the
//! next key; a failed listing or read ends the pass and the next one tries again. The task runs a
//! pass as it starts and then every [`CLEANUP_PERIOD`], and ends when the stop begins, in its
//! wait and in its work.
//!
//! Never logged: an object key, an upload ID, a URL or the text of a database error (the
//! SQLSTATE only). The store's errors are fixed text.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::PgPool;

use crate::db;
use crate::health::may_log;
use crate::hub::Hub;
use crate::session::now;
use crate::storage::{MultipartStore, ObjectKey, StoreError};
use crate::uploads::{Backend, live_state};

/// How old an unfinished upload must be before a pass aborts it: 24 hours.
pub const UNFINISHED_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The time between two passes; the first runs at the start.
pub const CLEANUP_PERIOD: Duration = Duration::from_secs(60 * 60);
/// The most keys one read of the rows takes.
const KEY_BATCH: usize = 500;
/// A failed abort is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// What a pass did, in counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Keys whose uploads were aborted.
    pub aborted: usize,
    /// Keys whose abort failed.
    pub failed: usize,
    /// Old keys that a row names, which stay.
    pub named: usize,
    /// Keys with an upload younger than the age, which stay.
    pub young: usize,
    /// Uploads the store listed and left out because they are not its own.
    pub skipped: usize,
}

/// Why a pass ended before it finished.
#[derive(Debug)]
enum Stopped {
    Store(StoreError),
    Database(sqlx::Error),
}

/// The log gate of the failed aborts, shared by the passes of one task.
type Gate = Mutex<Option<Instant>>;

/// Runs the cleanup until the stop: one pass at the start, then one every period of the backend
/// ([`CLEANUP_PERIOD`]). It ends at once when the backend has no store, and when the stop begins,
/// in its wait and in its work alike, since `Server::run` waits for the hub's task set to empty.
pub(crate) async fn run(pool: PgPool, hub: Hub, backend: Backend) {
    let Some(store) = backend.shared_store() else {
        return;
    };
    let gate = Gate::default();
    let mut stopping = hub.stopping();
    // A tick missed because the pass was slow gives one pass, not a burst.
    let mut ticks = tokio::time::interval(backend.cleanup_period());
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => return,
            _ = ticks.tick() => {}
        }
        tokio::select! {
            _ = async { let _ = stopping.wait_for(|stop| *stop).await; } => return,
            () = logged_pass(&pool, store.as_ref(), backend.cleanup_age(), &gate) => {
                backend.count_cleanup_pass();
            }
        }
    }
}

/// One pass with its log lines.
async fn logged_pass(pool: &PgPool, store: &dyn MultipartStore, age: Duration, gate: &Gate) {
    match pass(pool, store, age, gate).await {
        Ok(report) => {
            if report.skipped > 0 {
                tracing::warn!(
                    skipped = report.skipped,
                    "upload cleanup: listed uploads left out, not issued by this store"
                );
            }
            tracing::info!(
                aborted = report.aborted,
                failed = report.failed,
                named = report.named,
                young = report.young,
                "upload cleanup: pass ended"
            );
        }
        Err(Stopped::Store(error)) => {
            tracing::warn!(%error, "upload cleanup: the object store could not list the uploads");
        }
        Err(Stopped::Database(error)) => {
            // The SQLSTATE only.
            let (db::Failure::Unavailable(why) | db::Failure::Internal(why)) = db::failure(&error);
            tracing::warn!(why, "upload cleanup: the rows could not be read");
        }
    }
}

/// One pass: aborts what is old and named by no live row. A failed abort is counted and warned
/// about (through `gate`) and the pass goes on; a failed listing or read ends it, with nothing
/// aborted for the keys not yet judged.
async fn pass(
    pool: &PgPool,
    store: &dyn MultipartStore,
    age: Duration,
    gate: &Gate,
) -> Result<Report, Stopped> {
    let listed = store.list_unfinished().await.map_err(Stopped::Store)?;
    let mut report = Report {
        skipped: listed.skipped,
        ..Report::default()
    };
    // A key is old when all its uploads are; an initiation time after this clock's is not old.
    let mut young = HashSet::new();
    let mut old = Vec::new();
    for upload in listed.uploads {
        if upload
            .initiated
            .elapsed()
            .is_ok_and(|elapsed| elapsed >= age)
        {
            old.push(upload.key);
        } else {
            young.insert(upload.key);
        }
    }
    old.sort();
    old.dedup();
    old.retain(|key| !young.contains(key));
    report.young = young.len();

    for batch in old.chunks(KEY_BATCH) {
        let named = named_keys(pool, batch).await.map_err(Stopped::Database)?;
        for key in batch {
            if named.contains(key.as_str()) {
                report.named += 1;
            } else if let Err(error) = store.delete(key).await {
                report.failed += 1;
                if may_log(gate, now(), LOG_EVERY) {
                    tracing::warn!(%error, "upload cleanup: an unfinished upload could not be aborted");
                }
            } else {
                report.aborted += 1;
            }
        }
    }
    Ok(report)
}

/// The keys of `keys` that a live row names, in one short read: any row of `artifacts` or
/// `ir_documents`, and any live row of `job_objects`. Of every tenant.
async fn named_keys(pool: &PgPool, keys: &[ObjectKey]) -> Result<HashSet<String>, sqlx::Error> {
    let keys: Vec<&str> = keys.iter().map(ObjectKey::as_str).collect();
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let named: Vec<(String,)> = sqlx::query_as(concat!(
        "SELECT storage_key FROM artifacts WHERE storage_key = ANY($1) \
         UNION SELECT storage_key FROM ir_documents WHERE storage_key = ANY($1) \
         UNION SELECT storage_key FROM job_objects \
             WHERE storage_key = ANY($1) AND ",
        live_state!("job_objects")
    ))
    .bind(keys)
    .fetch_all(&mut *tx)
    .await?;
    Ok(named.into_iter().map(|(key,)| key).collect())
}

/// One pass against `pool` and `store`, for a test that needs its result at a moment it chooses.
/// Tests only.
#[doc(hidden)]
pub async fn pass_for_test(
    pool: &PgPool,
    store: &Arc<dyn MultipartStore>,
    age: Duration,
) -> Result<Report, String> {
    pass(pool, store.as_ref(), age, &Gate::default())
        .await
        .map_err(|stopped| format!("{stopped:?}"))
}
