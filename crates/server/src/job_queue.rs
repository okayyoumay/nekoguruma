//! The job delivery queue (design 5.3, 12, 14.1; ADR-476, ADR-479): one task of the hub's set that
//! polls the `jobs` table and puts each job's stored instruction on the connection of the agent it
//! is for, stores the agents' numbered events, and is the only consumer of [`Hub::inbox`].
//!
//! A pass is one transaction: it ends the jobs signed by a key that is no longer active of which
//! no frame was ever queued (ADR-591; one that was, the agent's `reconcile` ends), takes the
//! rows of the agents connected to this instance (the oldest few of each, at most one connection's
//! worth, ranked within the agent, and in all at most [`PASS_LIMIT`] rows, the lowest ranks first,
//! so that every agent with work gets its oldest job into the pass before any agent gets its
//! second, and there is no state between passes), locks them with `FOR UPDATE SKIP LOCKED`, takes
//! a place for a frame on each agent's connection through the hub (which never waits) and marks
//! the rows that got one, so that two instances never hold one row at once. The frames are queued
//! only after the commit succeeded (ADR-569): a pass that fails or stops before that queues
//! nothing and leaves the rows as they were, so a row with no attempt and no mark has had no frame
//! queued by any instance. A commit that went through though it was reported as failed leaves a
//! mark with no frame, which expires after the lease like any other. A mark that is not
//! acknowledged is released when its connection is no longer current, and expires after the
//! lease: delivery is at least once, and a resend carries the same stored bytes under a new
//! command ID. The agent's answers settle a delivery by connection and command ID, and write only
//! while the row still carries the delivery's mark and attempt number; a rejection ends the job,
//! and nothing is resent after it. Every end a pass or an answer writes has the job's `jobEnded`
//! audit row in its statement (8.2.3).
//!
//! Before it locks a row, a pass reads the tenants with a job it may end (of a retired key, or
//! with an instruction over the frame limit) and takes their retention-setting locks; it ends
//! only jobs of those tenants, writing their retention dates. The write of the answers takes the
//! locks of the tenants of the commands it refuses; its deliveries and releases end nothing and
//! take none (ADR-587).
//!
//! A job whose confirmation level has a grace period is not taken before its `deliver_after`
//! (ADR-603). The time is a column of the row, so a restart of the server keeps the hold, and a
//! cancel during it finds the job never put on a connection.
//!
//! A job an operator has asked to cancel is not taken, so that it is not put on a connection
//! again (ADR-568); an applied `reconcile`, and a queued job frame, wake the task that sends the
//! cancel.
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
//! The task ends when the stop begins, in its waits and in the pass's read; once the pass holds
//! places for frames it finishes its mark. While a pass or a write waits on the database the inbox is
//! still read into a buffer, so that the database never fills it, and an answer that could not be
//! written is kept for the next attempt. The steps that need no database ([`dispatch`],
//! [`Queue::step`] and [`draining`]) are plain functions, so they are tested without one.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_crypto::instruction::HEADER_LEN;
use shared_proto::{
    AgentId, AgentMessage, CLOSE_CODE_PROTOCOL, CapabilitiesReport, MAX_CONTROL_MESSAGE_LEN,
    MAX_INSTRUCTION_LEN,
};
use sqlx::{PgConnection, PgPool};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::agent_events::{self, Cause, Event, Stored};
use crate::audit::{ended_columns, insert_job_ended};
use crate::comm_log_requests::Answer;
use crate::db::{delete_own_lock, failure, statement_timeouts};
use crate::health::may_log;
use crate::hub::{
    ConnectionId, Hub, Inbound, OUTBOUND_CAPACITY, Reservation, WIDEST_COMMAND_ID_LEN,
};
use crate::reconcile;
use crate::retention_settings::{self, job_retain_until};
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
         AND (t.deliver_after IS NULL OR t.deliver_after <= now()) \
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
/// have changed since it was read.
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
SELECT j.tenant_id::text, j.id::text, j.agent_id::text, j.signed_job, j.delivery_attempts \
FROM chosen c JOIN jobs j ON j.tenant_id = c.tenant_id AND j.id = c.id \
WHERE j.state = 'received' AND j.finished_at IS NULL AND j.delivered_at IS NULL \
  AND (j.delivery_sent_at IS NULL OR j.delivery_sent_at < now() - make_interval(secs => $2::float8)) \
  AND j.start_deadline > now() AND (j.deliver_after IS NULL OR j.deliver_after <= now()) \
  AND j.cancel_requested_at IS NULL \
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

