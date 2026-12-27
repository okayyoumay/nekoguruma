//! The server's side of the agent's `reconcile` (design 5.3, ADR-520 item 4): the delivered jobs
//! that the agent no longer holds are ended, never sent again.
//!
//! The agent sends `reconcile` once per connection, after the server has acknowledged every event
//! appended before the agent read the highest number (ADR-520 item 3), so by the time it arrives
//! every report that explains a job missing from `heldJobs` is stored and applied. A job of the
//! agent, in the agent's own tenant, is ended when it is open, `heldJobs` does not name it and
//! either of these holds, both judged against the database's time of the stamp the connection
//! wrote before it registered (so that a job put on this connection is never judged by a list
//! taken before it):
//!
//! - its delivery was acknowledged before that time (`delivered_at`). A read-only kind ends
//!   `failed`, any other `needsOnSiteRecovery`, both with the failure code `notHeldByAgent`, which
//!   marks the end as the server's and so final (a later report does not replace it, unlike an
//!   agent's own needsOnSiteRecovery);
//! - its delivery was never acknowledged, it is still `received`, an operator has asked to cancel
//!   it and its latest mark (`delivery_marked_at`) is before that time: every frame of it went to an
//!   earlier connection, and the agent did not take it, so it ends `cancelled` with no failure code
//!   (ADR-569).
//!
//! Each end deletes the job's own vehicle lock in the same statement (8.8).
//!
//! The judgement needs the connection's start: a `reconcile` from a connection that is no longer
//! the agent's current one, or whose stamp failed, ends nothing, and the expiry task still bounds
//! every job (ADR-520 items 2 and 5). A job ID that is not a canonical UUID names no job and is left
//! out.

use shared_proto::{AgentId, JobId};
use sqlx::PgPool;

use crate::db::{delete_own_lock, statement_timeouts};
use crate::retention_settings::{self, job_retain_until};

/// `$1` the agent, `$2` the connection's start (seconds since the epoch), `$3` the held job IDs.
/// The rows are locked in ID order. Answers the ended jobs with their end. A job that was never
/// acknowledged ran nothing and ends `cancelled` (ADR-569). Of the others, the kinds that change
/// nothing on the vehicle end `failed`; any other kind ends `needsOnSiteRecovery`, since the agent
/// may have changed the vehicle before its state was lost.
const END_SQL: &str = concat!(
    "WITH ended AS ( \
       UPDATE jobs SET \
           state = CASE WHEN delivered_at IS NULL THEN 'cancelled' \
               WHEN kind IN ('acquire','identify','monitorSession','monitorCapture') \
               THEN 'failed' ELSE 'needsOnSiteRecovery' END, \
           failure_code = CASE WHEN delivered_at IS NULL THEN NULL ELSE 'notHeldByAgent' END, \
           procedure_code = NULL, failure_detail = NULL, \
           finished_at = now(), expired_at_deadline = false, retain_until = ",
    job_retain_until!("now()", "jobs.tenant_id"),
    " \
       WHERE (tenant_id, id) IN ( \
         SELECT tenant_id, id FROM jobs \
         WHERE agent_id = $1::uuid \
           AND tenant_id = (SELECT tenant_id FROM agents WHERE id = $1::uuid) \
           AND finished_at IS NULL \
           AND NOT (id = ANY($3::uuid[])) \
           AND (delivered_at < to_timestamp($2::float8) \
               OR (delivered_at IS NULL AND state = 'received' \
                   AND cancel_requested_at IS NOT NULL \
                   AND delivery_marked_at < to_timestamp($2::float8))) \
         ORDER BY tenant_id, id FOR UPDATE) \
       RETURNING tenant_id, id, vin, state), \
     released AS ( ",
    delete_own_lock!(),
    ") \
     SELECT id::text, state FROM ended ORDER BY id"
);

/// Ends, in one transaction, every open job of `agent` that is not in `held` and that was
/// delivered before `since` (the database's time at which the connection began, in seconds since
/// the epoch), or was cancelled and put on a connection only before it without an acknowledgement,
/// and answers each ended job's ID with its end.
pub(crate) async fn end_not_held(
    pool: &PgPool,
    agent: &AgentId,
    since: f64,
    held: &[JobId],
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let held: Vec<&str> = held
        .iter()
        .map(|job| job.0.as_str())
        .filter(|id| shared_proto::is_canonical_uuid(id))
        .collect();
    // Read committed, so that the end reads the retention setting as it is once the lock is
    // granted (ADR-587); the lock comes before any job's row lock.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    retention_settings::lock_shared_of_agent(&mut tx, &agent.0).await?;
    let ended: Vec<(String, String)> = sqlx::query_as(END_SQL)
        .bind(&agent.0)
        .bind(since)
        .bind(&held)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ended)
}
