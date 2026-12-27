//! The hub of the control channel (design 5.2, 13.3, 14.1; ADR-466, ADR-468): which connection is
//! an agent's current one, and the tasks that run them.
//!
//! axum runs the callback of an upgraded socket on a task it spawns and detaches, so the
//! connection could not be stopped. The route's callback only hands the session to
//! [`Hub::adopt`], and the hub spawns it into a [`JoinSet`] it owns: a stop can close every
//! session, wait for them within the grace period and abort the rest (design 13.3).
//!
//! The hub also holds the two queues of the channel (ADR-468 item 12): the bounded outbound queue
//! of each connection, fed by [`Hub::send_job_command`], [`Hub::send_log_upload_command`],
//! [`Hub::send_cancel_command`] and the delivery queue's reservations (`reserve_job_command_on`,
//! ADR-569) and drained by the connection's task, and
//! the one bounded inbox that [`Hub::inbox`] hands out once, fed by every task. The hub keeps no
//! delivery table: a delivery is settled by the agent's answer, which the inbox's consumer matches
//! by connection and command ID.
//!
//! The consumer also answers the agent's events through the hub (ADR-479): [`Hub::ack_events`]
//! raises the latest acknowledgement of one connection, a one-value slot its task writes as an
//! `eventAck`, and [`Hub::close_connection`] ends one connection by its number. Both name the
//! connection the event came on, and do nothing for a connection that is no longer the agent's
//! current one, so a successor is never acknowledged or closed for its predecessor's events.
//!
//! The hub keeps the latest capabilities report of each current connection (ADR-521 item 5),
//! which [`Hub::set_capabilities`] records and [`Hub::reports`] gives to the delivery queue: a
//! new connection has none until its agent sends one, and it is gone with the connection.
//!
//! The lock is a `std` mutex and is never held across an await.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use shared_proto::{
    AgentId, AgentMessage, CLOSE_CODE_REPLACED, CLOSE_CODES, CapabilitiesReport, ControlError,
    JobId, MAX_CONTROL_MESSAGE_LEN, ServerMessage,
};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinSet;

/// How many frames wait in one connection's outbound queue.
pub const OUTBOUND_CAPACITY: usize = 16;
/// How many messages wait in the inbox.
pub const INBOX_CAPACITY: usize = 256;

/// The length of the widest command ID: `c-` and the digits of `u64::MAX`.
pub(crate) const WIDEST_COMMAND_ID_LEN: usize = 2 + 20;

/// The generation of one connection of an agent: a later connection of the same agent has a
/// larger value, so a connection that ends late cannot remove its successor's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    /// A number no connection of a test's hub has (the hub counts from 1).
    #[cfg(test)]
    pub(crate) const NONE: ConnectionId = ConnectionId(0);
}

impl fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The hub: cheap to clone, one per server.
#[derive(Clone, Default)]
pub struct Hub(Arc<Inner>);

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.0.lock();
        f.debug_struct("Hub")
            .field("connections", &state.current.len())
            .field("stopping", &state.tasks.is_none())
            .finish()
    }
}

struct Inner {
    state: Mutex<State>,
    /// The source of `commandId` numbers, for the whole hub.
    next_command: AtomicU64,
    /// True once the stop has begun; every session task watches it.
    stopping: watch::Sender<bool>,
    /// Wakes the task that sends cancel requests ([`Hub::wake_cancels`]).
    cancels: Notify,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            state: Mutex::new(State {
                next_id: 1,
                current: HashMap::new(),
                tasks: Some(JoinSet::new()),
                inbox: None,
                resend: HashMap::new(),
                cancel_epoch: 0,
            }),
            cancels: Notify::new(),
            next_command: AtomicU64::new(1),
            stopping: watch::Sender::new(false),
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct State {
    next_id: u64,
    /// The agent's current connection.
    current: HashMap<AgentId, Handle>,
    /// The session tasks; `None` once the stop has begun.
    tasks: Option<JoinSet<()>>,
    /// The inbox's sender, once [`Hub::inbox`] has handed out the receiver; until then a message
    /// is dropped, not buffered.
    inbox: Option<mpsc::Sender<Inbound>>,
    /// The agents whose cancel requests are to go again, since the cancel task last looked, each
    /// with the [`State::cancel_epoch`] of its latest such wake.
    resend: HashMap<AgentId, u64>,
    /// Rises at every [`Hub::wake_cancels_for`]. A cancel command takes the value with its place
    /// in the outbound queue, so it says whether the command was sent before or after a wake.
    cancel_epoch: u64,
}

struct Handle {
    id: ConnectionId,
    /// Tells the connection's task to end with a close code; the first instruction wins. `None`
    /// once it has been given: the connection is closing.
    close: Option<oneshot::Sender<u16>>,
    /// The frames waiting to be written to the connection.
    outbound: mpsc::Sender<String>,
    /// The highest number the connection's task is asked to acknowledge (`eventAck`); 0 is none.
    ack: watch::Sender<u64>,
    /// The database's time, in seconds since the epoch, of the stamp the connection's task wrote
    /// before it registered (ADR-520 item 4); `None` when the stamp failed.
    since: Option<f64>,
    /// The latest capabilities report the connection sent (ADR-521 item 5); `None` until it sends
    /// one.
    capabilities: Option<Arc<CapabilitiesReport>>,
}

/// What a session task gets when it becomes its agent's current connection.
pub(crate) struct Registration {
    pub(crate) id: ConnectionId,
    /// The close code the hub instructs the task to end with.
    pub(crate) close: oneshot::Receiver<u16>,
    pub(crate) stopping: watch::Receiver<bool>,
    /// The frames [`Hub::send_job_command`] queued, in call order.
    pub(crate) outbound: mpsc::Receiver<String>,
    /// The latest number [`Hub::ack_events`] raised for this connection.
    pub(crate) ack: watch::Receiver<u64>,
}

/// A job command queued on an agent's current connection. It means queued, not written: only the
/// agent's answer settles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The connection the command was queued on.
    pub connection: ConnectionId,
    /// The `commandId` the frame carries: `c-` and a number that is unique in this hub.
    pub command_id: String,
}