/// The condition on a job row that its instruction's key is not the active one. With no active
/// key the comparison is null and no job meets it.
macro_rules! key_retired {
    () => {
        "signing_key_id <> (SELECT key_id FROM instruction_keys WHERE retired_at IS NULL)"
    };
}
pub(crate) use key_retired;

/// The `failure_detail` of a job ended with `instructionKeyRetired`, as an SQL string literal.
macro_rules! retired_detail {
    () => {
        "'the instruction was signed by a key that is no longer active'"
    };
}
pub(crate) use retired_detail;

/// The condition on a job row that the sweep of retired keys ends: no frame of it was ever queued
/// (`delivery_attempts`, ADR-591; only [`MARK_SQL`] sets a mark, and it counts the attempt) and
/// its key retired. A job that was put on a connection may be held by its agent, and is ended
/// only on the agent's word ([`crate::reconcile`]).
macro_rules! retired {
    () => {
        concat!(
            "state = 'received' AND finished_at IS NULL AND delivered_at IS NULL \
             AND delivery_attempts = 0 \
             AND ",
            key_retired!()
        )
    };
}

/// The tenants that have a job a pass may end, in the order of their IDs, without locking a row:
/// those of [`SWEEP_SQL`], and those with a deliverable job whose signed instruction makes a
/// frame over the limit. `$1` the connected agents that have sent a report,
/// `$2` the lease in seconds, `$3` the jobs in flight in this process, `$4` [`LARGE_INSTRUCTION`].
const ENDING_TENANTS_SQL: &str = concat!(
    "SELECT tenant_id::text FROM jobs WHERE ",
    retired!(),
    " UNION SELECT t.tenant_id::text FROM jobs t \
       WHERE t.agent_id = ANY($1::uuid[]) AND octet_length(t.signed_job) > $4 AND ",
    deliverable!(),
    " ORDER BY 1"
);

/// The `jobCommand` frame as the server encodes it, with an empty command ID and signed
/// instruction: what a frame holds besides those two.
const EMPTY_JOB_COMMAND: &str = r#"{"type":"jobCommand","commandId":"","signedJob":""}"#;

/// The longest signed instruction, in bytes, whose frame fits in [`MAX_CONTROL_MESSAGE_LEN`]
/// with the widest command ID; a longer one is over the limit. The frame of `n` bytes is
/// [`EMPTY_JOB_COMMAND`], [`WIDEST_COMMAND_ID_LEN`] and `4 * ceil(n / 3)` base64 characters, so
/// the room left for the base64 text is rounded down to whole groups of 4, of 3 bytes each.
const LARGE_INSTRUCTION: usize =
    (MAX_CONTROL_MESSAGE_LEN - EMPTY_JOB_COMMAND.len() - WIDEST_COMMAND_ID_LEN) / 4 * 3;
// No envelope the server signs is over it.
const _: () = assert!(LARGE_INSTRUCTION > MAX_INSTRUCTION_LEN + HEADER_LEN);

