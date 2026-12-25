//! The job delivery queue (design 5.3, 12, 14.1; ADR-476, ADR-479): one task of the hub's set that
//! polls the `jobs` table and puts each job's stored instruction on the connection of the agent it
//! is for, stores the agents' numbered events, and is the only consumer of [`Hub::inbox`].
//!
//! A pass is one transaction: it ends the jobs signed by a key that is no longer active, takes the
//! rows of the agents connected to this instance (the oldest few of each, at most one connection's
//! worth, ranked within the agent, and in all at most [`PASS_LIMIT`] rows, the lowest ranks first,
//! so that every agent with work gets its oldest job into the pass before any agent gets its
//! second, and there is no state between passes), locks them with `FOR UPDATE SKIP LOCKED`, queues
//! a frame for each through the hub (which never waits) and marks the rows it queued, so that two
//! instances never hold one row at once. A mark that is not acknowledged is released when its
//! connection is no longer current, and expires after the lease: delivery is at least once (a
//! commit that fails after the frame was queued leaves the row as it was before the send, or, when
//! the commit went through though it was reported as failed, at the new mark; either way it can
//! be sent again), and a resend carries the same stored bytes under a new command ID. The agent's
//! answers settle a delivery by connection and command ID, and write only while the row still
//! carries a mark token the delivery expects (the one the row had when it was taken, and the one
//! the mark returned, until the commit is known); a rejection ends the job, and nothing is resent
//! after it.
//!
//! A job an operator has asked to cancel is not taken, so that it is not put on a connection
//! again (ADR-568); an applied `reconcile` wakes the task that sends the cancel.
//!
//! A pass takes only the jobs a connection's capabilities report allows (ADR-521 item 6): the
//! report must list the job's VCI as loadable and the schema version of each IR document it names.
//! Other jobs are held, stay `received` with no attempt, and are logged once per job and
//! connection; the frame goes on the connection whose report allowed it, never on a successor.
//! Each new report is also written to `agents.capabilities` (item 5), which delivery never reads.
//!
//! The numbered events in the inbox (ADR-478 item 6, ADR-479) are split out before the answers are
//! applied and are stored by [`crate::agent_events::store`], one transaction per agent, after the
//! iteration's answers have been written. An event is acknowledged on the connection it came on,
//! or its connection closed with 1002, only after the transaction has committed. A transaction
//! that fails keeps the events, which count against the same bound as the buffered messages
//! ([`HELD_LIMIT`], past which the inbox is not read), and the next tick tries again; the first
//! failure ends the round, and the failed agent's events go behind the others'. A connection closed for
//! a bad event has its later events dropped until it leaves the hub's snapshot. `logUploadAnswer`
//! messages are handed to the communication-log task ([`crate::comm_log_requests`]); a `reconcile`
//! ends the delivered jobs its agent no longer holds ([`crate::reconcile`], ADR-520 item 4), after
//! the iteration's events, in a transaction of its own, and only while its connection is still the
//! agent's current one; one whose write fails is kept and tried again on the next tick. `progress`
//! messages are dropped.
//!
//! The task ends when the stop begins, in its waits and in the pass's read; once a frame has been
//! queued the pass finishes its mark. While a pass or a write waits on the database the inbox is
//! still read into a buffer, so that the database never fills it, and an answer that could not be
//! written is kept for the next attempt. The steps that need no database ([`dispatch`],
//! [`Queue::step`] and [`draining`]) are plain functions, so they are tested without one.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_proto::{AgentId, AgentMessage, CLOSE_CODE_PROTOCOL, CapabilitiesReport};
use sqlx::{PgConnection, PgPool};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::agent_events::{self, Cause, Event, Stored};
use crate::comm_log_requests::Answer;
use crate::db::{delete_own_lock, failure, statement_timeouts};
use crate::health::may_log;
use crate::hub::{ConnectionId, Delivery, Hub, Inbound, OUTBOUND_CAPACITY};
use crate::reconcile;
use crate::session::now;

/// A failed pass or write is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// How many rows one pass reads for one agent: what the agent's outbound queue holds.
#[expect(
    clippy::cast_possible_wrap,
    reason = "OUTBOUND_CAPACITY is 16, far below i64::MAX"
)]
const PER_AGENT_LIMIT: i64 = OUTBOUND_CAPACITY as i64;
/// How many rows one pass takes in all, so that its transaction stays short.
const PASS_LIMIT: i64 = 64;
// A single agent with a backlog can still use a whole queue's worth of the pass.
const _: () = assert!(PASS_LIMIT >= PER_AGENT_LIMIT);
/// How many times an iteration applies what was buffered during a write before it goes on.
const APPLY_ROUNDS: usize = 4;
/// How many messages are buffered while the database is waited for, the events kept for a retry
/// among them; past this the inbox is not read and fills, and the connections stop reading, as
/// they do for any slow consumer.
const HELD_LIMIT: usize = 4096;
/// How many agents' events one round stores, so that a round stays short.
const EVENT_AGENTS_PER_ROUND: usize = 64;

/// When the queue polls and how long an unanswered delivery is kept (ADR-476). Tests shorten both.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct Settings {
    /// The time between two passes.
    pub period: Duration,
    /// How long a delivery may wait for its answer before the job can be taken again.
    pub lease: Duration,
    /// Counts the passes that read the database and finished (a test waits on it to know that a
    /// pass ran).
    pub passes: Option<Arc<AtomicU64>>,
    /// Counts the events the queue has seen, stored and answered as repeats (a test waits on it).
    pub events: Option<Arc<EventCounts>>,
}

/// What the queue has done with the agents' numbered events, for tests.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct EventCounts {
    /// Numbered events taken out of the inbox, once each, whether or not they were stored yet.
    pub seen: AtomicU64,
    /// Events stored, counted after their transaction committed.
    pub stored: AtomicU64,
    /// Repeats of a stored or deleted event whose text was the same, counted after the commit.
    pub duplicates: AtomicU64,
    /// Stored events that wrote to their job (design 5.6, ADR-481), counted after the commit.
    pub applied: AtomicU64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            period: Duration::from_secs(2),
            lease: Duration::from_secs(90),
            passes: None,
            events: None,
        }
    }
}

/// What a job needs of its agent's capabilities report (ADR-521 item 6), on the job row `t`: the
/// report lists the job's `vciId` as loadable (`$6` and `$7`, the agents and the VCIs of the
/// loadable pairs) and the schema version of each of the job's IR documents (`$8` and `$9`, the
/// agents and the versions of the reported pairs). A document without a row allows nothing.
macro_rules! allowed {
    () => {
        "EXISTS (SELECT 1 FROM unnest($6::uuid[], $7::text[]) AS v(agent, vci) \
           WHERE v.agent = t.agent_id AND v.vci = t.vci_id) \
         AND NOT EXISTS (SELECT 1 FROM unnest(t.ir_digests) AS d(digest) \
           LEFT JOIN ir_documents doc ON doc.tenant_id = t.tenant_id AND doc.digest = d.digest \
           WHERE doc.schema_version IS NULL OR NOT EXISTS ( \
             SELECT 1 FROM unnest($8::uuid[], $9::int4[]) AS s(agent, version) \
             WHERE s.agent = t.agent_id AND s.version = doc.schema_version))"
    };
}

/// The conditions of a job the queue may deliver, on the job row `t`, besides its agent's report:
/// `$2` the lease in seconds and `$3` the jobs in flight in this process.
macro_rules! deliverable {
    () => {
        "t.state = 'received' AND t.finished_at IS NULL AND t.delivered_at IS NULL \
         AND (t.delivery_sent_at IS NULL \
           OR t.delivery_sent_at < now() - make_interval(secs => $2::float8)) \
         AND t.start_deadline > now() \
         AND t.signing_key_id = (SELECT key_id FROM instruction_keys WHERE retired_at IS NULL) \
         AND t.cancel_requested_at IS NULL \
         AND t.id <> ALL($3::uuid[])"
    };
}

/// The take: `$1` the connected agents that have sent a capabilities report (`text[]`), `$2` the
/// lease in seconds, `$3` the jobs that are in flight in this process, `$4` the limit for each
/// agent, `$5` the limit for the pass, `$6` to `$9` the reports' pairs ([`allowed`]). A job its
/// agent's report does not allow is left where it is, `received` with no attempt counted (ADR-521
/// item 6), and takes no place in the limits.
///
/// `ranked` reads, for each agent, its oldest `$4` rows (a lateral select, which lets the planner
/// reach them through `jobs_pending`) and numbers them within the agent. `chosen` keeps the first
/// `$5` of all by (position, created, id): the oldest job of every agent before any agent's second,
/// so that an agent with many old jobs, or one that takes nothing, holds back no other agent's
/// first job, and an agent with no work takes no place. Neither step locks: a window function
/// cannot be combined with `FOR UPDATE`, and locking before the limit would hold rows the limit
/// then drops. The last step locks only the chosen rows, skipping those another pass holds (that
/// pass commits, so the rows are free again by the next pass; two instances cannot skip each
/// other's rows for good), and checks the conditions again on the row it locked, as the row may
/// have changed since it was read. The last column is the row's mark before the send (null, or an
/// expired one), the token a delivery whose mark does not commit still expects.
#[doc(hidden)]
pub const TAKE_SQL: &str = concat!(
    "\
WITH ranked AS ( \
  SELECT c.tenant_id, c.id, c.created_at, \
         row_number() OVER (PARTITION BY c.agent_id ORDER BY c.created_at, c.id) AS pos \
  FROM agents a CROSS JOIN LATERAL ( \
    SELECT t.tenant_id, t.id, t.agent_id, t.created_at \
    FROM jobs t \
    WHERE t.tenant_id = a.tenant_id AND t.agent_id = a.id AND ",
    deliverable!(),
    " AND ",
    allowed!(),
    " \
    ORDER BY t.created_at, t.id \
    LIMIT $4 \
  ) c \
  WHERE a.revoked_at IS NULL AND a.id = ANY($1::uuid[]) \
), chosen AS ( \
  SELECT tenant_id, id, created_at, pos FROM ranked ORDER BY pos, created_at, id LIMIT $5 \
) \
SELECT j.tenant_id::text, j.id::text, j.agent_id::text, j.signed_job, j.delivery_attempts, \
       j.delivery_sent_at::text \
FROM chosen c JOIN jobs j ON j.tenant_id = c.tenant_id AND j.id = c.id \
WHERE j.state = 'received' AND j.finished_at IS NULL AND j.delivered_at IS NULL \
  AND (j.delivery_sent_at IS NULL OR j.delivery_sent_at < now() - make_interval(secs => $2::float8)) \
  AND j.start_deadline > now() AND j.cancel_requested_at IS NULL \
ORDER BY c.pos, c.created_at, c.id \
FOR UPDATE OF j SKIP LOCKED"
);