/// A job command that holds a place in its connection's outbound queue and is not queued yet
/// (ADR-569). Dropping it gives the place back and queues nothing.
pub(crate) struct Reservation {
    permit: mpsc::OwnedPermit<String>,
    frame: String,
    delivery: Delivery,
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the frame: it holds the instruction.
        f.debug_struct("Reservation")
            .field("delivery", &self.delivery)
            .finish_non_exhaustive()
    }
}

impl Reservation {
    /// The connection and command ID of the frame.
    #[cfg(test)]
    pub(crate) fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    /// Queues the frame, behind what was queued before this call. A connection that has ended
    /// since takes it and never writes it.
    pub(crate) fn send(self) -> Delivery {
        self.permit.send(self.frame);
        self.delivery
    }
}

/// Why [`Hub::send_job_command`] or [`Hub::send_log_upload_command`] queued nothing.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// The agent has no current connection, or it is closing.
    #[error("the agent has no current connection")]
    NotConnected,
    /// [`OUTBOUND_CAPACITY`] frames already wait on the connection.
    #[error("the connection's outbound queue is full")]
    Busy,
    /// The frame is over the control message limit (128 KiB); the connection is untouched.
    /// `source` is the encoder's error when the encoder refused the message, and `None` when the
    /// hub judged the frame's length.
    #[error("the frame is over the control message limit")]
    TooLarge {
        #[source]
        source: Option<ControlError>,
    },
}

/// A message an agent sent that is not a heartbeat, as the inbox gives it.
#[derive(Debug, Clone)]
pub struct Inbound {
    pub agent: AgentId,
    /// The connection that read it.
    pub connection: ConnectionId,
    pub message: AgentMessage,
    /// The exact text of the frame, kept for a numbered `agentEvent` (ADR-479) and `None` for
    /// every other message.
    pub text: Option<String>,
}

/// The hub is stopping and takes no more connections.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stopping;

impl Hub {
    pub fn new() -> Hub {
        Hub::default()
    }

    /// Runs a session or another task as one the hub owns, which the stop ends. Once the stop has
    /// begun the future is dropped unrun, which drops what it holds (for a session its socket,
    /// without a frame: an upgrade that completes during a stop).
    pub(crate) fn adopt(&self, session: impl Future<Output = ()> + Send + 'static) {
        let mut state = self.0.lock();
        let Some(tasks) = state.tasks.as_mut() else {
            return;
        };
        // Reap the tasks that have ended, so the set does not grow with every connection.
        while let Some(finished) = tasks.try_join_next() {
            if let Err(error) = finished
                && error.is_panic()
            {
                tracing::warn!("a task the hub owns panicked");
            }
        }
        tasks.spawn(session);
    }

    /// Makes the caller `agent`'s current connection. The connection it displaces is told to
    /// end with the close code for replacement; both happen under one lock, so the agent never
    /// has two current connections or none (ADR-468).
    #[cfg(test)]
    pub(crate) fn register(&self, agent: &AgentId) -> Result<Registration, Stopping> {
        self.register_since(agent, None)
    }

    /// [`Hub::register`], keeping `since`, the database's time of the stamp written before the
    /// registration, which [`Hub::connected_since`] gives back.
    pub(crate) fn register_since(
        &self,
        agent: &AgentId,
        since: Option<f64>,
    ) -> Result<Registration, Stopping> {
        let mut state = self.0.lock();
        if state.tasks.is_none() {
            return Err(Stopping);
        }
        let id = ConnectionId(state.next_id);
        state.next_id += 1;
        let (close_tx, close) = oneshot::channel();
        let (outbound_tx, outbound) = mpsc::channel(OUTBOUND_CAPACITY);
        let (ack_tx, ack) = watch::channel(0);
        let displaced = state.current.insert(
            agent.clone(),
            Handle {
                id,
                close: Some(close_tx),
                outbound: outbound_tx,
                ack: ack_tx,
                since,
                capabilities: None,
            },
        );
        if let Some(close) = displaced.and_then(|old| old.close) {
            let _ = close.send(CLOSE_CODE_REPLACED);
        }
        Ok(Registration {
            id,
            close,
            stopping: self.0.stopping.subscribe(),
            outbound,
            ack,
        })
    }

    /// Tells `agent`'s current connection to end with `code`, and says whether it was told: the
    /// instruction is given once, and `false` means there is no current connection or it has
    /// already been told. The entry stays until the connection's task leaves (ADR-468). Only the
    /// server's own close codes are sent; any other code (such as 1005, 1006 or 1015, which are
    /// never put on the wire) is refused with `false` and tells nobody.
    pub fn close_agent(&self, agent: &AgentId, code: u16) -> bool {
        self.close_where(agent, None, code)
    }

    /// Like [`Hub::close_agent`], but only when connection `connection` is still the agent's
    /// current one: a connection that was replaced, or has left, tells nobody, and its successor is
    /// spared (ADR-479).
    pub fn close_connection(&self, agent: &AgentId, connection: ConnectionId, code: u16) -> bool {
        self.close_where(agent, Some(connection), code)
    }