/// Ends the jobs of the tenants `$1` whose key was retired before any frame of them was queued,
/// writing the retention date (ADR-587), skipping rows another pass holds. Each ended job
/// releases the vehicle lock it holds, in the same statement (design 8.8); the result counts the
/// ended jobs, as the delete's rows do not.
const SWEEP_SQL: &str = concat!(
    "\
WITH ended AS ( \
  UPDATE jobs SET state = 'failed', failure_code = 'instructionKeyRetired', \
      failure_detail = ",
    retired_detail!(),
    ", \
      finished_at = now(), retain_until = ",
    job_retain_until!("now()", "jobs.tenant_id"),
    " \
  WHERE (tenant_id, id) IN ( \
    SELECT tenant_id, id FROM jobs \
    WHERE tenant_id = ANY($1::uuid[]) AND ",
    retired!(),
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

/// The mark is the time of the statement, not of the transaction, so that the lease counts from
/// just before the frame was queued; it is returned, and kept in the flight as the token the
/// answer's writes check. `delivery_marked_at` keeps the time of the latest mark when a release
/// clears `delivery_sent_at`: the reconcile's end rests on it (ADR-569).
const MARK_SQL: &str = "\
UPDATE jobs SET delivery_attempts = delivery_attempts + 1, delivery_sent_at = statement_timestamp(), \
    delivery_marked_at = statement_timestamp() \
WHERE tenant_id = $1::uuid AND id = $2::uuid \
RETURNING delivery_sent_at::text";

/// Ends the job, writing the retention date (ADR-587), and releases the vehicle lock it holds
/// (design 8.8).
const TOO_LARGE_SQL: &str = concat!(
    "\
WITH ended AS ( \
  UPDATE jobs SET state = 'failed', failure_code = 'internal', \
      failure_detail = 'the instruction is too large to send', finished_at = now(), \
      retain_until = ",
    job_retain_until!("now()", "$1::uuid"),
    " \
  WHERE tenant_id = $1::uuid AND id = $2::uuid \
  RETURNING ",
    ended_columns!(),
    "), audited AS (",
    insert_job_ended!("true", "NULL", ""),
    ") ",
    delete_own_lock!()
);

/// The condition on the row that the answer's writes share: it still carries the delivery's mark
/// and attempt number (the numbers of the parameters), so a row that was released or that another
/// delivery has marked since is not touched.
macro_rules! mark_guard {
    ($attempts:literal, $mark:literal) => {
        concat!(
            "AND delivery_sent_at = ",
            $mark,
            "::timestamptz AND delivery_attempts = ",
            $attempts,
            "::int4"
        )
    };
}

/// `$3` is the delivery's attempt number and `$4` its mark ([`mark_guard`]).
const DELIVERED_SQL: &str = concat!(
    "UPDATE jobs SET delivered_at = now() \
     WHERE tenant_id = $1::uuid AND id = $2::uuid AND finished_at IS NULL AND delivered_at IS NULL ",
    mark_guard!("$3", "$4")
);

/// `$3` is the reason, `$4` the delivery's attempt number and `$5` its mark. A job it ends gets
/// its retention date (ADR-587) and releases the vehicle lock it holds (design 8.8); a job it does
/// not end releases nothing.
const REJECTED_SQL: &str = concat!(
    "WITH ended AS ( \
       UPDATE jobs SET state = 'failed', failure_code = 'instructionRejected', \
           failure_detail = $3, finished_at = now(), retain_until = ",
    job_retain_until!("now()", "$1::uuid"),
    " \
       WHERE tenant_id = $1::uuid AND id = $2::uuid AND state = 'received' \
         AND finished_at IS NULL AND delivered_at IS NULL ",
    mark_guard!("$4", "$5"),
    " RETURNING ",
    ended_columns!(),
    "), audited AS (",
    insert_job_ended!("true", "NULL", ""),
    ") ",
    delete_own_lock!()
);

/// Clears the mark only while it is still this delivery's (attempt number and mark, as above).
const RELEASE_SQL: &str = concat!(
    "UPDATE jobs SET delivery_sent_at = NULL \
     WHERE tenant_id = $1::uuid AND id = $2::uuid AND delivered_at IS NULL AND finished_at IS NULL ",
    mark_guard!("$3", "$4")
);

/// A row as the take returns it.
type TakenRow = (String, String, String, Vec<u8>, i32);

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
}

/// What [`dispatch`] did with the taken rows.
#[derive(Debug, Default)]
struct Dispatched {
    /// The rows with a place for their frame, which is queued once the marks are committed.
    reserved: Vec<(Taken, Reservation)>,
    too_large: Vec<Taken>,
}

/// Takes a place for each taken row's frame, in the order given, each on the connection whose
/// report allowed it. An agent whose queue is full or whose current connection is not that one
/// gets nothing more this pass, so its later jobs keep their place; a frame over the limit can
/// never be sent and ends its job. `stopped` is asked before each.
fn dispatch(hub: &Hub, taken: Vec<Taken>, stopped: impl Fn() -> bool) -> Dispatched {
    let mut out = Dispatched::default();
    let settled = Hub::send_in_order(
        taken,
        |job| &job.agent,
        stopped,
        |job| {
            hub.reserve_job_command_on(
                &job.agent,
                job.connection,
                &job.report,
                STANDARD.encode(&job.signed_job),
            )
        },
    );
    for (job, result) in settled {
        match result {
            Ok(reservation) => out.reserved.push((job, reservation)),
            // Anything else the helper settles is a frame that can never be sent.
            Err(_) => out.too_large.push(job),
        }
    }
    out
}