/// The jobs of the connected agents that have sent a report which the queue would deliver but
/// for that report (ADR-521 item 6), at most `$4`, oldest first, with whether the report lists
/// the job's VCI as loadable: `$1` the agents, `$2` to `$9` as in [`TAKE_SQL`] (`$5` unused),
/// except that `$3` also skips the jobs already logged on their agent's current connection, so
/// the scan moves on to the next held jobs. The queue logs each once per connection.
const HELD_SQL: &str = concat!(
    "\
SELECT t.id::text, t.agent_id::text, \
       EXISTS (SELECT 1 FROM unnest($6::uuid[], $7::text[]) AS v(agent, vci) \
         WHERE v.agent = t.agent_id AND v.vci = t.vci_id) \
FROM jobs t JOIN agents a ON a.tenant_id = t.tenant_id AND a.id = t.agent_id \
WHERE a.revoked_at IS NULL AND t.agent_id = ANY($1::uuid[]) AND $5::int8 >= 0 AND ",
    deliverable!(),
    " AND NOT (",
    allowed!(),
    ") \
ORDER BY t.created_at, t.id \
LIMIT $4"
);

/// Ends the undelivered jobs whose key is not the active one and whose instruction is not
/// outstanding, skipping rows another pass holds; with no active key the comparison is null and
/// nothing is ended. Each ended job releases the vehicle lock it holds, in the same statement
/// (design 8.8); the result counts the ended jobs, as the delete's rows do not.
const SWEEP_SQL: &str = concat!(
    "\
WITH ended AS ( \
  UPDATE jobs SET state = 'failed', failure_code = 'instructionKeyRetired', \
      failure_detail = 'the instruction was signed by a key that is no longer active', \
      finished_at = now() \
  WHERE (tenant_id, id) IN ( \
    SELECT tenant_id, id FROM jobs \
    WHERE state = 'received' AND finished_at IS NULL AND delivered_at IS NULL \
      AND (delivery_sent_at IS NULL OR delivery_sent_at < now() - make_interval(secs => $1::float8)) \
      AND signing_key_id <> (SELECT key_id FROM instruction_keys WHERE retired_at IS NULL) \
    FOR UPDATE SKIP LOCKED) \
  RETURNING tenant_id, id, vin), \
released AS ( ",
    delete_own_lock!(),
    ") \
SELECT count(*) FROM ended"
);

/// The mark is the time of the statement, not of the transaction, so that the lease counts from
/// the moment the frame was queued; it is returned, and kept in the flight as the token the
/// answer's writes check once the commit has succeeded.
const MARK_SQL: &str = "\
UPDATE jobs SET delivery_attempts = delivery_attempts + 1, delivery_sent_at = statement_timestamp() \
WHERE tenant_id = $1::uuid AND id = $2::uuid \
RETURNING delivery_sent_at::text";

/// Ends the job and releases the vehicle lock it holds (design 8.8).
const TOO_LARGE_SQL: &str = concat!(
    "\
WITH ended AS ( \
  UPDATE jobs SET state = 'failed', failure_code = 'internal', \
      failure_detail = 'the instruction is too large to send', finished_at = now() \
  WHERE tenant_id = $1::uuid AND id = $2::uuid \
  RETURNING tenant_id, id, vin) ",
    delete_own_lock!()
);

/// The condition on the row's mark and attempts that the answer's writes share, with the numbers of
/// the parameters it uses: the attempt number this delivery recorded (n + 1), the mark the row had
/// when it was taken (null for none), the mark the database returned (null when none came), and
/// whether the prior mark still counts.
///
/// A mark whose commit is not known leaves the row in one of two states: untouched, with the
/// prior mark and n attempts, or marked, with the returned mark and n + 1 attempts. So the prior
/// mark goes with n (one less than the delivery's number) and the returned mark with n + 1; each
/// pair alone would accept a row another delivery has since marked (the same mark under a later
/// attempt, or the same attempt under a later mark). Once the commit is known to have succeeded the
/// prior mark no longer counts, as a row whose mark was cleared must not match it.
macro_rules! mark_guard {
    ($attempts:literal, $prior:literal, $returned:literal, $prior_counts:literal) => {
        concat!(
            "AND ((",
            $prior_counts,
            "::bool AND delivery_sent_at IS NOT DISTINCT FROM ",
            $prior,
            "::timestamptz AND delivery_attempts = ",
            $attempts,
            "::int4 - 1) \
              OR (delivery_sent_at = ",
            $returned,
            "::timestamptz AND delivery_attempts = ",
            $attempts,
            "::int4))"
        )
    };
}

/// The attempts are raised to the answered delivery's, in case its mark's commit failed. `$3` is
/// the delivery's attempt number, `$4` to `$6` the tokens of [`mark_guard`]: a row that carries one
/// of them is settled, a row another delivery has marked since is not touched.
const DELIVERED_SQL: &str = concat!(
    "UPDATE jobs SET delivered_at = now(), delivery_attempts = GREATEST(delivery_attempts, $3) \
     WHERE tenant_id = $1::uuid AND id = $2::uuid AND finished_at IS NULL AND delivered_at IS NULL ",
    mark_guard!("$3", "$4", "$5", "$6")
);

/// `$3` is the reason, `$4` the delivery's attempt number, `$5` to `$7` the tokens. A job it ends
/// releases the vehicle lock it holds (design 8.8); a job it does not end releases nothing.
const REJECTED_SQL: &str = concat!(
    "WITH ended AS ( \
       UPDATE jobs SET state = 'failed', failure_code = 'instructionRejected', \
           failure_detail = $3, finished_at = now() \
       WHERE tenant_id = $1::uuid AND id = $2::uuid AND state = 'received' \
         AND finished_at IS NULL AND delivered_at IS NULL ",
    mark_guard!("$4", "$5", "$6", "$7"),
    " RETURNING tenant_id, id, vin) ",
    delete_own_lock!()
);

/// Clears the mark only while it is still this delivery's (attempt number and tokens, as above).
const RELEASE_SQL: &str = concat!(
    "UPDATE jobs SET delivery_sent_at = NULL \
     WHERE tenant_id = $1::uuid AND id = $2::uuid AND delivered_at IS NULL AND finished_at IS NULL ",
    mark_guard!("$3", "$4", "$5", "$6")
);

/// A row as the take returns it.
type TakenRow = (String, String, String, Vec<u8>, i32, Option<String>);

/// A row the take returned.
#[derive(Debug)]
struct Taken {
    tenant: String,
    id: String,
    agent: AgentId,
    /// The agent's connection whose report allowed the job, and that report: the job is sent
    /// only while both are still the agent's current ones.
    connection: ConnectionId,
    report: Arc<CapabilitiesReport>,
    signed_job: Vec<u8>,
    /// The attempts recorded before this one.
    attempts: i32,
    /// The row's mark (text) when it was taken: null, or an expired one.
    prior_mark: Option<String>,
}

/// What [`dispatch`] did with the taken rows.
#[derive(Debug, Default)]
struct Dispatched {
    sent: Vec<(Taken, Delivery)>,
    too_large: Vec<Taken>,
}

/// Queues the taken rows, in the order given, each on the connection whose report allowed it. An
/// agent whose queue is full or whose current connection is not that one gets nothing more this
/// pass, so its later jobs keep their place; a frame
/// over the limit can never be sent and ends its job. `stopped` is asked before each send.
fn dispatch(hub: &Hub, taken: Vec<Taken>, stopped: impl Fn() -> bool) -> Dispatched {
    let mut out = Dispatched::default();
    let settled = Hub::send_in_order(
        taken,
        |job| &job.agent,
        stopped,
        |job| {
            hub.send_job_command_on(
                &job.agent,
                job.connection,
                &job.report,
                STANDARD.encode(&job.signed_job),
            )
        },
    );
    for (job, result) in settled {
        match result {
            Ok(delivery) => out.sent.push((job, delivery)),
            // Anything else the helper settles is a frame that can never be sent.
            Err(_) => out.too_large.push(job),
        }
    }
    out
}

/// A delivery that has been queued and is not settled yet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Flight {
    tenant: String,
    id: String,
    agent: AgentId,
    /// The attempt number this delivery recorded.
    attempts: i32,
    sent_at: std::time::Instant,
    /// The mark (text) the row had when it was taken: null, or an expired one. The row carries it
    /// while the mark's commit has not gone through.
    prior: Option<String>,
    /// The mark the database returned, when it returned one: the row carries it once the commit
    /// has gone through, which a commit that was reported as failed may have done.
    returned: Option<String>,
    /// The mark's commit succeeded, so the row carries `returned` and `prior` no longer counts.
    committed: bool,
}

/// What an answer or a departure asks the database to write.
#[derive(Debug, Default, PartialEq, Eq)]
struct Step {
    delivered: Vec<Flight>,
    rejected: Vec<(Flight, String)>,
    released: Vec<Flight>,
}

impl Step {
    fn is_empty(&self) -> bool {
        self.delivered.is_empty() && self.rejected.is_empty() && self.released.is_empty()
    }

    /// Adds what `other` asks to this step, which was not written yet.
    fn append(&mut self, mut other: Step) {
        self.delivered.append(&mut other.delivered);
        self.rejected.append(&mut other.rejected);
        self.released.append(&mut other.released);
    }

    /// The jobs this step still has to write about; the take leaves them out.
    fn ids(&self) -> impl Iterator<Item = String> + '_ {
        let rejected = self.rejected.iter().map(|(flight, _)| flight);
        self.delivered
            .iter()
            .chain(rejected)
            .chain(&self.released)
            .map(|flight| flight.id.clone())
    }
}

/// The deliveries in flight, by connection and command ID. It is the memory of one process: the
/// database holds only the marks.
#[derive(Debug, Default)]
struct Queue {
    flights: HashMap<(ConnectionId, String), Flight>,
}