    fn close_where(&self, agent: &AgentId, only: Option<ConnectionId>, code: u16) -> bool {
        if !CLOSE_CODES.contains(&code) {
            return false;
        }
        let mut state = self.0.lock();
        state
            .current
            .get_mut(agent)
            .filter(|handle| only.is_none_or(|id| id == handle.id))
            .and_then(|handle| handle.close.take())
            .is_some_and(|close| close.send(code).is_ok())
    }

    /// Asks connection `connection` of `agent` to acknowledge every event up to `seq`, and says
    /// whether it was asked: `false` when it is no longer the agent's current connection, or it has
    /// been told to close, or the stop has begun. The slot holds one number, the highest asked, and
    /// every call wakes the task, so a repeat of an event is answered again, a later, smaller
    /// number never lowers the slot, and a slow connection writes one `eventAck` for several calls
    /// (ADR-479).
    pub fn ack_events(&self, agent: &AgentId, connection: ConnectionId, seq: u64) -> bool {
        let state = self.0.lock();
        if state.tasks.is_none() {
            return false;
        }
        let Some(handle) = state.current.get(agent) else {
            return false;
        };
        if handle.id != connection || handle.close.is_none() {
            return false;
        }
        // Always a notification, even for a number the slot already holds: a repeated event is
        // answered with the cursor again, and a smaller number never lowers the slot.
        handle
            .ack
            .send_modify(|latest| *latest = (*latest).max(seq));
        true
    }

    /// Queues a signed job on `agent`'s current connection. It does not wait and writes nothing
    /// itself: the connection's task writes the frame, after its `hello`, in the order of the
    /// calls. A call that fails still used its `commandId` number. Whether a frame is too large is
    /// judged as if the command ID had the widest number the counter can produce, so that a job
    /// that fits does not stop fitting as the counter grows.
    pub fn send_job_command(
        &self,
        agent: &AgentId,
        signed_job: String,
    ) -> Result<Delivery, SendError> {
        self.job_command(agent, None, signed_job)
            .map(Reservation::send)
    }

    /// Takes a place for a signed job on `agent`'s outbound queue, only while `connection` is
    /// still its current one and `report` still its latest capabilities report, else
    /// `NotConnected`: the delivery queue sends a job only on the connection, and under the
    /// report, that allowed it (ADR-521 item 6), and only once the job's mark is committed
    /// (ADR-569). The errors are those of [`Hub::send_job_command`].
    pub(crate) fn reserve_job_command_on(
        &self,
        agent: &AgentId,
        connection: ConnectionId,
        report: &Arc<CapabilitiesReport>,
        signed_job: String,
    ) -> Result<Reservation, SendError> {
        self.job_command(agent, Some((connection, report)), signed_job)
    }

    /// Encodes and judges a job command and reserves its place on the queue.
    fn job_command(
        &self,
        agent: &AgentId,
        connection: Option<(ConnectionId, &Arc<CapabilitiesReport>)>,
        signed_job: String,
    ) -> Result<Reservation, SendError> {
        let number = self.0.next_command.fetch_add(1, Ordering::Relaxed);
        let command_id = format!("c-{number}");
        // Encoded outside the lock; an oversized frame is refused before the connection is looked at.
        let frame = ServerMessage::JobCommand {
            command_id: command_id.clone(),
            signed_job: Some(signed_job),
        }
        .encode()
        // Serializing two strings fails only by the size limit; any other error is refused alike.
        .map_err(|e| SendError::TooLarge { source: Some(e) })?;
        if frame.len() + WIDEST_COMMAND_ID_LEN.saturating_sub(command_id.len())
            > MAX_CONTROL_MESSAGE_LEN
        {
            return Err(SendError::TooLarge { source: None });
        }
        let (connection, _, permit) = self.reserve_frame(agent, connection)?;
        Ok(Reservation {
            permit,
            frame,
            delivery: Delivery {
                connection,
                command_id,
            },
        })
    }

    /// Queues a `logUploadCommand` on `agent`'s current connection, the way a job command is
    /// queued: it does not wait and writes nothing itself, and `Ok` names the connection whose
    /// queue took the frame (queued, not written or read). The command has no answer that
    /// settles it, so its caller sends it again until the agent answers (ADR-508 item 4). The
    /// errors are those of [`Hub::send_job_command`]; `TooLarge` means the frame cannot be
    /// encoded within the control message limit.
    pub fn send_log_upload_command(
        &self,
        agent: &AgentId,
        job_id: &JobId,
        generation: u64,
    ) -> Result<ConnectionId, SendError> {
        let frame = ServerMessage::LogUploadCommand {
            job_id: job_id.clone(),
            generation,
        }
        .encode()
        .map_err(|e| SendError::TooLarge { source: Some(e) })?;
        self.queue_frame(agent, frame)
            .map(|(connection, _)| connection)
    }

    /// Queues a `cancelCommand` on `agent`'s current connection, as
    /// [`Hub::send_log_upload_command`] does: unsigned, not answered, and sent again by its
    /// caller until the job ends (ADR-568). `Ok` also gives the number of
    /// [`Hub::wake_cancels_for`] calls made before the frame was queued: a wake with a higher
    /// number came after it.
    pub fn send_cancel_command(
        &self,
        agent: &AgentId,
        job_id: &JobId,
    ) -> Result<(ConnectionId, u64), SendError> {
        let frame = ServerMessage::CancelCommand {
            job_id: job_id.clone(),
        }
        .encode()
        .map_err(|e| SendError::TooLarge { source: Some(e) })?;
        self.queue_frame(agent, frame)
    }

