//! The delivery of operators' cancel requests to the agents (design 5.3, 5.6; ADR-568): the task of
//! the hub's set that sends `cancelCommand` for every job that is not finished, has a recorded
//! cancel and whose agent is connected. The route that records a request is in [`crate::jobs`].
//!
//! The command has no answer: the job's own reports end it. So a pass sends each due job's command
//! and remembers, in memory, the connection that took it. A job is due when it was never sent by
//! this process, when its agent has a newer connection than the one it was sent on, when
//! [`Settings::lease`] has passed since, when a `reconcile` of its agent has been applied, or when
//! a job frame has been queued for its agent. Those last two make due only what was sent before
//! them ([`Hub::send_cancel_command`] numbers each send), however late the task acts on the wake.
//! A pass runs every [`Settings::period`], and at once
//! when the hub is woken ([`Hub::wake_cancels`]): by a new request, by an applied `reconcile` and
//! by the delivery queue after it queued a job, so that a cancel that reached the connection
//! before its job's frame goes again behind it. A command is therefore sent at least once to a
//! connected agent and again until the job ends.
//!
//! Fairness and bounds: a pass reads at most [`PER_AGENT`] jobs of each agent, the oldest request
//! first, and [`BATCH`] in all, the lowest ranks first, and sends with [`Hub::send_in_order`].
//! Revoked agents are sent nothing. The task writes nothing to the database.
//!
//! The task ends when the stop begins. A failed pass is logged at most once in [`LOG_EVERY`] and
//! is tried again at the next tick.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use shared_proto::{AgentId, JobId};
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::comm_log_requests::{LEASE, PERIOD};
use crate::db::{failure, statement_timeouts};
use crate::health::may_log;
use crate::hub::{ConnectionId, Hub, OUTBOUND_CAPACITY};
use crate::resend::Sent;
use crate::session::now;

/// How many jobs one pass sends.
const BATCH: i64 = 100;
/// How many jobs of one agent a pass reads: what its outbound queue holds.
#[expect(
    clippy::cast_possible_wrap,
    reason = "OUTBOUND_CAPACITY is 16, far below i64::MAX"
)]
const PER_AGENT: i64 = OUTBOUND_CAPACITY as i64;
/// A failed pass is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// When the task passes. Tests shorten or lengthen the period and the lease and count the passes.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct Settings {
    /// The time between two passes.
    pub period: Duration,
    /// How long a sent command is left alone before it is sent again.
    pub lease: Duration,
    /// Counts the passes that finished (a test waits on it).
    pub passes: Option<Arc<AtomicU64>>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            period: PERIOD,
            lease: LEASE,
            passes: None,
        }
    }
}

/// The jobs to send: not finished, with a recorded cancel, of a connected agent (`$1`) that is not
/// revoked, without the jobs `$2`; at most `$3` of each agent and `$4` in all.
#[doc(hidden)]
pub const DUE_SQL: &str = "SELECT id::text, agent_id::text FROM ( \
       SELECT j.id, j.agent_id, j.cancel_requested_at, \
         row_number() OVER (PARTITION BY j.agent_id \
           ORDER BY j.cancel_requested_at, j.id) AS rank \
       FROM jobs j \
       JOIN agents a ON a.id = j.agent_id AND a.tenant_id = j.tenant_id AND a.revoked_at IS NULL \
       WHERE j.cancel_requested_at IS NOT NULL AND j.finished_at IS NULL \
         AND j.agent_id = ANY($1::uuid[]) AND j.id <> ALL($2::uuid[])) due \
     WHERE rank <= $3 ORDER BY rank, cancel_requested_at, id LIMIT $4";

/// Resolves when the stop has begun (or the hub is gone).
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Runs the passes until the stop.
pub(crate) async fn run(
    hub: Hub,
    pool: PgPool,
    mut stopping: watch::Receiver<bool>,
    settings: Settings,
) {
    // A tick missed because the task was slow gives one pass, not a burst.
    let mut ticks = interval_at(Instant::now() + settings.period, settings.period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let gate = Mutex::new(None);
    let mut sent = Sent::default();
    loop {
        tokio::select! {
            () = stopped(&mut stopping) => return,
            _ = ticks.tick() => {}
            resend = hub.cancel_wake() => forget_resent(&mut sent, &resend),
        }
        let done = tokio::select! {
            () = stopped(&mut stopping) => return,
            done = pass(&hub, &pool, settings.lease, &mut sent) => done,
        };
        match done {
            Ok(()) => {
                if let Some(passes) = &settings.passes {
                    passes.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(error) => {
                if may_log(&gate, now(), LOG_EVERY) {
                    let why = failure(&error);
                    tracing::warn!(?why, "the cancel request pass failed; it is tried again");
                }
            }
        }
    }
}

/// Forgets, for each agent of a wake, the commands sent before the wake, so that they go again.
fn forget_resent(sent: &mut Sent<String>, resend: &HashMap<AgentId, u64>) {
    for (agent, epoch) in resend {
        sent.forget_agent_before(agent, *epoch);
    }
}

/// One pass: reads the due jobs and sends each one's command.
async fn pass(
    hub: &Hub,
    pool: &PgPool,
    lease: Duration,
    sent: &mut Sent<String>,
) -> Result<(), sqlx::Error> {
    let connections: HashMap<AgentId, ConnectionId> = hub.connected().into_iter().collect();
    sent.expire(now(), lease);
    if connections.is_empty() {
        return Ok(());
    }
    let agents: Vec<&str> = connections.keys().map(|agent| agent.0.as_str()).collect();
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    let due: Vec<(String, String)> = sqlx::query_as(DUE_SQL)
        .bind(agents)
        .bind(sent.on_current(&connections))
        .bind(PER_AGENT)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let due: Vec<(JobId, AgentId)> = due
        .into_iter()
        .map(|(job, agent)| (JobId(job), AgentId(agent)))
        .collect();
    let settled = Hub::send_in_order(
        due,
        |(_, agent)| agent,
        || false,
        |(job, agent)| hub.send_cancel_command(agent, job),
    );
    for ((job, agent), result) in settled {
        // The only other result is a frame that cannot be encoded, which a UUID never makes.
        if let Ok((connection, epoch)) = result {
            sent.record(job.0, agent, connection, now(), epoch);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ADR-569 item 1: a wake makes due what was queued before it, not what was queued since,
    // however late the task acts on it.
    #[tokio::test]
    async fn a_wake_acted_on_late_keeps_the_commands_sent_after_it() {
        let hub = Hub::new();
        let agent = AgentId("a".to_owned());
        let registered = hub.register(&agent).unwrap();
        let connections = HashMap::from([(agent.clone(), registered.id)]);
        let mut sent = Sent::default();
        let send = |sent: &mut Sent<String>, job: &str| {
            let (connection, epoch) = hub
                .send_cancel_command(&agent, &JobId(job.to_owned()))
                .unwrap();
            sent.record(job.to_owned(), agent.clone(), connection, now(), epoch);
        };

        send(&mut sent, "before");
        hub.wake_cancels_for(&agent);
        send(&mut sent, "after");
        forget_resent(&mut sent, &hub.cancel_wake().await);
        assert_eq!(sent.on_current(&connections), ["after"]);

        // Of two wakes not yet acted on, the later one counts.
        hub.wake_cancels_for(&agent);
        send(&mut sent, "between");
        hub.wake_cancels_for(&agent);
        forget_resent(&mut sent, &hub.cancel_wake().await);
        assert_eq!(sent.on_current(&connections), Vec::<String>::new());
    }
}