impl Queue {
    /// Remembers what a pass queued, before its mark is committed: a commit that fails leaves
    /// the row as it was, and the entry keeps it from being taken again here.
    fn register(&mut self, sent: &[(Taken, Delivery)], at: std::time::Instant) {
        for (job, delivery) in sent {
            self.flights.insert(
                (delivery.connection, delivery.command_id.clone()),
                Flight {
                    tenant: job.tenant.clone(),
                    id: job.id.clone(),
                    agent: job.agent.clone(),
                    attempts: job.attempts + 1,
                    sent_at: at,
                    prior: job.prior_mark.clone(),
                    returned: None,
                    committed: false,
                },
            );
        }
    }

    /// Records the marks the database returned (job, attempt number, mark). When the commit
    /// succeeded only the returned mark counts from then on; when it failed the row may have gone
    /// either way (a failure can be reported for a commit that happened), and both are kept.
    fn set_marks(&mut self, marks: &[(String, i32, String)], committed: bool) {
        for flight in self.flights.values_mut() {
            if let Some((_, _, mark)) = marks
                .iter()
                .find(|(id, attempts, _)| *id == flight.id && *attempts == flight.attempts)
            {
                flight.returned = Some(mark.clone());
                flight.committed = committed;
            }
        }
    }

    /// The jobs in flight, which the take leaves out.
    fn in_flight(&self) -> Vec<String> {
        self.flights.values().map(|f| f.id.clone()).collect()
    }

    /// Applies what the inbox gave and what `snapshot` (the connections taken before the inbox
    /// was drained) shows. An answer settles the flight with its connection and command ID, from
    /// the agent that owns it; nothing else does, so an unknown or repeated answer is ignored.
    /// Then the flights whose connection is no longer current are released, and those older than
    /// `lease` are forgotten (their mark expires by itself). An answer read before its connection
    /// left is applied before the release; one read after the snapshot matches nothing the next
    /// time, which can cost one duplicate (design 5.3).
    fn step(
        &mut self,
        snapshot: &[(AgentId, ConnectionId)],
        inbound: Vec<Inbound>,
        at: std::time::Instant,
        lease: Duration,
    ) -> Step {
        let mut step = Step::default();
        for item in inbound {
            let (command_id, reason) = match item.message {
                AgentMessage::CommandAck { command_id } => (command_id, None),
                AgentMessage::CommandRejected { command_id, reason } => (command_id, Some(reason)),
                other => {
                    tracing::debug!(
                        agent_id = %item.agent.0,
                        kind = ?std::mem::discriminant(&other),
                        "the delivery queue drops a message that is not an answer to a command"
                    );
                    continue;
                }
            };
            let key = (item.connection, command_id);
            if self.flights.get(&key).is_none_or(|f| f.agent != item.agent) {
                continue;
            }
            let flight = self.flights.remove(&key).expect("checked above");
            match reason {
                None => step.delivered.push(flight),
                Some(reason) => {
                    let name = serde_json::to_value(reason)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".to_owned());
                    step.rejected.push((flight, name));
                }
            }
        }
        let current: HashSet<ConnectionId> = snapshot.iter().map(|(_, id)| *id).collect();
        self.flights.retain(|(connection, _), flight| {
            if !current.contains(connection) {
                step.released.push(flight.clone());
                false
            } else {
                at.duration_since(flight.sent_at) < lease
            }
        });
        step
    }
}

/// Resolves when the stop has begun (or the hub is gone).
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Runs `work`, which waits on the database, and meanwhile reads the inbox into `held` (up to
/// [`HELD_LIMIT`] messages, with the `kept` events that wait for a retry counted in), so that a
/// slow database does not fill the inbox and stop the connections reading. The messages are
/// applied by the next iteration.
async fn draining<T>(
    inbox: &mut mpsc::Receiver<Inbound>,
    held: &mut Vec<Inbound>,
    kept: usize,
    work: impl Future<Output = T>,
) -> T {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            out = &mut work => return out,
            item = inbox.recv(), if held.len() + kept < HELD_LIMIT => match item {
                Some(item) => held.push(item),
                // No sender is left: nothing more comes.
                None => return work.await,
            },
        }
    }
}

/// Takes the numbered events out of `messages`, in order, and returns them with everything else.
fn split_events(messages: Vec<Inbound>) -> (Vec<Event>, Vec<Inbound>) {
    let mut events = Vec::new();
    let mut rest = Vec::new();
    for message in messages {
        match Event::of(message) {
            Ok(event) => events.push(event),
            Err(message) => rest.push(*message),
        }
    }
    (events, rest)
}

/// Hands the `logUploadAnswer` messages in `messages` to `sink`, the communication-log task's
/// channel (design 8.11, ADR-508 item 4), and returns the rest. The hand-over never waits: an
/// answer for a full channel is dropped, which costs one repeat of the command's lease, since the
/// agent answers again each time. With no sink the answers are returned with the rest, and the
/// queue's step drops them.
fn forward_log_answers(
    sink: Option<&mpsc::Sender<Answer>>,
    gate: &Mutex<Option<std::time::Instant>>,
    messages: Vec<Inbound>,
) -> Vec<Inbound> {
    let Some(sink) = sink else {
        return messages;
    };
    let mut rest = Vec::new();
    for item in messages {
        let AgentMessage::LogUploadAnswer {
            job_id,
            generation,
            outcome,
        } = item.message
        else {
            rest.push(item);
            continue;
        };
        let answer = Answer {
            agent: item.agent,
            job_id,
            generation,
            outcome,
        };
        // A closed channel means the task has ended (the stop): nothing to say.
        if let Err(mpsc::error::TrySendError::Full(_)) = sink.try_send(answer)
            && may_log(gate, now(), LOG_EVERY)
        {
            tracing::debug!(
                "a log upload answer was dropped: the task that applies them is behind"
            );
        }
    }
    rest
}

/// A `reconcile` waiting to be applied: the agent, the connection it came on and the jobs it holds.
struct Reconcile {
    agent: AgentId,
    connection: ConnectionId,
    held: Vec<shared_proto::JobId>,
}

/// Takes the `reconcile` messages out of `messages`, in order, and returns them with the rest.
fn split_reconciles(messages: Vec<Inbound>) -> (Vec<Reconcile>, Vec<Inbound>) {
    let mut reconciles = Vec::new();
    let mut rest = Vec::new();
    for item in messages {
        match item.message {
            AgentMessage::Reconcile { held_jobs } => reconciles.push(Reconcile {
                agent: item.agent,
                connection: item.connection,
                held: held_jobs,
            }),
            message => rest.push(Inbound { message, ..item }),
        }
    }
    (reconciles, rest)
}

/// Adds `asked` to the waiting `reconcile` messages and keeps, for each agent, only the latest one
/// whose connection is in `current` (the hub's current connections, read after the messages were):
/// only the current connection's counts, so what waits is bounded by the connected agents whatever
/// an agent sends.
fn keep_reconciles(
    waiting: &mut Vec<Reconcile>,
    asked: Vec<Reconcile>,
    current: &[(AgentId, ConnectionId)],
) {
    let is_current = |r: &Reconcile| current.contains(&(r.agent.clone(), r.connection));
    // A message of a replaced connection is dropped before it can displace the current one's,
    // which it may follow in the inbox.
    for next in asked.into_iter().filter(is_current) {
        waiting.retain(|r| r.agent != next.agent);
        waiting.push(next);
    }
    waiting.retain(is_current);
}

/// Applies the waiting `reconcile` messages in order, one transaction each (ADR-520 item 4). One
/// whose connection is no longer the agent's current one, or whose connection's start is not known,
/// ends nothing and is dropped. The first failure ends the call with `false` and keeps that message
/// and the ones after it.
async fn apply_reconciles(
    hub: &Hub,
    pool: &PgPool,
    inbox: &mut mpsc::Receiver<Inbound>,
    held: &mut Vec<Inbound>,
    kept: usize,
    reconciles: &mut Vec<Reconcile>,
    gate: &Gate,
) -> bool {
    let mut waiting = std::mem::take(reconciles).into_iter();
    while let Some(next) = waiting.next() {
        let Some(since) = hub.connected_since(&next.agent, next.connection) else {
            tracing::debug!(
                agent_id = %next.agent.0, connection = %next.connection,
                "a reconcile ends nothing: its connection is gone, or its start is not known"
            );
            continue;
        };
        let ended = draining(
            inbox,
            held,
            kept,
            reconcile::end_not_held(pool, &next.agent, since, &next.held),
        )
        .await;
        match ended {
            Ok(ended) => {
                // Its cancel requests go again, now that the server knows what it holds.
                hub.wake_cancels_reconciled(&next.agent);
                for (job_id, state) in &ended {
                    tracing::warn!(
                        agent_id = %next.agent.0, job_id, state,
                        "the agent no longer holds a job delivered to it; the server ended the job"
                    );
                }
            }
            Err(error) => {
                warn(
                    gate,
                    &error,
                    "the delivery queue could not apply a reconcile",
                );
                reconciles.push(next);
                reconciles.extend(waiting);
                return false;
            }
        }
    }
    true
}

/// An agent's events, in the order they were read.
type Groups = Vec<(AgentId, Vec<Event>)>;

/// Groups `events` by agent, in the order each agent first appears; an agent's own order is kept.
fn by_agent(events: Vec<Event>) -> Groups {
    let mut groups: Groups = Vec::new();
    for event in events {
        match groups.iter_mut().find(|(agent, _)| *agent == event.agent) {
            Some((_, batch)) => batch.push(event),
            None => groups.push((event.agent.clone(), vec![event])),
        }
    }
    groups
}

/// Splits `events` into the agents this round stores (at most [`EVENT_AGENTS_PER_ROUND`], the
/// first to appear) and the agents left for a later round.
fn this_round(events: Vec<Event>) -> (Groups, Groups) {
    let mut groups = by_agent(events);
    let later = groups.split_off(groups.len().min(EVENT_AGENTS_PER_ROUND));
    (groups, later)
}