    /// Has the cancel task pass at once. A wake with nobody waiting is kept for the next wait.
    pub(crate) fn wake_cancels(&self) {
        self.0.cancels.notify_one();
    }

    /// [`Hub::wake_cancels`] when `agent`'s cancel requests have to go again: its `reconcile`
    /// was applied, or a job frame was queued that a cancel queued before it cannot reach. Call
    /// it after the reconcile has committed or the frame has been queued: what counts as sent
    /// before is what was queued before this call.
    pub(crate) fn wake_cancels_for(&self, agent: &AgentId) {
        {
            let mut state = self.0.lock();
            state.cancel_epoch += 1;
            // The counter only rises, so this replaces an entry with a lower number.
            let epoch = state.cancel_epoch;
            state.resend.insert(agent.clone(), epoch);
        }
        self.wake_cancels();
    }

    /// Resolves at the next wake, with the agents whose cancel requests are to go again since the
    /// last one: those sent before the agent's number (see [`Hub::send_cancel_command`]).
    pub(crate) async fn cancel_wake(&self) -> HashMap<AgentId, u64> {
        self.0.cancels.notified().await;
        std::mem::take(&mut self.0.lock().resend)
    }

    /// Calls `send` for each of `items` in order, and returns the ones it settled, with its
    /// result: an `Ok` or a `TooLarge`. An agent whose queue is full or which has no current
    /// connection (`Busy`, `NotConnected`) gets nothing more from the call, so its later items keep
    /// their place and the other agents' items are still sent. `stopped` is asked before each send,
    /// and ends the call.
    pub(crate) fn send_in_order<T, R>(
        items: Vec<T>,
        agent_of: impl Fn(&T) -> &AgentId,
        stopped: impl Fn() -> bool,
        mut send: impl FnMut(&T) -> Result<R, SendError>,
    ) -> Vec<(T, Result<R, SendError>)> {
        let mut settled = Vec::new();
        let mut skipped: HashSet<AgentId> = HashSet::new();
        for item in items {
            if stopped() {
                break;
            }
            if skipped.contains(agent_of(&item)) {
                continue;
            }
            match send(&item) {
                Err(SendError::Busy | SendError::NotConnected) => {
                    skipped.insert(agent_of(&item).clone());
                }
                result => settled.push((item, result)),
            }
        }
        settled
    }

    /// Puts an encoded frame on the agent's current connection's outbound queue, and says which
    /// connection took it and what [`State::cancel_epoch`] was before the frame was queued.
    fn queue_frame(
        &self,
        agent: &AgentId,
        frame: String,
    ) -> Result<(ConnectionId, u64), SendError> {
        let (connection, epoch, permit) = self.reserve_frame(agent, None)?;
        permit.send(frame);
        Ok((connection, epoch))
    }

    /// Takes a place on the agent's current connection's outbound queue, and says which
    /// connection gave it, with [`State::cancel_epoch`] read under the same lock. With `expected`,
    /// only while that is the current connection.
    fn reserve_frame(
        &self,
        agent: &AgentId,
        expected: Option<(ConnectionId, &Arc<CapabilitiesReport>)>,
    ) -> Result<(ConnectionId, u64, mpsc::OwnedPermit<String>), SendError> {
        let state = self.0.lock();
        if state.tasks.is_none() {
            return Err(SendError::NotConnected);
        }
        let handle = state.current.get(agent).ok_or(SendError::NotConnected)?;
        let superseded = expected.is_some_and(|(id, report)| {
            id != handle.id
                || !handle
                    .capabilities
                    .as_ref()
                    .is_some_and(|latest| Arc::ptr_eq(latest, report))
        });
        if handle.close.is_none() || superseded {
            return Err(SendError::NotConnected);
        }
        match handle.outbound.clone().try_reserve_owned() {
            Ok(permit) => Ok((handle.id, state.cancel_epoch, permit)),
            Err(TrySendError::Full(_)) => Err(SendError::Busy),
            Err(TrySendError::Closed(_)) => Err(SendError::NotConnected),
        }
    }

    /// The receiver of the inbox, to the first caller only: every message of an agent except a
    /// heartbeat arrives on it, in the order it was read. Until it is taken, and once it is
    /// dropped, such messages are dropped.
    pub fn inbox(&self) -> Option<mpsc::Receiver<Inbound>> {
        let mut state = self.0.lock();
        if state.inbox.is_some() {
            return None;
        }
        let (sender, receiver) = mpsc::channel(INBOX_CAPACITY);
        state.inbox = Some(sender);
        Some(receiver)
    }

    /// The inbox's sender while someone holds its receiver.
    pub(crate) fn inbox_sender(&self) -> Option<mpsc::Sender<Inbound>> {
        let state = self.0.lock();
        state.inbox.clone().filter(|sender| !sender.is_closed())
    }

    /// The agents that have a current connection, with its number.
    pub fn connected(&self) -> Vec<(AgentId, ConnectionId)> {
        let state = self.0.lock();
        state
            .current
            .iter()
            .map(|(agent, handle)| (agent.clone(), handle.id))
            .collect()
    }

    /// Whether each of `agents`, in their order, has a current connection, all read at one time.
    pub(crate) fn are_connected(&self, agents: &[AgentId]) -> Vec<bool> {
        let state = self.0.lock();
        agents
            .iter()
            .map(|agent| state.current.contains_key(agent))
            .collect()
    }