/// A row whose mark has committed, with the place its frame takes and the mark (text).
type Marked = (Taken, Reservation, String);

/// A delivery that has been queued and is not settled yet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Flight {
    tenant: String,
    id: String,
    agent: AgentId,
    /// The attempt number this delivery recorded.
    attempts: i32,
    sent_at: std::time::Instant,
    /// The mark (text) the database gave the row, which the answer's writes check.
    mark: String,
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

    /// Every delivery this step has to write about.
    fn flights(&self) -> impl Iterator<Item = &Flight> {
        let rejected = self.rejected.iter().map(|(flight, _)| flight);
        self.delivered.iter().chain(rejected).chain(&self.released)
    }

    /// The jobs this step still has to write about; the take leaves them out.
    fn ids(&self) -> impl Iterator<Item = String> + '_ {
        self.flights().map(|flight| flight.id.clone())
    }
}

/// The deliveries in flight, by connection and command ID. It is the memory of one process: the
/// database holds only the marks.
#[derive(Debug, Default)]
struct Queue {
    flights: HashMap<(ConnectionId, String), Flight>,
}

impl Queue {
    /// Queues the frames of the rows whose marks committed, in the order given, and remembers each
    /// delivery. Answers the agents that got a frame.
    fn send(&mut self, marked: Vec<Marked>, at: std::time::Instant) -> HashSet<AgentId> {
        let mut agents = HashSet::new();
        for (job, reservation, mark) in marked {
            let delivery = reservation.send();
            agents.insert(job.agent.clone());
            self.flights.insert(
                (delivery.connection, delivery.command_id),
                Flight {
                    tenant: job.tenant,
                    id: job.id,
                    agent: job.agent,
                    attempts: job.attempts + 1,
                    sent_at: at,
                    mark,
                },
            );
        }
        agents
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
                hub.wake_cancels_for(&next.agent);
                for (job_id, state, failure) in &ended {
                    // A cancelled end is what the operator asked for; the others are not.
                    if failure.as_deref() == Some("instructionKeyRetired") {
                        tracing::warn!(
                            agent_id = %next.agent.0, job_id, state,
                            "the instruction's key was retired and the agent did not list the job; \
                             the server ended the job"
                        );
                    } else if state == "cancelled" {
                        tracing::info!(
                            agent_id = %next.agent.0, job_id, state,
                            "the agent never took a cancelled job; the server ended the job"
                        );
                    } else {
                        tracing::warn!(
                            agent_id = %next.agent.0, job_id, state,
                            "the agent does not hold a job that was sent to it; the server ended the job"
                        );
                    }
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
    // A job whose VIN was deleted is not opened again (ADR-604). While the agent still has a job
    // the server ended at its deadline, it is asked to cancel it; a command that is not queued is
    // sent again for its next report. A recovery run is left to finish (ADR-569).
    for after in &stored.after_deletion {
        tracing::warn!(
            agent_id = %agent.0, job_id = %after.job_id, reported = after.reported,
            "a report on a job whose VIN was deleted changed nothing"
        );
        if after.cancel
            && let Err(error) =
                hub.send_cancel_command(agent, &shared_proto::JobId(after.job_id.clone()))
        {
            tracing::debug!(
                agent_id = %agent.0, job_id = %after.job_id, %error,
                "the cancel of a job whose VIN was deleted was not queued"
            );
        }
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
            Ok(Read {
                tx,
                taken,
                held: held_back,
                locked,
            }) => {
                log_held(&held_back, &reports, &mut logged_held);
                // From here the pass is not cancelled: it marks what it has a place for, and
                // queues the frames only once that has committed.
                let dispatched = dispatch(&hub, taken, || *stopping.borrow());
                let marked = draining(
                    &mut inbox,
                    &mut held,
                    events.len(),
                    mark(tx, dispatched, &locked),
                )
                .await;
                match marked {
                    Ok(marked) => {
                        // No await from here: what is queued is registered before any answer is
                        // read.
                        for agent in queue.send(marked, now()) {
                            hub.wake_cancels_for(&agent);
                        }
                        if let Some(passes) = &settings.passes {
                            passes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // The places are given back and nothing is queued. The commit may have
                    // happened though it failed: the marks then expire after the lease.
                    Err(error) => warn(
                        &gate,
                        &error,
                        "the delivery queue could not mark deliveries; nothing was sent",
                    ),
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

/// What the first half of a pass hands to the second.
struct Read {
    /// The open transaction, which holds the locks.
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    taken: Vec<Taken>,
    held: Vec<HeldRow>,
    /// The tenants whose retention-setting lock the transaction holds (ADR-587): the pass ends
    /// jobs of these only.
    locked: Vec<String>,
}

/// The first half of a pass: ends the jobs of a retired key and takes the rows that the connected
/// agents' reports allow, each with the connection whose report allowed it, and reads the jobs
/// those reports hold back. The transaction stays open, holding the locks.
async fn read(
    pool: &PgPool,
    reports: &[(AgentId, ConnectionId, Arc<CapabilitiesReport>)],
    skip: Vec<String>,
    held_skip: Vec<String>,
    lease: Duration,
) -> Result<Read, sqlx::Error> {
    // Read committed, so that the dates of the jobs a pass ends are read from the retention
    // setting as it is once its lock is granted (ADR-587).
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    let allowed = Allowed::of(reports);
    // The retention-setting locks come before any job's row is locked (ADR-587).
    let locked: Vec<String> = sqlx::query_scalar(ENDING_TENANTS_SQL)
        .bind(&allowed.agents)
        .bind(lease.as_secs_f64())
        .bind(&skip)
        .bind(i64::try_from(LARGE_INSTRUCTION).unwrap_or(0))
        .fetch_all(&mut *tx)
        .await?;
    retention_settings::lock_shared_each(&mut tx, &locked).await?;
    // The sweep ends only jobs of the locked tenants. With none it is not run, so that a pass
    // with nothing to end, which also stores the agents' events, never waits for `audit_log`.
    if !locked.is_empty() {
        let (ended,): (i64,) = sqlx::query_as(SWEEP_SQL)
            .bind(&locked)
            .fetch_one(&mut *tx)
            .await?;
        if ended > 0 {
            tracing::info!(jobs = ended, "jobs signed by a retired key were ended");
        }
    }
    if reports.is_empty() {
        return Ok(Read {
            tx,
            taken: Vec::new(),
            held: Vec::new(),
            locked,
        });
    }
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
        .filter_map(|(tenant, id, agent, signed_job, attempts)| {
            let (connection, report) = report_of(&agent)?;
            Some(Taken {
                connection,
                report,
                tenant,
                id,
                agent: AgentId(agent),
                signed_job,
                attempts,
            })
        })
        .collect();
    Ok(Read {
        tx,
        taken,
        held,
        locked,
    })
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

/// The second half of a pass: ends the jobs whose frame cannot be sent (of the tenants in
/// `locked`; another is left for the next pass), marks the rows that have a place for their frame,
/// commits, and only then gives the marked rows back to be queued. A failure drops the places and
/// queues nothing.
async fn mark(
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    dispatched: Dispatched,
    locked: &[String],
) -> Result<Vec<Marked>, sqlx::Error> {
    let mut marked = Vec::with_capacity(dispatched.reserved.len());
    // The ends go first: their audit rows may have to wait for `audit_log`, and no row is
    // marked while they do.
    for job in &dispatched.too_large {
        if !locked.contains(&job.tenant) {
            continue;
        }
        tracing::warn!(job_id = %job.id, "a job's instruction is over the frame limit; the job is ended");
        sqlx::query(TOO_LARGE_SQL)
            .bind(&job.tenant)
            .bind(&job.id)
            .execute(&mut *tx)
            .await?;
    }
    for (job, reservation) in dispatched.reserved {
        // The take holds the row's lock, so it is there.
        let (stamp,): (String,) = sqlx::query_as(MARK_SQL)
            .bind(&job.tenant)
            .bind(&job.id)
            .fetch_one(&mut *tx)
            .await?;
        marked.push((job, reservation, stamp));
    }
    tx.commit().await?;
    Ok(marked)
}

/// Writes the answers and releases of one iteration in one transaction. Each statement is
/// conditional on the job and on the marks of the delivery it is about, so an answer for a job that
/// is finished or delivered, or that another delivery has marked since, writes nothing.
async fn write(pool: &PgPool, step: &Step) -> Result<(), sqlx::Error> {
    // Read committed, for the dates of the jobs a rejection ends (ADR-587).
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    statement_timeouts(&mut tx).await?;
    // The retention-setting locks of the tenants of the refused commands, whose writes end jobs,
    // in the order of their IDs, before any job's row is locked (ADR-587). The writes of
    // deliveries and releases end nothing and take no lock, so a change does not hold them up.
    let tenants: BTreeSet<&str> = step
        .rejected
        .iter()
        .map(|(flight, _)| flight.tenant.as_str())
        .collect();
    let tenants: Vec<&str> = tenants.into_iter().collect();
    retention_settings::lock_shared_each(&mut tx, &tenants).await?;
    let conn: &mut PgConnection = &mut tx;
    for flight in &step.delivered {
        sqlx::query(DELIVERED_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(flight.attempts)
            .bind(&flight.mark)
            .execute(&mut *conn)
            .await?;
    }
    for (flight, reason) in &step.rejected {
        sqlx::query(REJECTED_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(reason)
            .bind(flight.attempts)
            .bind(&flight.mark)
            .execute(&mut *conn)
            .await?;
    }
    for flight in &step.released {
        sqlx::query(RELEASE_SQL)
            .bind(&flight.tenant)
            .bind(&flight.id)
            .bind(flight.attempts)
            .bind(&flight.mark)
            .execute(&mut *conn)
            .await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use shared_proto::{
        AgentEventKind, AgentEventMessage, ControlError, InstructionRejectReason, JobId,
        LogUploadOutcome, ServerMessage,
    };

    use super::*;
    use crate::hub::{Delivery, Registration};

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

    fn ids(reserved: &[(Taken, Reservation)]) -> Vec<String> {
        reserved.iter().map(|(job, _)| job.id.clone()).collect()
    }

    /// What a committed mark of `reserved` queues, each row with the mark `m`, and the delivery of
    /// each in order.
    fn committed(queue: &mut Queue, reserved: Vec<(Taken, Reservation)>) -> Vec<Delivery> {
        let deliveries = reserved
            .iter()
            .map(|(_, reservation)| reservation.delivery().clone())
            .collect();
        let marked = reserved
            .into_iter()
            .map(|(job, reservation)| (job, reservation, "m".to_owned()))
            .collect();
        queue.send(marked, at());
        deliveries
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
        let delivery = committed(queue, out.reserved).remove(0);
        (reg, delivery)
    }

    // Case 3
    #[test]
    fn a_job_for_an_agent_that_is_not_connected_or_is_closing_is_neither_marked_nor_remembered() {
        let hub = Hub::new();
        let mut queue = Queue::default();
        let out = send(&hub, vec![job("a", 1)], || false);
        assert!(out.reserved.is_empty() && out.too_large.is_empty());
        let _reg = hub.register(&agent("b")).unwrap();
        assert!(hub.close_agent(&agent("b"), 4002));
        let out = send(&hub, vec![job("b", 1)], || false);
        assert!(out.reserved.is_empty() && out.too_large.is_empty());
        committed(&mut queue, out.reserved);
        assert!(queue.in_flight().is_empty());
        // The stop has begun: no connection takes a frame.
        let _reg = hub.register(&agent("c")).unwrap();
        let _tasks = hub.begin_stop();
        assert!(send(&hub, vec![job("c", 1)], || false).reserved.is_empty());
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
        let sent = ids(&out.reserved);
        assert_eq!(sent.len(), OUTBOUND_CAPACITY + 1);
        assert_eq!(
            sent[OUTBOUND_CAPACITY], "job-b-0",
            "the other agent is served"
        );
        assert!(!sent.contains(&format!("job-a-{OUTBOUND_CAPACITY}")));
        // The agent's queue drains; the rest goes in created order.
        committed(&mut Queue::default(), out.reserved);
        while reg_a.outbound.try_recv().is_ok() {}
        let later: Vec<Taken> = (OUTBOUND_CAPACITY..OUTBOUND_CAPACITY + 3)
            .map(|n| job("a", n))
            .collect();
        let out = send(&hub, later, || false);
        assert_eq!(
            ids(&out.reserved),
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
        assert_eq!(ids(&out.reserved), ["job-a-1"]);
    }

    /// The `jobCommand` of a signed instruction of `len` bytes, with the widest command ID.
    fn widest_command(len: usize) -> ServerMessage {
        ServerMessage::JobCommand {
            command_id: format!("c-{}", u64::MAX),
            signed_job: Some(STANDARD.encode(vec![0; len])),
        }
    }

    // ADR-587 item 5: the threshold of the pass's read of tenants is where the frame stops
    // fitting.
    #[test]
    fn an_instruction_over_the_large_threshold_and_no_other_makes_a_frame_over_the_limit() {
        let frame = widest_command(LARGE_INSTRUCTION).encode().unwrap();
        assert!(frame.len() <= MAX_CONTROL_MESSAGE_LEN, "{}", frame.len());
        for over in 1..=3 {
            assert!(
                matches!(
                    widest_command(LARGE_INSTRUCTION + over).encode(),
                    Err(ControlError::TooLarge)
                ),
                "{over}"
            );
        }
    }

    #[test]
    fn a_job_of_exactly_the_large_threshold_is_sent_and_one_byte_more_is_not() {
        let hub = Hub::new();
        let _reg = hub.register(&agent("a")).unwrap();
        let sized = |n: usize, len: usize| Taken {
            signed_job: vec![0; len],
            ..job("a", n)
        };
        let taken = vec![sized(0, LARGE_INSTRUCTION), sized(1, LARGE_INSTRUCTION + 1)];
        let out = send(&hub, taken, || false);
        assert_eq!(ids(&out.reserved), ["job-a-0"]);
        assert_eq!(out.too_large.len(), 1);
        assert_eq!(out.too_large[0].id, "job-a-1");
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
        assert!(out.reserved.is_empty() && out.too_large.is_empty());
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
        assert!(out.reserved.is_empty() && out.too_large.is_empty());
        assert!(reg.outbound.try_recv().is_err(), "nothing was queued");
        // Under the latest report it goes.
        let out = send(&hub, vec![job("a", 0)], || false);
        assert_eq!(ids(&out.reserved), ["job-a-0"]);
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
        assert_eq!(ids(&out.reserved), ["job-a-0"]);
    }

    // ADR-569: nothing is on the connection until the mark has committed.
    #[test]
    fn frames_wait_for_the_commit_and_then_go_out_in_the_order_taken() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        let out = send(&hub, vec![job("a", 1), job("a", 2)], || false);
        assert!(reg.outbound.try_recv().is_err(), "nothing was queued");
        let mut queue = Queue::default();
        let deliveries = committed(&mut queue, out.reserved);
        for delivery in &deliveries {
            let frame = reg.outbound.try_recv().expect("a frame was queued");
            assert!(frame.contains(&delivery.command_id), "{frame}");
        }
        let mut waiting = queue.in_flight();
        waiting.sort();
        assert_eq!(waiting, ["job-a-1", "job-a-2"]);
    }

    // A commit that fails drops the places: nothing is queued and the queue has them again.
    #[test]
    fn dropped_places_queue_nothing_and_are_free_again() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        let taken = || (0..OUTBOUND_CAPACITY).map(|n| job("a", n)).collect();
        let out = send(&hub, taken(), || false);
        assert_eq!(out.reserved.len(), OUTBOUND_CAPACITY);
        assert!(send(&hub, vec![job("a", 99)], || false).reserved.is_empty());
        drop(out);
        assert!(reg.outbound.try_recv().is_err(), "nothing was queued");
        assert_eq!(
            send(&hub, taken(), || false).reserved.len(),
            OUTBOUND_CAPACITY
        );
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
    fn a_flight_keeps_the_mark_the_database_gave_and_a_release_carries_it() {
        let hub = Hub::new();
        let a = agent("a");
        let mut queue = Queue::default();
        let (_reg, delivery) = one_flight(&hub, &mut queue, &a);
        let (_reg_b, _unanswered) = one_flight(&hub, &mut queue, &agent("b"));
        // With no connection left in the snapshot, the flight that was not answered is released.
        let step = queue.step(&[], vec![ack(&a, &delivery)], at(), LEASE);
        assert_eq!(step.delivered[0].mark, "m");
        assert_eq!(step.delivered[0].attempts, 1);
        assert_eq!(step.released[0].mark, "m");
        assert_eq!(step.released[0].attempts, 1);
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