/// What the queue tells agents and counts after a store committed.
fn answer(
    hub: &Hub,
    agent: &AgentId,
    stored: &Stored,
    counts: Option<&EventCounts>,
    gate: &Mutex<Option<std::time::Instant>>,
    unapplied_gate: &Mutex<Option<std::time::Instant>>,
) {
    // Counted before the agents are told, so that a test that sees an acknowledgement also sees
    // the counts of the store behind it.
    if let Some(counts) = counts {
        counts.stored.fetch_add(stored.stored, Ordering::Relaxed);
        counts
            .duplicates
            .fetch_add(stored.repeats, Ordering::Relaxed);
        counts.applied.fetch_add(stored.applied, Ordering::Relaxed);
    }
    for (connection, seq) in &stored.acks {
        hub.ack_events(agent, *connection, *seq);
    }
    for (connection, seq, cause) in &stored.closes {
        hub.close_connection(agent, *connection, CLOSE_CODE_PROTOCOL);
        match cause {
            Cause::Gap => tracing::debug!(
                agent_id = %agent.0, seq,
                "an event skipped a number; its connection is closed"
            ),
            // Never the text: it is vehicle data.
            Cause::Differs => {
                if may_log(gate, now(), LOG_EVERY) {
                    tracing::warn!(
                        agent_id = %agent.0, seq,
                        "a repeated event differs from the stored one; its connection is closed"
                    );
                }
            }
        }
    }
    if stored.ignored > 0 {
        tracing::debug!(agent_id = %agent.0, count = stored.ignored, "reports changed no job");
    }
    // A job reopened without its vehicle lock (ADR-520 item 6): rare, and each is worth a line.
    for (job_id, holder) in &stored.lock_conflicts {
        tracing::warn!(
            agent_id = %agent.0, job_id, lock_held_by = holder,
            "a report reopened a job the server had expired at its deadline; another job holds its vehicle lock"
        );
    }
    // One line per answer, with the count and the first report's names, never the frame's text.
    if let Some(first) = stored.unapplied.first()
        && may_log(unapplied_gate, now(), LOG_EVERY)
    {
        tracing::warn!(
            agent_id = %agent.0, job_id = first.job_id.as_deref().unwrap_or("-"), seq = first.seq,
            current = first.current, reported = first.reported, count = stored.unapplied.len(),
            "stored job reports were not applied to their jobs (the first one is named)"
        );
    }
}

/// A log gate: when its last line was written.
type Gate = Mutex<Option<std::time::Instant>>;

/// What a round of [`store_events`] needs besides the inbox and the events.
struct Round<'a> {
    /// The log gates of the store failures, of the connections closed and of the reports not
    /// applied.
    gates: (&'a Gate, &'a Gate, &'a Gate),
    counts: Option<&'a EventCounts>,
    stopping: &'a watch::Receiver<bool>,
    /// The connections the queue closed with 1002 and that are still in the hub's snapshot: their
    /// later events are dropped, in this round and in the next ones.
    ended: &'a mut HashSet<(AgentId, ConnectionId)>,
}

/// Stores the events of up to [`EVENT_AGENTS_PER_ROUND`] agents, one transaction each, answering
/// each agent after its commit. The first failure ends the round and returns `false`, as does the
/// stop, which is checked between agents; the events of the failed agent stay in `events` behind
/// those of the agents not yet tried, so that an agent whose store keeps failing does not keep the
/// others from being stored. The events of a connection in `ended` are dropped first.
async fn store_events(
    hub: &Hub,
    pool: &PgPool,
    inbox: &mut mpsc::Receiver<Inbound>,
    held: &mut Vec<Inbound>,
    events: &mut Vec<Event>,
    round: Round<'_>,
) -> bool {
    events.retain(|e| !round.ended.contains(&(e.agent.clone(), e.connection)));
    let total = events.len();
    let (groups, later) = this_round(std::mem::take(events));
    let mut groups = groups.into_iter();
    while let Some((agent, batch)) = groups.next() {
        if *round.stopping.borrow() {
            let rest = std::iter::once((agent, batch)).chain(groups).chain(later);
            events.extend(rest.flat_map(|(_, batch)| batch));
            return false;
        }
        let stored = draining(
            inbox,
            held,
            total,
            agent_events::store(pool, &agent, &batch),
        )
        .await;
        match stored {
            Ok(stored) => {
                answer(
                    hub,
                    &agent,
                    &stored,
                    round.counts,
                    round.gates.1,
                    round.gates.2,
                );
                for (connection, _, _) in &stored.closes {
                    round.ended.insert((agent.clone(), *connection));
                }
            }
            Err(error) => {
                warn(
                    round.gates.0,
                    &error,
                    "the delivery queue could not store events",
                );
                let untried = groups.chain(later);
                events.extend(untried.flat_map(|(_, batch)| batch));
                events.extend(batch);
                return false;
            }
        }
    }
    events.extend(later.into_iter().flat_map(|(_, batch)| batch));
    true
}