    /// Records `report` as the latest capabilities report of connection `connection` of `agent`,
    /// and says whether it was recorded: nothing is recorded for a connection that is not the
    /// agent's current one.
    pub(crate) fn set_capabilities(
        &self,
        agent: &AgentId,
        connection: ConnectionId,
        report: Arc<CapabilitiesReport>,
    ) -> bool {
        let mut state = self.0.lock();
        match state.current.get_mut(agent) {
            Some(handle) if handle.id == connection => {
                handle.capabilities = Some(report);
                true
            }
            _ => false,
        }
    }

    /// The current connections that have sent a capabilities report, with the latest one.
    pub fn reports(&self) -> Vec<(AgentId, ConnectionId, Arc<CapabilitiesReport>)> {
        let state = self.0.lock();
        state
            .current
            .iter()
            .filter_map(|(agent, handle)| {
                let report = handle.capabilities.clone()?;
                Some((agent.clone(), handle.id, report))
            })
            .collect()
    }

    /// The database's time, in seconds since the epoch, at which connection `connection` of
    /// `agent` began (the stamp written before it registered): every delivery acknowledged on it
    /// is later. `None` when it is not the agent's current connection, or its stamp failed.
    pub(crate) fn connected_since(&self, agent: &AgentId, connection: ConnectionId) -> Option<f64> {
        let state = self.0.lock();
        state
            .current
            .get(agent)
            .filter(|handle| handle.id == connection)
            .and_then(|handle| handle.since)
    }

    /// The stop flag, which turns true when the stop begins.
    pub(crate) fn stopping(&self) -> watch::Receiver<bool> {
        self.0.stopping.subscribe()
    }

    /// Removes the entry of connection `id` of `agent`, and says whether it was the agent's
    /// current one: a replaced connection finds the entry of its successor and removes nothing.
    pub(crate) fn leave(&self, agent: &AgentId, id: ConnectionId) -> bool {
        let mut state = self.0.lock();
        match state.current.get(agent) {
            Some(handle) if handle.id == id => {
                state.current.remove(agent);
                true
            }
            _ => false,
        }
    }

    /// Begins the stop: every session task is told, no further connection registers or is
    /// adopted, and the tasks are handed to the caller to wait for and abort. Called a second
    /// time it returns an empty set.
    pub(crate) fn begin_stop(&self) -> JoinSet<()> {
        let mut state = self.0.lock();
        let tasks = state.tasks.take();
        self.0.stopping.send_replace(true);
        tasks.unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> AgentId {
        AgentId(name.to_owned())
    }

    // ADR-520 item 4: a connection's start is known only while it is the agent's current one.
    #[test]
    fn a_connections_start_is_given_only_for_the_current_connection_that_has_one() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let first = hub.register_since(&a, Some(10.5)).unwrap().id;
        assert_eq!(hub.connected_since(&a, first), Some(10.5));
        let second = hub.register_since(&a, Some(20.25)).unwrap().id;
        assert_eq!(hub.connected_since(&a, first), None);
        assert_eq!(hub.connected_since(&a, second), Some(20.25));
        let unstamped = hub.register_since(&b, None).unwrap().id;
        assert_eq!(hub.connected_since(&b, unstamped), None);
        assert!(hub.leave(&a, second));
        assert_eq!(hub.connected_since(&a, second), None);
    }

    #[test]
    fn a_newer_connection_replaces_the_older_with_one_close_instruction() {
        let hub = Hub::new();
        let a = agent("a");
        let first = hub.register(&a).unwrap();
        let mut first_close = first.close;
        first_close.try_recv().unwrap_err();
        let second = hub.register(&a).unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(first_close.try_recv(), Ok(CLOSE_CODE_REPLACED));
        assert_eq!(hub.connected().len(), 1);
    }

    #[test]
    fn a_replaced_connection_leaves_nothing_and_the_current_one_leaves_its_entry() {
        let hub = Hub::new();
        let a = agent("a");
        let first = hub.register(&a).unwrap();
        let second = hub.register(&a).unwrap();
        assert!(!hub.leave(&a, first.id));
        assert_eq!(hub.connected().len(), 1, "the successor's entry is kept");
        assert!(hub.leave(&a, second.id));
        assert_eq!(hub.connected().len(), 0);
        assert!(!hub.leave(&a, second.id), "a second leave removes nothing");
    }

    #[test]
    fn are_connected_answers_for_each_agent_asked_about_in_order() {
        let hub = Hub::new();
        let (a, b, c) = (agent("a"), agent("b"), agent("c"));
        let _a = hub.register(&a).unwrap();
        let _c = hub.register(&c).unwrap();
        assert_eq!(
            hub.are_connected(&[c, b, a]),
            [true, false, true],
            "c, b, a"
        );
    }

    #[test]
    fn agents_do_not_replace_each_other() {
        let hub = Hub::new();
        let mut one = hub.register(&agent("a")).unwrap().close;
        let two = hub.register(&agent("b")).unwrap();
        one.try_recv().unwrap_err();
        assert_eq!(hub.connected().len(), 2);
        assert!(hub.leave(&agent("b"), two.id));
    }

    #[tokio::test]
    async fn after_the_stop_began_nothing_registers_and_a_late_session_is_dropped_unrun() {
        let hub = Hub::new();
        let a = agent("a");
        let first = hub.register(&a).unwrap();
        let mut stopping = first.stopping;
        assert!(!*stopping.borrow());
        let tasks = hub.begin_stop();
        assert!(*stopping.borrow_and_update());
        assert_eq!(hub.register(&a).err(), Some(Stopping));

        let (ran, was_run) = oneshot::channel::<()>();
        hub.adopt(async move {
            let _ = ran.send(());
        });
        assert!(
            was_run.await.is_err(),
            "the session was dropped, so its sender is gone"
        );
        assert!(tasks.is_empty());
        assert!(hub.begin_stop().is_empty());
    }

    #[tokio::test]
    async fn an_adopted_session_runs_in_the_set_the_stop_returns() {
        let hub = Hub::new();
        let (release, held) = oneshot::channel::<()>();
        hub.adopt(async move {
            let _ = held.await;
        });
        let mut tasks = hub.begin_stop();
        assert_eq!(tasks.len(), 1);
        let _ = release.send(());
        tasks.join_next().await.unwrap().unwrap();
    }

    // ----- the queues (ADR-468 item 12)

    /// The text of the frame for `signed_job` with the command ID `c-1`.
    fn frame_len(signed_job: &str) -> usize {
        ServerMessage::JobCommand {
            command_id: "c-1".to_owned(),
            signed_job: Some(signed_job.to_owned()),
        }
        .encode()
        .unwrap()
        .len()
    }

    // D1
    #[test]
    fn a_frame_is_judged_with_the_widest_command_id_so_the_counter_does_not_change_the_verdict() {
        // The frame that is exactly 128 KiB with the widest ID (`c-` and the 20 digits of
        // `u64::MAX`) is the longest one accepted, however small the counter is.
        let widest = format!("c-{}", u64::MAX);
        assert_eq!(widest.len(), WIDEST_COMMAND_ID_LEN);
        let with_widest = |signed_job: &str| {
            ServerMessage::JobCommand {
                command_id: widest.clone(),
                signed_job: Some(signed_job.to_owned()),
            }
            .encode()
            .unwrap()
            .len()
        };
        let fits = "x".repeat(MAX_CONTROL_MESSAGE_LEN - with_widest(""));
        assert_eq!(with_widest(&fits), MAX_CONTROL_MESSAGE_LEN);
        assert_eq!(
            frame_len(&fits),
            MAX_CONTROL_MESSAGE_LEN - (widest.len() - "c-1".len())
        );
        let hub = Hub::new();
        let a = agent("a");
        // Nobody is connected: the size is judged first. The first call has the ID `c-1`, and
        // one byte more is too large although that frame would fit with this ID.
        assert!(frame_len(&format!("{fits}xxxxx")) <= MAX_CONTROL_MESSAGE_LEN);
        assert!(matches!(
            hub.send_job_command(&a, format!("{fits}x")),
            Err(SendError::TooLarge { .. })
        ));
        assert!(matches!(
            hub.send_job_command(&a, fits.clone()),
            Err(SendError::NotConnected)
        ));
        let mut reg = hub.register(&a).unwrap();
        assert!(matches!(
            hub.send_job_command(&a, format!("{fits}x")),
            Err(SendError::TooLarge { .. })
        ));
        assert!(
            reg.outbound.try_recv().is_err(),
            "the connection is untouched"
        );
        hub.send_job_command(&a, fits).unwrap();
        assert_eq!(
            reg.outbound.try_recv().unwrap().len(),
            MAX_CONTROL_MESSAGE_LEN - (widest.len() - "c-4".len())
        );
    }

    // D2, D3
    #[test]
    fn nothing_is_queued_for_an_absent_or_closing_connection() {
        let hub = Hub::new();
        let a = agent("a");
        assert!(matches!(
            hub.send_job_command(&a, "j".to_owned()),
            Err(SendError::NotConnected)
        ));
        // The close instruction has been taken.
        let reg = hub.register(&a).unwrap();
        assert!(hub.close_agent(&a, 4002));
        assert!(matches!(
            hub.send_job_command(&a, "j".to_owned()),
            Err(SendError::NotConnected)
        ));
        drop(reg);
        // The task's receiver is gone.
        let reg = hub.register(&a).unwrap();
        let Registration { outbound, .. } = reg;
        drop(outbound);
        assert!(matches!(
            hub.send_job_command(&a, "j".to_owned()),
            Err(SendError::NotConnected)
        ));
        // The stop has begun.
        let _reg = hub.register(&agent("b")).unwrap();
        let _tasks = hub.begin_stop();
        assert!(matches!(
            hub.send_job_command(&agent("b"), "j".to_owned()),
            Err(SendError::NotConnected)
        ));
    }