/// Runs the queue until the stop, with the receiver of the hub's inbox. The `logUploadAnswer`
/// messages go to `answers`, when there is one.
pub(crate) async fn run(
    hub: Hub,
    pool: PgPool,
    mut inbox: mpsc::Receiver<Inbound>,
    mut stopping: watch::Receiver<bool>,
    settings: Settings,
    answers: Option<mpsc::Sender<Answer>>,
) {
    let mut ticks = interval_at(Instant::now() + settings.period, settings.period);
    // A tick missed because the task was slow gives one pass, not a burst.
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let gate = Mutex::new(None);
    let event_gate = Mutex::new(None);
    let unapplied_gate = Mutex::new(None);
    let answer_gate = Mutex::new(None);
    let mut queue = Queue::default();
    // The messages read while the database was waited for, and what has not been written yet.
    let mut held: Vec<Inbound> = Vec::new();
    let mut carry = Step::default();
    // The numbered events read and not yet stored (kept when a store fails).
    let mut events: Vec<Event> = Vec::new();
    // The last write of answers failed: it is retried on the tick, not on every message.
    let mut write_failed = false;
    // The last store of events failed: the same, kept apart so that it does not delay the answers.
    let mut store_failed = false;
    // The `reconcile` messages not yet applied, and whether the last attempt failed.
    let mut reconciles: Vec<Reconcile> = Vec::new();
    let mut reconcile_failed = false;
    // The connections closed with 1002 for a bad event, while the hub still shows them.
    let mut ended: HashSet<(AgentId, ConnectionId)> = HashSet::new();
    let mut marks: Vec<(String, i32, String)> = Vec::new();
    // The reports stored on the agents' rows, and the held jobs logged, by connection.
    let mut stored_reports: HashMap<AgentId, Arc<CapabilitiesReport>> = HashMap::new();
    let mut logged_held: HashSet<(String, ConnectionId)> = HashSet::new();
    let counts = settings.events.clone();
    loop {
        let due = tokio::select! {
            biased;
            () = stopped(&mut stopping) => return,
            _ = ticks.tick() => true,
            first = inbox.recv(), if held.len() + events.len() < HELD_LIMIT => match first {
                Some(first) => {
                    held.push(first);
                    false
                }
                None => return,
            },
        };
        // The connections first, then the inbox: an answer read before its connection left is
        // in the inbox (or already held) by then, so it is applied before the release. What is
        // buffered while a write waits is applied at once, without waiting for the next tick.
        // The answers are written before the events are stored.
        for _ in 0..APPLY_ROUNDS {
            let snapshot = hub.connected();
            ended.retain(|key| snapshot.contains(key));
            while held.len() + events.len() < HELD_LIMIT
                && let Ok(item) = inbox.try_recv()
            {
                held.push(item);
            }
            let (numbered, others) = split_events(std::mem::take(&mut held));
            let others = forward_log_answers(answers.as_ref(), &answer_gate, others);
            let (asked, others) = split_reconciles(others);
            // The hub as it is now, after the inbox was read: a message always comes from a
            // connection that registered before it was read, so a connection that registered after
            // `snapshot` was taken is current here, and its only reconcile is kept.
            if !asked.is_empty() || !reconciles.is_empty() {
                keep_reconciles(&mut reconciles, asked, &hub.connected());
            }
            if let Some(counts) = &counts {
                counts
                    .seen
                    .fetch_add(numbered.len() as u64, Ordering::Relaxed);
            }
            events.extend(numbered);
            carry.append(queue.step(&snapshot, others, now(), settings.lease));
            if carry.is_empty() && events.is_empty() && reconciles.is_empty() {
                break;
            }
            let mut attempted = false;
            // A write that fails keeps the step, and the next tick writes it again.
            if !carry.is_empty() && (!write_failed || due) {
                attempted = true;
                let kept = events.len();
                match draining(&mut inbox, &mut held, kept, write(&pool, &carry)).await {
                    Ok(()) => {
                        carry = Step::default();
                        write_failed = false;
                    }
                    Err(error) => {
                        write_failed = true;
                        warn(&gate, &error, "the delivery queue could not record answers");
                        break;
                    }
                }
            }
            if !events.is_empty() && (!store_failed || due) {
                attempted = true;
                let round = Round {
                    gates: (&gate, &event_gate, &unapplied_gate),
                    counts: counts.as_deref(),
                    stopping: &stopping,
                    ended: &mut ended,
                };
                let stored = store_events(&hub, &pool, &mut inbox, &mut held, &mut events, round);
                if !stored.await {
                    store_failed = true;
                    break;
                }
                store_failed = false;
            }
            // After the events, so that the reports of the iteration are in before the jobs are
            // judged (the agent's order already ensures those that explain a missing job are).
            if !reconciles.is_empty() && (!reconcile_failed || due) {
                attempted = true;
                let kept = events.len();
                let applied = apply_reconciles(
                    &hub,
                    &pool,
                    &mut inbox,
                    &mut held,
                    kept,
                    &mut reconciles,
                    &gate,
                );
                if !applied.await {
                    reconcile_failed = true;
                    break;
                }
                reconcile_failed = false;
            }
            if !attempted {
                break;
            }
            if held.is_empty() && events.is_empty() {
                break;
            }
        }
        if !due {
            continue;
        }
        // The reports as they are now: a connection that is gone has none, a new one none yet.
        let reports = hub.reports();
        let stored = tokio::select! {
            () = stopped(&mut stopping) => return,
            stored = draining(&mut inbox, &mut held, events.len(), store_reports(&pool, &reports, &mut stored_reports)) => stored,
        };
        if let Err(error) = stored {
            warn(
                &gate,
                &error,
                "the delivery queue could not store a capabilities report",
            );
        }
        let skip: Vec<String> = queue.in_flight().into_iter().chain(carry.ids()).collect();
        // A held job logged on its agent's current connection is not looked at again, so the
        // bounded scan reaches the held jobs behind it.
        logged_held.retain(|(_, connection)| reports.iter().any(|(_, c, _)| c == connection));
        let held_skip: Vec<String> = skip
            .iter()
            .cloned()
            .chain(logged_held.iter().map(|(job, _)| job.clone()))
            .collect();
        let read = tokio::select! {
            () = stopped(&mut stopping) => return,
            read = draining(&mut inbox, &mut held, events.len(), read(&pool, &reports, skip, held_skip, settings.lease)) => read,
        };
        match read {
            Ok((tx, taken, held_back)) => {
                log_held(&held_back, &reports, &mut logged_held);
                // From here the pass is not cancelled: a frame that is queued gets its mark.
                let dispatched = dispatch(&hub, taken, || *stopping.borrow());
                queue.register(&dispatched.sent, now());
                marks.clear();
                let marked = draining(
                    &mut inbox,
                    &mut held,
                    events.len(),
                    mark(tx, &dispatched, &mut marks),
                )
                .await;
                match marked {
                    Ok(()) => {
                        queue.set_marks(&marks, true);
                        if let Some(passes) = &settings.passes {
                            passes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(error) => {
                        // The commit may have happened though it failed: keep both tokens.
                        queue.set_marks(&marks, false);
                        warn(
                            &gate,
                            &error,
                            "the delivery queue could not mark deliveries",
                        );
                    }
                }
            }
            Err(error) => warn(&gate, &error, "the delivery pass failed; nothing was sent"),
        }
    }
}

fn warn(gate: &Mutex<Option<std::time::Instant>>, error: &sqlx::Error, what: &str) {
    if may_log(gate, now(), LOG_EVERY) {
        let why = failure(error);
        tracing::warn!(?why, "{what}");
    }
}

/// What the connected agents' capabilities reports allow (ADR-521 item 6), as the parameters of
/// [`TAKE_SQL`] and [`HELD_SQL`]: the agents, and the pairs of the loadable VCIs and of the IR
/// schema versions.
#[derive(Debug, Default, PartialEq, Eq)]
struct Allowed {
    agents: Vec<String>,
    vci_agents: Vec<String>,
    vcis: Vec<String>,
    version_agents: Vec<String>,
    versions: Vec<i32>,
}

impl Allowed {
    fn of(reports: &[(AgentId, ConnectionId, Arc<CapabilitiesReport>)]) -> Allowed {
        let mut out = Allowed::default();
        for (agent, _, report) in reports {
            out.agents.push(agent.0.clone());
            for vci in report.vcis.iter().filter(|vci| vci.loadable) {
                out.vci_agents.push(agent.0.clone());
                out.vcis.push(vci.vci_id.clone());
            }
            // A version past `int4` matches no stored document.
            for version in &report.ir_schema_versions {
                if let Ok(version) = i32::try_from(*version) {
                    out.version_agents.push(agent.0.clone());
                    out.versions.push(version);
                }
            }
        }
        out
    }
}

/// A job a report holds back (ADR-521 item 6): its ID, its agent, and whether the report lists
/// its VCI as loadable (if it does, an IR schema version is missing).
type HeldRow = (String, String, bool);

/// The first half of a pass: ends the jobs of a retired key and takes the rows that the connected
/// agents' reports allow, each with the connection whose report allowed it, and reads the jobs
/// those reports hold back. The transaction stays open, holding the locks.
async fn read(
    pool: &PgPool,
    reports: &[(AgentId, ConnectionId, Arc<CapabilitiesReport>)],
    skip: Vec<String>,
    held_skip: Vec<String>,
    lease: Duration,
) -> Result<
    (
        sqlx::Transaction<'static, sqlx::Postgres>,
        Vec<Taken>,
        Vec<HeldRow>,
    ),
    sqlx::Error,
> {
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    let (ended,): (i64,) = sqlx::query_as(SWEEP_SQL)
        .bind(lease.as_secs_f64())
        .fetch_one(&mut *tx)
        .await?;
    if ended > 0 {
        tracing::info!(jobs = ended, "jobs signed by a retired key were ended");
    }
    if reports.is_empty() {
        return Ok((tx, Vec::new(), Vec::new()));
    }
    let allowed = Allowed::of(reports);
    let rows: Vec<TakenRow> = sqlx::query_as(TAKE_SQL)
        .bind(&allowed.agents)
        .bind(lease.as_secs_f64())
        .bind(&skip)
        .bind(PER_AGENT_LIMIT)
        .bind(PASS_LIMIT)
        .bind(&allowed.vci_agents)
        .bind(&allowed.vcis)
        .bind(&allowed.version_agents)
        .bind(&allowed.versions)
        .fetch_all(&mut *tx)
        .await?;
    let held: Vec<HeldRow> = sqlx::query_as(HELD_SQL)
        .bind(&allowed.agents)
        .bind(lease.as_secs_f64())
        .bind(&held_skip)
        .bind(PASS_LIMIT)
        .bind(PASS_LIMIT)
        .bind(&allowed.vci_agents)
        .bind(&allowed.vcis)
        .bind(&allowed.version_agents)
        .bind(&allowed.versions)
        .fetch_all(&mut *tx)
        .await?;
    let report_of = |agent: &str| {
        reports
            .iter()
            .find(|(id, _, _)| id.0 == agent)
            .map(|(_, connection, report)| (*connection, Arc::clone(report)))
    };
    let taken = rows
        .into_iter()
        .filter_map(|(tenant, id, agent, signed_job, attempts, prior_mark)| {
            let (connection, report) = report_of(&agent)?;
            Some(Taken {
                connection,
                report,
                tenant,
                id,
                agent: AgentId(agent),
                signed_job,
                attempts,
                prior_mark,
            })
        })
        .collect();
    Ok((tx, taken, held))
}

/// Logs each job a report holds back once per job and connection (ADR-521 Consequences); the run
/// loop forgets the jobs of connections that are no longer current.
fn log_held(
    held: &[HeldRow],
    reports: &[(AgentId, ConnectionId, Arc<CapabilitiesReport>)],
    logged: &mut HashSet<(String, ConnectionId)>,
) {
    for (job_id, agent, vci_listed) in held {
        let Some((_, connection, _)) = reports.iter().find(|(id, _, _)| id.0 == *agent) else {
            continue;
        };
        if logged.insert((job_id.clone(), *connection)) {
            let why = if *vci_listed {
                "the agent's capabilities report lacks an IR schema version the job needs"
            } else {
                "the agent's capabilities report does not list the job's VCI as loadable"
            };
            tracing::info!(agent_id = %agent, job_id, connection = %connection, why, "a job is held, not delivered");
        }
    }
}

/// Stores the latest report of each agent whose current report has not been stored yet (ADR-521
/// item 5): `stored` holds the reports written, and keeps only the agents in `reports`. A write
/// that fails is tried again on the next pass.
async fn store_reports(
    pool: &PgPool,
    reports: &[(AgentId, ConnectionId, Arc<CapabilitiesReport>)],
    stored: &mut HashMap<AgentId, Arc<CapabilitiesReport>>,
) -> Result<(), sqlx::Error> {
    stored.retain(|agent, _| reports.iter().any(|(id, _, _)| id == agent));
    let fresh: Vec<_> = reports
        .iter()
        .filter(|(agent, _, report)| {
            !stored
                .get(agent)
                .is_some_and(|known| Arc::ptr_eq(known, report))
        })
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    // One transaction under the lock and statement timeouts, so that a row another session
    // holds fails the write instead of stalling the queue; nothing is recorded as stored unless
    // it commits.
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    for (agent, _, report) in &fresh {
        let json = serde_json::to_value(&**report).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        sqlx::query(
            "UPDATE agents SET capabilities = $2, capabilities_at = now(), agent_version = $3 \
             WHERE id = $1::uuid",
        )
        .bind(&agent.0)
        .bind(json)
        .bind(&report.agent_version)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for (agent, _, report) in fresh {
        stored.insert(agent.clone(), Arc::clone(report));
    }
    Ok(())
}

/// The second half of a pass: marks what was queued, ends what could not be, commits. The marks
/// the database gave are added to `marks` as they come; the caller keeps them whether or not the
/// commit succeeded, and records which.
async fn mark(
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    dispatched: &Dispatched,
    marks: &mut Vec<(String, i32, String)>,
) -> Result<(), sqlx::Error> {
    for (job, _) in &dispatched.sent {
        let stamp: Option<(String,)> = sqlx::query_as(MARK_SQL)
            .bind(&job.tenant)
            .bind(&job.id)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some((stamp,)) = stamp {
            marks.push((job.id.clone(), job.attempts + 1, stamp));
        }
    }
    for job in &dispatched.too_large {
        tracing::warn!(job_id = %job.id, "a job's instruction is over the frame limit; the job is ended");
        sqlx::query(TOO_LARGE_SQL)
            .bind(&job.tenant)
            .bind(&job.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Writes the answers and releases of one iteration in one transaction. Each statement is
/// conditional on the job and on the marks of the delivery it is about, so an answer for a job that
/// is finished or delivered, or that another delivery has marked since, writes nothing.
async fn write(pool: &PgPool, step: &Step) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    statement_timeouts(&mut tx).await?;
    let conn: &mut PgConnection = &mut tx;
    for flight in &step.delivered {
        sqlx::query(DELIVERED_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(flight.attempts)
            .bind(&flight.prior)
            .bind(&flight.returned)
            .bind(!flight.committed)
            .execute(&mut *conn)
            .await?;
    }
    for (flight, reason) in &step.rejected {
        sqlx::query(REJECTED_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(reason)
            .bind(flight.attempts)
            .bind(&flight.prior)
            .bind(&flight.returned)
            .bind(!flight.committed)
            .execute(&mut *conn)
            .await?;
    }
    for flight in &step.released {
        sqlx::query(RELEASE_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(flight.attempts)
            .bind(&flight.prior)
            .bind(&flight.returned)
            .bind(!flight.committed)
            .execute(&mut *conn)
            .await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use shared_proto::{
        AgentEventKind, AgentEventMessage, InstructionRejectReason, JobId, LogUploadOutcome,
    };

    use super::*;
    use crate::hub::Registration;

    fn agent(name: &str) -> AgentId {
        AgentId(name.to_owned())
    }

    fn job(agent_name: &str, n: usize) -> Taken {
        Taken {
            tenant: "t".to_owned(),
            id: format!("job-{agent_name}-{n}"),
            agent: agent(agent_name),
            connection: ConnectionId::NONE,
            report: report(),
            signed_job: vec![n.to_le_bytes()[0]; 4],
            attempts: 0,
            prior_mark: None,
        }
    }

    /// A capabilities report; its content does not matter to [`dispatch`], only its identity.
    fn report() -> Arc<CapabilitiesReport> {
        Arc::new(
            serde_json::from_value(serde_json::json!({
                "agentVersion": "0.0.0-test",
                "protocolVersion": 1,
                "platform": {"os": "linux", "nativeArch": "x86_64", "emulated": false, "mode": "user"},
                "workers": [],
                "vcis": [],
                "irSchemaVersions": [],
            }))
            .unwrap(),
        )
    }

    /// [`dispatch`] with each job on its agent's current connection and under a report that
    /// connection holds, as a take of that report gives it.
    fn send(hub: &Hub, mut taken: Vec<Taken>, stopped: impl Fn() -> bool) -> Dispatched {
        let connected = hub.connected();
        for (agent, connection) in &connected {
            hub.set_capabilities(agent, *connection, report());
        }
        let reports = hub.reports();
        for job in &mut taken {
            if let Some((_, connection, report)) =
                reports.iter().find(|(agent, _, _)| *agent == job.agent)
            {
                job.connection = *connection;
                job.report = Arc::clone(report);
            }
        }
        dispatch(hub, taken, stopped)
    }

    fn ids(sent: &[(Taken, Delivery)]) -> Vec<String> {
        sent.iter().map(|(job, _)| job.id.clone()).collect()
    }

    fn at() -> std::time::Instant {
        std::time::Instant::now()
    }

    const LEASE: Duration = Duration::from_secs(90);

    fn inbound(agent: &AgentId, connection: ConnectionId, message: AgentMessage) -> Inbound {
        Inbound {
            agent: agent.clone(),
            connection,
            message,
            text: None,
        }
    }

    fn log_answer(agent: &AgentId, connection: ConnectionId, outcome: LogUploadOutcome) -> Inbound {
        inbound(
            agent,
            connection,
            AgentMessage::LogUploadAnswer {
                job_id: JobId("0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f".to_owned()),
                generation: 2,
                outcome,
            },
        )
    }

    #[test]
    fn log_answers_go_to_the_task_with_their_sender_and_a_full_channel_drops_them() {
        let hub = Hub::new();
        let a = AgentId("a".to_owned());
        let connection = hub.register(&a).unwrap().id;
        let gate = Mutex::new(None);
        let (sender, mut receiver) = mpsc::channel(2);
        let heartbeat = inbound(&a, connection, AgentMessage::Heartbeat);
        let rest = forward_log_answers(
            Some(&sender),
            &gate,
            vec![
                log_answer(&a, connection, LogUploadOutcome::Queued),
                heartbeat,
                log_answer(&a, connection, LogUploadOutcome::Busy),
                log_answer(&a, connection, LogUploadOutcome::NoLog),
            ],
        );
        assert_eq!(rest.len(), 1, "only the other message is left");
        assert!(matches!(rest[0].message, AgentMessage::Heartbeat));
        let first = receiver.try_recv().unwrap();
        assert_eq!(first.agent, a);
        assert_eq!(first.outcome, LogUploadOutcome::Queued);
        assert_eq!(first.generation, 2);
        assert_eq!(receiver.try_recv().unwrap().outcome, LogUploadOutcome::Busy);
        assert!(
            receiver.try_recv().is_err(),
            "the answer past the bound is dropped, not waited for"
        );
        // With no task the answers stay with the rest, for the step to drop.
        let kept = forward_log_answers(
            None,
            &gate,
            vec![log_answer(&a, connection, LogUploadOutcome::Queued)],
        );
        assert_eq!(kept.len(), 1);
    }

    fn ack(agent: &AgentId, d: &Delivery) -> Inbound {
        inbound(
            agent,
            d.connection,
            AgentMessage::CommandAck {
                command_id: d.command_id.clone(),
            },
        )
    }

    /// One job queued for `a` on its connection; the flight is registered.
    fn one_flight(hub: &Hub, queue: &mut Queue, a: &AgentId) -> (Registration, Delivery) {
        let reg = hub.register(a).unwrap();
        let out = send(hub, vec![job(&a.0, 1)], || false);
        queue.register(&out.sent, at());
        let delivery = out.sent[0].1.clone();
        (reg, delivery)
    }

    // Case 3
    #[test]
    fn a_job_for_an_agent_that_is_not_connected_or_is_closing_is_neither_marked_nor_remembered() {
        let hub = Hub::new();
        let mut queue = Queue::default();
        let out = send(&hub, vec![job("a", 1)], || false);
        assert!(out.sent.is_empty() && out.too_large.is_empty());
        let _reg = hub.register(&agent("b")).unwrap();
        assert!(hub.close_agent(&agent("b"), 4002));
        let out = send(&hub, vec![job("b", 1)], || false);
        assert!(out.sent.is_empty() && out.too_large.is_empty());
        queue.register(&out.sent, at());
        assert!(queue.in_flight().is_empty());
        // The stop has begun: no connection takes a frame.
        let _reg = hub.register(&agent("c")).unwrap();
        let _tasks = hub.begin_stop();
        assert!(send(&hub, vec![job("c", 1)], || false).sent.is_empty());
    }

    // Case 4
    #[test]
    fn a_full_queue_leaves_that_job_and_the_agents_later_ones_for_a_later_pass_in_order() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let mut reg_a = hub.register(&a).unwrap();
        let _reg_b = hub.register(&b).unwrap();
        let mut taken: Vec<Taken> = (0..OUTBOUND_CAPACITY + 3).map(|n| job("a", n)).collect();
        taken.push(job("b", 0));
        let out = send(&hub, taken, || false);
        let sent = ids(&out.sent);
        assert_eq!(sent.len(), OUTBOUND_CAPACITY + 1);
        assert_eq!(
            sent[OUTBOUND_CAPACITY], "job-b-0",
            "the other agent is served"
        );
        assert!(!sent.contains(&format!("job-a-{OUTBOUND_CAPACITY}")));
        // The agent's queue drains; the rest goes in created order.
        while reg_a.outbound.try_recv().is_ok() {}
        let later: Vec<Taken> = (OUTBOUND_CAPACITY..OUTBOUND_CAPACITY + 3)
            .map(|n| job("a", n))
            .collect();
        let out = send(&hub, later, || false);
        assert_eq!(
            ids(&out.sent),
            [16, 17, 18].map(|n| format!("job-a-{n}")).to_vec()
        );
    }

    // Case 5
    #[test]
    fn a_frame_over_the_limit_is_ended_not_retried_and_does_not_block_the_agent() {
        let hub = Hub::new();
        let a = agent("a");
        let _reg = hub.register(&a).unwrap();
        let mut big = job("a", 0);
        big.signed_job = vec![0; shared_proto::MAX_CONTROL_MESSAGE_LEN];
        let out = send(&hub, vec![big, job("a", 1)], || false);
        assert_eq!(out.too_large.len(), 1);
        assert_eq!(out.too_large[0].id, "job-a-0");
        assert_eq!(ids(&out.sent), ["job-a-1"]);
    }

    // ADR-521 item 6: a job goes only on the connection whose report allowed it.
    #[test]
    fn a_job_allowed_by_a_replaced_connection_is_not_sent_on_its_successor() {
        let hub = Hub::new();
        let a = agent("a");
        let _first = hub.register(&a).unwrap();
        let mut taken = job("a", 0);
        taken.connection = hub.connected()[0].1;
        assert!(hub.set_capabilities(&a, taken.connection, Arc::clone(&taken.report)));
        let mut second = hub.register(&a).unwrap();
        assert!(hub.set_capabilities(&a, second.id, Arc::clone(&taken.report)));
        let out = dispatch(&hub, vec![taken], || false);
        assert!(out.sent.is_empty() && out.too_large.is_empty());
        assert!(second.outbound.try_recv().is_err(), "nothing was queued");
    }

    // A new report on the same connection, read after the take, holds the job until the next pass
    #[test]
    fn a_job_allowed_by_a_superseded_report_is_not_sent() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        let mut taken = job("a", 0);
        taken.connection = reg.id;
        assert!(hub.set_capabilities(&a, reg.id, Arc::clone(&taken.report)));
        assert!(hub.set_capabilities(&a, reg.id, report()));
        let out = dispatch(&hub, vec![taken], || false);
        assert!(out.sent.is_empty() && out.too_large.is_empty());
        assert!(reg.outbound.try_recv().is_err(), "nothing was queued");
        // Under the latest report it goes.
        let out = send(&hub, vec![job("a", 0)], || false);
        assert_eq!(ids(&out.sent), ["job-a-0"]);
    }

    // The stop is asked before each send (20b's pure half)
    #[test]
    fn a_stop_between_two_sends_leaves_the_second_job_alone() {
        let hub = Hub::new();
        let _reg = hub.register(&agent("a")).unwrap();
        let asked = std::cell::Cell::new(0);
        let out = send(&hub, vec![job("a", 0), job("a", 1)], || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        });
        assert_eq!(ids(&out.sent), ["job-a-0"]);
    }

    // Case 8
    #[test]
    fn a_flight_stays_when_the_commit_failed_and_its_answer_still_settles_the_attempt() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        // The mark's commit failed: nothing is written, but the job is not taken again here.
        assert_eq!(queue.in_flight(), ["job-a-1"]);
        let snapshot = hub.connected();
        let step = queue.step(&snapshot, vec![ack(&a, &delivery)], at(), LEASE);
        assert_eq!(step.delivered.len(), 1);
        assert_eq!(step.delivered[0].attempts, 1);
        assert!(step.released.is_empty() && step.rejected.is_empty());
        assert!(queue.in_flight().is_empty());
    }

    // Case 12
    #[test]
    fn an_answer_read_before_the_connection_left_is_applied_and_nothing_is_released() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (reg, delivery) = one_flight(&hub, &mut queue, &a);
        // The snapshot still has the connection, the ack is in the inbox, and the connection
        // leaves before the next iteration's snapshot.
        let snapshot = hub.connected();
        let step = queue.step(&snapshot, vec![ack(&a, &delivery)], at(), LEASE);
        assert_eq!(step.delivered.len(), 1);
        assert!(hub.leave(&a, reg.id));
        let step = queue.step(&hub.connected(), vec![], at(), LEASE);
        assert!(
            step.is_empty(),
            "the flight was settled before the departure"
        );
    }

    #[test]
    fn an_answer_read_after_the_snapshot_by_a_replaced_connection_costs_one_duplicate() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_old, delivery) = one_flight(&hub, &mut queue, &a);
        // The replacement registers; the iteration's snapshot has it, not the old connection.
        let new = hub.register(&a).unwrap();
        let snapshot = hub.connected();
        let step = queue.step(&snapshot, vec![], at(), LEASE);
        assert_eq!(step.released.len(), 1, "the unsettled delivery is released");
        // The old connection's ack arrives after that and matches nothing.
        let step = queue.step(&snapshot, vec![ack(&a, &delivery)], at(), LEASE);
        assert!(step.is_empty());
        assert_ne!(delivery.connection, new.id);
    }

    // Case 13
    #[test]
    fn an_unknown_repeated_or_foreign_answer_is_ignored() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let mut queue = Queue::default();
        let (_reg_a, delivery) = one_flight(&hub, &mut queue, &a);
        let _reg_b = hub.register(&b).unwrap();
        let snapshot = hub.connected();
        let unknown = inbound(
            &a,
            delivery.connection,
            AgentMessage::CommandAck {
                command_id: "c-999".to_owned(),
            },
        );
        let foreign = ack(&b, &delivery);
        let step = queue.step(&snapshot, vec![unknown, foreign], at(), LEASE);
        assert!(step.is_empty());
        assert_eq!(queue.in_flight().len(), 1, "the flight is untouched");
        let step = queue.step(
            &snapshot,
            vec![ack(&a, &delivery), ack(&a, &delivery)],
            at(),
            LEASE,
        );
        assert_eq!(step.delivered.len(), 1, "the repeat settles nothing");
    }

    #[test]
    fn a_rejection_settles_with_the_agents_reason_and_an_old_flight_is_forgotten_unreleased() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        let snapshot = hub.connected();
        let rejected = inbound(
            &a,
            delivery.connection,
            AgentMessage::CommandRejected {
                command_id: delivery.command_id,
                reason: InstructionRejectReason::BadSignature,
            },
        );
        let step = queue.step(&snapshot, vec![rejected], at(), LEASE);
        assert_eq!(step.rejected.len(), 1);
        assert_eq!(step.rejected[0].1, "badSignature");
        // A flight past the lease is forgotten without a release (its mark expires on its own).
        let (_reg2, _) = one_flight(&hub, &mut queue, &agent("c"));
        let later = at() + LEASE;
        let step = queue.step(&hub.connected(), vec![], later, LEASE);
        assert!(step.is_empty());
        assert!(queue.in_flight().is_empty());
    }

    // The inbox is read while the database is waited for
    #[tokio::test]
    async fn the_inbox_is_read_while_the_database_is_waited_for_and_what_came_is_kept() {
        let (sender, mut inbox) = mpsc::channel::<Inbound>(8);
        let (release, wait) = tokio::sync::oneshot::channel::<u32>();
        let a = agent("a");
        let connection = Hub::new().register(&a).unwrap().id;
        let producer = tokio::spawn(async move {
            // More than the inbox holds: a send finishes only if the consumer reads.
            for n in 0..40 {
                let message = inbound(
                    &a,
                    connection,
                    AgentMessage::CommandAck {
                        command_id: format!("c-{n}"),
                    },
                );
                sender.send(message).await.unwrap();
            }
            release.send(7).unwrap();
        });
        let mut held = Vec::new();
        // The stalled "database" ends only after the producer has sent all of its messages.
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            draining(&mut inbox, &mut held, 0, async { wait.await.unwrap() }),
        )
        .await
        .expect("the inbox is read while the work waits");
        producer.await.unwrap();
        assert_eq!(out, 7);
        // What is still in the inbox when the work ends is read by the next iteration.
        while let Ok(item) = inbox.try_recv() {
            held.push(item);
        }
        assert_eq!(held.len(), 40, "nothing is lost, and the order is kept");
        assert!(matches!(
            &held[39].message,
            AgentMessage::CommandAck { command_id } if command_id == "c-39"
        ));
    }

    #[tokio::test]
    async fn the_buffer_is_bounded_so_that_a_stalled_database_still_pushes_back() {
        let (sender, mut inbox) = mpsc::channel::<Inbound>(4);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let a = agent("a");
        let connection = Hub::new().register(&a).unwrap().id;
        let message = move || {
            inbound(
                &a,
                connection,
                AgentMessage::Reconcile { held_jobs: vec![] },
            )
        };
        let producer = tokio::spawn(async move {
            // The buffer takes HELD_LIMIT and the inbox 4 more; then a send finds it full.
            for _ in 0..HELD_LIMIT + 4 {
                sender.send(message()).await.unwrap();
            }
            tokio::task::yield_now().await;
            assert!(
                sender.try_send(message()).is_err(),
                "the inbox is full again"
            );
            release.send(()).unwrap();
        });
        let mut held = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            draining(&mut inbox, &mut held, 0, async { wait.await.unwrap() }),
        )
        .await
        .expect("the work ends once the producer releases it");
        producer.await.unwrap();
        assert_eq!(held.len(), HELD_LIMIT);
    }

    #[test]
    fn a_step_that_was_not_written_is_kept_and_its_jobs_stay_out_of_the_take() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        let mut carry = Step::default();
        carry.append(queue.step(&hub.connected(), vec![ack(&a, &delivery)], at(), LEASE));
        // The write failed: the flight is gone from the queue, the step still names the job.
        assert!(queue.in_flight().is_empty());
        assert_eq!(carry.ids().collect::<Vec<_>>(), ["job-a-1"]);
        carry.append(Step::default());
        assert_eq!(carry.delivered.len(), 1);
    }

    #[test]
    fn after_a_commit_only_the_mark_the_database_gave_is_kept_in_the_flight() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        queue.set_marks(&[("job-a-1".to_owned(), 1, "m".to_owned())], true);
        let step = queue.step(&hub.connected(), vec![ack(&a, &delivery)], at(), LEASE);
        let flight = &step.delivered[0];
        assert_eq!(flight.returned.as_deref(), Some("m"));
        assert!(flight.committed, "the prior mark no longer counts");
    }

    #[test]
    fn a_flight_whose_mark_commit_failed_keeps_both_tokens_and_each_answer_settles_it() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let _reg = hub.register(&a).unwrap();
        let mut taken = job("a", 1);
        taken.attempts = 2;
        taken.prior_mark = Some("p".to_owned());
        let out = send(&hub, vec![taken], || false);
        queue.register(&out.sent, at());
        let delivery = out.sent[0].1.clone();
        // The mark returned a token, and then the commit reported a failure.
        queue.set_marks(&[("job-a-1".to_owned(), 3, "m".to_owned())], false);
        let reject = inbound(
            &a,
            delivery.connection,
            AgentMessage::CommandRejected {
                command_id: delivery.command_id.clone(),
                reason: InstructionRejectReason::BadSignature,
            },
        );
        let kept = queue.flights.clone();
        let step = queue.step(&hub.connected(), vec![ack(&a, &delivery)], at(), LEASE);
        let flight = &step.delivered[0];
        assert_eq!(flight.attempts, 3);
        assert_eq!(flight.prior.as_deref(), Some("p"));
        assert_eq!(flight.returned.as_deref(), Some("m"));
        assert!(!flight.committed, "the prior mark still counts");
        // A rejection settles it with the same tokens.
        queue.flights = kept.clone();
        let step = queue.step(&hub.connected(), vec![reject], at(), LEASE);
        assert_eq!(step.rejected.len(), 1);
        assert_eq!(step.rejected[0].0, *flight);
        // So does the release when the connection leaves.
        queue.flights = kept;
        let step = queue.step(&[], vec![], at(), LEASE);
        assert_eq!(step.released.len(), 1);
        assert_eq!(step.released[0], *flight);
    }

    // Case 22, store case E20
    #[test]
    fn progress_and_reconciliations_are_dropped_and_settle_nothing() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        let event = AgentMessage::AgentEvent(AgentEventMessage {
            seq: None,
            occurred_at_agent: None,
            event: AgentEventKind::Progress {
                job_id: shared_proto::JobId("j".to_owned()),
                progress_permille: 1,
                phase: "run".to_owned(),
            },
        });
        let reconcile = AgentMessage::Reconcile { held_jobs: vec![] };
        let step = queue.step(
            &hub.connected(),
            vec![
                inbound(&a, delivery.connection, event),
                inbound(&a, delivery.connection, reconcile),
            ],
            at(),
            LEASE,
        );
        assert!(step.is_empty());
        assert_eq!(queue.in_flight().len(), 1);
    }

    fn numbered(agent: &AgentId, connection: ConnectionId, seq: u64) -> Inbound {
        Inbound {
            text: Some(format!("frame {seq}")),
            ..inbound(
                agent,
                connection,
                AgentMessage::AgentEvent(AgentEventMessage {
                    seq: Some(seq),
                    occurred_at_agent: None,
                    event: AgentEventKind::JobState {
                        job_id: shared_proto::JobId("j".to_owned()),
                        state: "running".to_owned(),
                        failure_code: None,
                        procedure_code: None,
                        detail: None,
                    },
                }),
            )
        }
    }

    // Store case E20
    #[test]
    fn numbered_events_are_split_out_in_order_and_everything_else_stays_in_order() {
        let hub = Hub::new();
        let a = agent("a");
        let connection = hub.register(&a).unwrap().id;
        let ack_of = |id: &str| {
            inbound(
                &a,
                connection,
                AgentMessage::CommandAck {
                    command_id: id.to_owned(),
                },
            )
        };
        let reconcile = inbound(
            &a,
            connection,
            AgentMessage::Reconcile { held_jobs: vec![] },
        );
        // A numbered event without its text cannot be stored: it stays, and the step drops it.
        let mut textless = numbered(&a, connection, 9);
        textless.text = None;
        let (events, rest) = split_events(vec![
            ack_of("c-1"),
            numbered(&a, connection, 1),
            reconcile,
            numbered(&a, connection, 2),
            textless,
            ack_of("c-2"),
        ]);
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(events[0].text, "frame 1");
        let kinds: Vec<&str> = rest
            .iter()
            .map(|m| match &m.message {
                AgentMessage::CommandAck { command_id } => command_id.as_str(),
                AgentMessage::Reconcile { .. } => "reconcile",
                AgentMessage::AgentEvent(_) => "event",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["c-1", "reconcile", "event", "c-2"]);
    }

    // ADR-520 item 4: a reconcile is split out of the answers, and only each agent's latest one
    // on its current connection waits to be applied.
    #[test]
    fn reconciles_are_split_out_and_only_each_agents_latest_on_its_current_connection_waits() {
        let hub = Hub::new();
        let (a, b, c) = (agent("a"), agent("b"), agent("c"));
        let old = hub.register(&a).unwrap().id;
        let current = hub.register(&a).unwrap().id;
        let of_b = hub.register(&b).unwrap().id;
        let gone = hub.register(&c).unwrap().id;
        assert!(hub.leave(&c, gone));
        let held = |name: &str| AgentMessage::Reconcile {
            held_jobs: vec![shared_proto::JobId(name.to_owned())],
        };
        let ack = inbound(
            &a,
            current,
            AgentMessage::CommandAck {
                command_id: "c-1".to_owned(),
            },
        );
        // The replaced connection's message comes after the current one's and does not displace it.
        let (asked, rest) = split_reconciles(vec![
            inbound(&a, current, held("first")),
            ack,
            inbound(&b, of_b, held("b")),
            inbound(&a, current, held("second")),
            inbound(&a, old, held("stale")),
            inbound(&c, gone, held("c")),
        ]);
        assert_eq!(rest.len(), 1);
        assert!(matches!(rest[0].message, AgentMessage::CommandAck { .. }));
        assert_eq!(asked.len(), 5);
        let mut waiting = vec![Reconcile {
            agent: a.clone(),
            connection: old,
            held: vec![],
        }];
        keep_reconciles(&mut waiting, asked, &hub.connected());
        let kept: Vec<(String, ConnectionId, String)> = waiting
            .iter()
            .map(|r| (r.agent.0.clone(), r.connection, r.held[0].0.clone()))
            .collect();
        assert_eq!(
            kept,
            [
                (b.0, of_b, "b".to_owned()),
                (a.0, current, "second".to_owned()),
            ]
        );
    }

    #[test]
    fn events_are_grouped_by_agent_in_first_appearance_order_and_each_agents_order_is_kept() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let (ca, cb) = (hub.register(&a).unwrap().id, hub.register(&b).unwrap().id);
        let (events, _) = split_events(vec![
            numbered(&b, cb, 1),
            numbered(&a, ca, 1),
            numbered(&b, cb, 2),
            numbered(&a, ca, 2),
            numbered(&b, cb, 3),
        ]);
        let groups = by_agent(events);
        let shown: Vec<(String, Vec<u64>)> = groups
            .iter()
            .map(|(agent, batch)| (agent.0.clone(), batch.iter().map(|e| e.seq).collect()))
            .collect();
        assert_eq!(
            shown,
            [
                ("b".to_owned(), vec![1, 2, 3]),
                ("a".to_owned(), vec![1, 2])
            ]
        );
    }

    // Store case E21 (the bound on the agents of a round)
    #[test]
    fn a_round_takes_the_first_sixty_four_agents_and_leaves_the_rest_in_order() {
        let hub = Hub::new();
        let all: Vec<AgentId> = (0..EVENT_AGENTS_PER_ROUND + 6)
            .map(|n| agent(&format!("a{n}")))
            .collect();
        let messages: Vec<Inbound> = all
            .iter()
            .map(|a| numbered(a, hub.register(a).unwrap().id, 1))
            .collect();
        let (events, _) = split_events(messages);
        let (now, later) = this_round(events);
        assert_eq!(now.len(), EVENT_AGENTS_PER_ROUND);
        assert_eq!(later.len(), 6);
        assert_eq!(now[0].0, all[0]);
        assert_eq!(later[0].0, all[EVENT_AGENTS_PER_ROUND]);
        let (few, none) = this_round(vec![]);
        assert!(few.is_empty() && none.is_empty());
    }

    // Store case E21
    #[tokio::test]
    async fn events_kept_for_a_retry_count_against_the_bound_so_the_inbox_is_not_read_past_it() {
        let (sender, mut inbox) = mpsc::channel::<Inbound>(8);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let a = agent("a");
        let connection = Hub::new().register(&a).unwrap().id;
        let producer = {
            let a = a.clone();
            tokio::spawn(async move {
                // The bound leaves room for 5 more; the inbox takes 8 and then a send finds it full.
                for seq in 0..5 + 8 {
                    sender
                        .send(numbered(&a, connection, seq + 1))
                        .await
                        .unwrap();
                }
                tokio::task::yield_now().await;
                assert!(sender.try_send(numbered(&a, connection, 99)).is_err());
                release.send(()).unwrap();
            })
        };
        let mut held = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            draining(&mut inbox, &mut held, HELD_LIMIT - 5, async {
                wait.await.unwrap()
            }),
        )
        .await
        .expect("the work ends once the producer releases it");
        producer.await.unwrap();
        assert_eq!(held.len(), 5, "the kept events took the rest of the bound");
    }

    // Store case E9 (the failing round's half: nothing is answered, every event is kept)
    #[tokio::test]
    async fn a_failed_store_keeps_every_event_in_order_and_answers_nothing() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let mut reg_a = hub.register(&a).unwrap();
        let (ca, cb) = (reg_a.id, hub.register(&b).unwrap().id);
        let (events, _) = split_events(vec![
            numbered(&a, ca, 1),
            numbered(&b, cb, 1),
            numbered(&a, ca, 2),
        ]);
        // A pool that is closed refuses every transaction at once.
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        pool.close().await;
        let (_sender, mut inbox) = mpsc::channel::<Inbound>(1);
        let (mut held, mut kept) = (Vec::new(), events);
        let gate = Mutex::new(None);
        let counts = EventCounts::default();
        let (_stop, stopping) = watch::channel(false);
        let mut ended = HashSet::new();
        let ok = store_events(
            &hub,
            &pool,
            &mut inbox,
            &mut held,
            &mut kept,
            Round {
                gates: (&gate, &gate, &gate),
                counts: Some(&counts),
                stopping: &stopping,
                ended: &mut ended,
            },
        )
        .await;
        assert!(!ok);
        // The failed agent (the first tried, a) goes behind the one not yet tried.
        let seqs: Vec<(String, u64)> = kept.iter().map(|e| (e.agent.0.clone(), e.seq)).collect();
        assert_eq!(
            seqs,
            [
                ("b".to_owned(), 1),
                ("a".to_owned(), 1),
                ("a".to_owned(), 2)
            ]
        );
        assert_eq!(counts.stored.load(Ordering::Relaxed), 0);
        assert_eq!(
            *reg_a.ack.borrow_and_update(),
            0,
            "nothing was acknowledged"
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_round_between_agents_and_keeps_every_event() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let (ca, cb) = (hub.register(&a).unwrap().id, hub.register(&b).unwrap().id);
        let (mut kept, _) = split_events(vec![numbered(&a, ca, 1), numbered(&b, cb, 1)]);
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        let (_sender, mut inbox) = mpsc::channel::<Inbound>(1);
        let (_stop, stopping) = watch::channel(true);
        let (mut held, gate, mut ended) = (Vec::new(), Mutex::new(None), HashSet::new());
        let ok = store_events(
            &hub,
            &pool,
            &mut inbox,
            &mut held,
            &mut kept,
            Round {
                gates: (&gate, &gate, &gate),
                counts: None,
                stopping: &stopping,
                ended: &mut ended,
            },
        )
        .await;
        assert!(!ok);
        assert_eq!(kept.len(), 2, "stopped before any store, nothing is lost");
    }

    #[tokio::test]
    async fn the_events_of_an_ended_connection_are_dropped_before_the_round() {
        let hub = Hub::new();
        let a = agent("a");
        let (c1, c2) = (hub.register(&a).unwrap().id, hub.register(&a).unwrap().id);
        let (mut kept, _) = split_events(vec![numbered(&a, c1, 3), numbered(&a, c2, 4)]);
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        pool.close().await;
        let (_sender, mut inbox) = mpsc::channel::<Inbound>(1);
        let (_stop, stopping) = watch::channel(false);
        let (mut held, gate) = (Vec::new(), Mutex::new(None));
        let mut ended = HashSet::from([(a.clone(), c1)]);
        let round = Round {
            gates: (&gate, &gate, &gate),
            counts: None,
            stopping: &stopping,
            ended: &mut ended,
        };
        // The store fails (closed pool) and keeps what was not dropped.
        assert!(!store_events(&hub, &pool, &mut inbox, &mut held, &mut kept, round).await);
        assert_eq!(kept.iter().map(|e| e.seq).collect::<Vec<_>>(), [4]);
    }

    // Store case E21: the guards on the queue's two reads of the inbox, with a store that always
    // fails so that the events stay kept.
    #[tokio::test]
    async fn the_queue_stops_reading_the_inbox_at_the_bound_while_events_wait_for_a_retry() {
        let (sender, inbox) = mpsc::channel::<Inbound>(8);
        let a = agent("a");
        let connection = Hub::new().register(&a).unwrap().id;
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        pool.close().await;
        let counts = Arc::new(EventCounts::default());
        let (stop, stopping) = watch::channel(false);
        let settings = Settings {
            period: Duration::from_secs(3600),
            lease: Duration::from_secs(60),
            passes: None,
            events: Some(Arc::clone(&counts)),
        };
        let task = tokio::spawn(run(Hub::new(), pool, inbox, stopping, settings, None));
        let limit = HELD_LIMIT as u64;
        let seen = || counts.seen.load(Ordering::Relaxed);
        let until = |n: u64| async move {
            tokio::time::timeout(Duration::from_secs(20), async {
                while seen() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the events are read");
        };
        // Three short of the bound, read one by one.
        for seq in 0..limit - 3 {
            sender
                .send(numbered(&a, connection, seq + 1))
                .await
                .unwrap();
        }
        until(limit - 3).await;
        // A burst that the queue finds all at once: only 3 of its 8 fit under the bound.
        for seq in 0..8 {
            sender
                .try_send(numbered(&a, connection, 9000 + seq))
                .unwrap();
        }
        until(limit).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen(), limit, "not read past the bound");
        // 5 of the burst are still in the inbox, which has room for 3 more and then is full.
        for seq in 0..3 {
            sender
                .try_send(numbered(&a, connection, 9100 + seq))
                .unwrap();
        }
        assert!(sender.try_send(numbered(&a, connection, 9200)).is_err());
        stop.send(true).unwrap();
        task.await.unwrap();
    }
}