    // D4
    #[test]
    fn the_seventeenth_waiting_frame_is_busy_until_one_is_taken() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        for _ in 0..OUTBOUND_CAPACITY {
            hub.send_job_command(&a, "j".to_owned()).unwrap();
        }
        assert!(matches!(
            hub.send_job_command(&a, "j".to_owned()),
            Err(SendError::Busy)
        ));
        reg.outbound.try_recv().unwrap();
        hub.send_job_command(&a, "j".to_owned()).unwrap();
    }

    #[test]
    fn a_log_upload_command_shares_the_job_commands_queue_and_names_its_connection() {
        let hub = Hub::new();
        let a = agent("a");
        let job = JobId("0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f".to_owned());
        assert!(matches!(
            hub.send_log_upload_command(&a, &job, 3),
            Err(SendError::NotConnected)
        ));
        let mut reg = hub.register(&a).unwrap();
        hub.send_job_command(&a, "j".to_owned()).unwrap();
        assert_eq!(hub.send_log_upload_command(&a, &job, 3).unwrap(), reg.id);
        let first = reg.outbound.try_recv().unwrap();
        assert!(matches!(
            ServerMessage::decode(&first),
            Ok(ServerMessage::JobCommand { .. })
        ));
        let second = reg.outbound.try_recv().unwrap();
        assert_eq!(
            ServerMessage::decode(&second).unwrap(),
            ServerMessage::LogUploadCommand {
                job_id: job.clone(),
                generation: 3
            }
        );
        // The queue is the job commands' queue: it takes OUTBOUND_CAPACITY frames in all.
        for _ in 0..OUTBOUND_CAPACITY {
            hub.send_log_upload_command(&a, &job, 3).unwrap();
        }
        assert!(matches!(
            hub.send_log_upload_command(&a, &job, 3),
            Err(SendError::Busy)
        ));
        assert!(matches!(
            hub.send_job_command(&a, "j".to_owned()),
            Err(SendError::Busy)
        ));
        // A newer connection is the one that is named.
        let newer = hub.register(&a).unwrap();
        assert_eq!(hub.send_log_upload_command(&a, &job, 3).unwrap(), newer.id);
    }

    #[test]
    fn items_are_sent_in_order_and_an_agent_that_is_busy_or_gone_is_skipped_for_the_rest() {
        let item = |name: &str, n: u32| (agent(name), n);
        let items = vec![
            item("a", 1),
            item("b", 1),
            item("a", 2),
            item("c", 1),
            item("b", 2),
            item("c", 2),
        ];
        let mut calls = Vec::new();
        let settled = Hub::send_in_order(
            items,
            |item| &item.0,
            || false,
            |item| {
                calls.push((item.0.0.clone(), item.1));
                match (item.0.0.as_str(), item.1) {
                    ("a", 1) => Err(SendError::Busy),
                    ("b", 2) => Err(SendError::TooLarge { source: None }),
                    ("c", 1) => Err(SendError::NotConnected),
                    _ => Ok(item.1),
                }
            },
        );
        // `a` is skipped after its Busy, `c` after its NotConnected; `b` goes on after TooLarge.
        let called: Vec<_> = calls.iter().map(|(a, n)| (a.as_str(), *n)).collect();
        assert_eq!(called, [("a", 1), ("b", 1), ("c", 1), ("b", 2)]);
        let kinds: Vec<_> = settled
            .into_iter()
            .map(|(item, result)| (item.0.0, item.1, result))
            .collect();
        assert!(
            matches!(
                kinds.as_slice(),
                [
                    (b1, 1, Ok(1)),
                    (b2, 2, Err(SendError::TooLarge { .. })),
                ] if b1 == "b" && b2 == "b"
            ),
            "{kinds:?}"
        );
        let none = Hub::send_in_order(
            vec![item("a", 1)],
            |item| &item.0,
            || true,
            |_| Ok::<_, SendError>(0),
        );
        assert!(none.is_empty(), "a stop ends the call before any send");
    }

    // D5, D6, D12
    #[test]
    fn deliveries_name_the_connection_and_carry_unique_ids_in_call_order() {
        let hub = Hub::new();
        let (a, b) = (agent("a"), agent("b"));
        let mut reg_a = hub.register(&a).unwrap();
        let mut reg_b = hub.register(&b).unwrap();
        let first = hub.send_job_command(&a, "one".to_owned()).unwrap();
        assert_eq!(first.command_id, "c-1");
        assert_eq!(first.connection, reg_a.id);
        // A failed call consumes its number.
        assert!(matches!(
            hub.send_job_command(&agent("nobody"), "x".to_owned()),
            Err(SendError::NotConnected)
        ));
        let second = hub.send_job_command(&b, "two".to_owned()).unwrap();
        assert_eq!(second.command_id, "c-3", "the number is hub-wide");
        assert_eq!(second.connection, reg_b.id);
        let third = hub.send_job_command(&a, "three".to_owned()).unwrap();
        let ids: Vec<String> = [&first, &second, &third]
            .iter()
            .map(|d| d.command_id.clone())
            .collect();
        assert_eq!(ids, ["c-1", "c-3", "c-4"]);
        // The wire order of one agent is the order of the calls.
        let wire = |text: String| match ServerMessage::decode(&text).unwrap() {
            ServerMessage::JobCommand {
                command_id,
                signed_job,
            } => (command_id, signed_job.unwrap()),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            wire(reg_a.outbound.try_recv().unwrap()),
            ("c-1".to_owned(), "one".to_owned())
        );
        assert_eq!(
            wire(reg_a.outbound.try_recv().unwrap()),
            ("c-4".to_owned(), "three".to_owned())
        );
        assert_eq!(
            wire(reg_b.outbound.try_recv().unwrap()),
            ("c-3".to_owned(), "two".to_owned())
        );
    }

    // D7
    #[test]
    fn a_frame_queued_before_a_replacement_stays_with_the_replaced_connection() {
        let hub = Hub::new();
        let a = agent("a");
        let mut old = hub.register(&a).unwrap();
        hub.send_job_command(&a, "j".to_owned()).unwrap();
        let mut new = hub.register(&a).unwrap();
        assert!(
            new.outbound.try_recv().is_err(),
            "nothing moves to the successor"
        );
        let delivery = hub.send_job_command(&a, "k".to_owned()).unwrap();
        assert_eq!(delivery.connection, new.id);
        new.outbound.try_recv().unwrap();
        // The old task never writes what it still holds (its close instruction comes first), and
        // its queue has no sender left once the entry is replaced.
        old.outbound.try_recv().unwrap();
        assert!(matches!(
            old.outbound.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    // C10 (the hub's half)
    #[test]
    fn close_agent_gives_its_instruction_once_and_keeps_the_entry() {
        let hub = Hub::new();
        let a = agent("a");
        assert!(!hub.close_agent(&a, 4002), "no entry");
        let mut reg = hub.register(&a).unwrap();
        assert!(hub.close_agent(&a, 4002));
        assert_eq!(reg.close.try_recv(), Ok(4002));
        assert!(!hub.close_agent(&a, 4002), "already instructed");
        assert_eq!(hub.connected(), vec![(a.clone(), reg.id)]);
        // A later connection is not told by the earlier instruction.
        let mut next = hub.register(&a).unwrap();
        next.close.try_recv().unwrap_err();
    }

    #[test]
    fn close_agent_refuses_a_code_that_is_not_the_servers_own() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        for code in [1000, 1005, 1006, 1015, 4000, 4004, 0, u16::MAX] {
            assert!(!hub.close_agent(&a, code), "code {code}");
        }
        assert!(reg.close.try_recv().is_err(), "nobody was told");
        for code in [1001, 1002, 1003, 1009, 4001, 4002, 4003] {
            let mut reg = hub.register(&a).unwrap();
            assert!(hub.close_agent(&a, code), "code {code}");
            assert_eq!(reg.close.try_recv(), Ok(code));
        }
    }

    // E1
    #[test]
    fn the_inbox_goes_to_the_first_caller_only() {
        let hub = Hub::new();
        assert!(
            hub.inbox_sender().is_none(),
            "untaken: dropped, not buffered"
        );
        let receiver = hub.inbox().expect("the first call");
        assert!(hub.inbox().is_none());
        assert!(hub.inbox_sender().is_some());
        drop(receiver);
        assert!(hub.inbox().is_none(), "never handed out again");
        assert!(
            hub.inbox_sender().is_none(),
            "a dropped receiver takes nothing"
        );
    }

    // B6, B7: whether a connection that ends was the agent's current one is decided by `leave`,
    // at the moment it leaves.
    #[test]
    fn leave_says_current_for_a_connection_that_ended_before_its_successor_registered() {
        let hub = Hub::new();
        let a = agent("a");
        let first = hub.register(&a).unwrap();
        assert!(hub.leave(&a, first.id), "B6: it ended on its own");
        let second = hub.register(&a).unwrap();
        assert!(hub.leave(&a, second.id));

        // B7: the pass told it to close, and a successor registered before it left.
        let closed = hub.register(&a).unwrap();
        assert!(hub.close_agent(&a, 4002));
        let successor = hub.register(&a).unwrap();
        assert!(!hub.leave(&a, closed.id));
        assert!(hub.leave(&a, successor.id));
    }

    // Store case E22: the ack slot
    #[test]
    fn the_ack_slot_holds_the_highest_number_asked_and_only_for_the_current_open_connection() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        assert_eq!(*reg.ack.borrow(), 0, "nothing is owed at connect");
        assert!(hub.ack_events(&a, reg.id, 3));
        assert!(hub.ack_events(&a, reg.id, 2), "asked, and the slot keeps 3");
        assert_eq!(*reg.ack.borrow_and_update(), 3);
        // A repeat of an acknowledged number still wakes the task, and never lowers the slot.
        assert!(hub.ack_events(&a, reg.id, 2));
        assert!(reg.ack.has_changed().unwrap());
        assert_eq!(*reg.ack.borrow_and_update(), 3);
        assert!(hub.ack_events(&a, reg.id, 5));
        assert!(reg.ack.has_changed().unwrap());
        assert_eq!(*reg.ack.borrow_and_update(), 5);
        // Another agent's connection, and one that does not exist, are not this one.
        assert!(!hub.ack_events(&agent("b"), reg.id, 9));
        // The close instruction was given: nothing more is acknowledged on it.
        assert!(hub.close_agent(&a, 4002));
        assert!(!hub.ack_events(&a, reg.id, 9));
        assert_eq!(*reg.ack.borrow(), 5);
    }

    // Store case E11, E22
    #[test]
    fn a_replaced_or_departed_connection_is_neither_acknowledged_nor_closed_and_its_successor_is_spared()
     {
        let hub = Hub::new();
        let a = agent("a");
        let first = hub.register(&a).unwrap();
        let mut second = hub.register(&a).unwrap();
        assert!(
            !hub.ack_events(&a, first.id, 1),
            "replaced between store and ack"
        );
        assert!(!hub.close_connection(&a, first.id, 1002));
        assert!(
            second.close.try_recv().is_err(),
            "the successor was not told"
        );
        assert_eq!(*second.ack.borrow(), 0);
        assert!(hub.ack_events(&a, second.id, 1));
        assert!(hub.close_connection(&a, second.id, 1002));
        assert_eq!(second.close.try_recv(), Ok(1002));
        assert!(!hub.close_connection(&a, second.id, 1002), "told once");
        // It leaves: neither call reaches anything.
        assert!(hub.leave(&a, second.id));
        assert!(!hub.ack_events(&a, second.id, 2));
        assert!(!hub.close_connection(&a, second.id, 1002));
    }

    // Store case E22
    #[test]
    fn close_connection_refuses_a_code_that_is_not_the_servers_own_and_a_stop_ends_the_acks() {
        let hub = Hub::new();
        let a = agent("a");
        let mut reg = hub.register(&a).unwrap();
        for code in [1000, 1005, 1006, 1015, 4000, 0] {
            assert!(!hub.close_connection(&a, reg.id, code), "code {code}");
        }
        reg.close.try_recv().unwrap_err();
        let _tasks = hub.begin_stop();
        assert!(!hub.ack_events(&a, reg.id, 1), "the stop has begun");
    }
}
