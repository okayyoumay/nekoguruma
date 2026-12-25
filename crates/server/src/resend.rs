//! What a task that repeats an unanswered command to the agents remembers: where each item was
//! last sent, so that it is sent again after a lease, or at once on a newer connection of its agent
//! (design 5.3; ADR-508, ADR-568). The memory is one process's: after a restart of the server it is
//! empty.
//!
//! A sender may also have everything an agent was sent before some event forgotten
//! ([`Sent::forget_agent_before`]). Each entry carries an epoch for that, a number that rises with
//! such events and is taken when the item is queued, so the order of the queueing and the event
//! decides, not the time the task learns of the event.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use shared_proto::AgentId;

use crate::hub::ConnectionId;

/// The items sent within one lease, each with the agent and the connection that took it.
#[derive(Debug)]
pub(crate) struct Sent<K>(HashMap<K, Entry>);

#[derive(Debug)]
struct Entry {
    agent: AgentId,
    connection: ConnectionId,
    at: Instant,
    epoch: u64,
}

impl<K> Default for Sent<K> {
    fn default() -> Sent<K> {
        Sent(HashMap::new())
    }
}

impl<K: Clone + Eq + Hash> Sent<K> {
    /// Forgets what was sent `lease` or longer before `at`.
    pub(crate) fn expire(&mut self, at: Instant, lease: Duration) {
        self.0
            .retain(|_, entry| at.duration_since(entry.at) < lease);
    }

    /// The items whose agent has a newer connection than the one they were sent on.
    pub(crate) fn replaced(&self, connections: &HashMap<AgentId, ConnectionId>) -> Vec<K> {
        self.0
            .iter()
            .filter(|(_, entry)| {
                connections
                    .get(&entry.agent)
                    .is_some_and(|now| *now != entry.connection)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// The items that were sent on their agent's current connection.
    pub(crate) fn on_current(&self, connections: &HashMap<AgentId, ConnectionId>) -> Vec<K> {
        self.0
            .iter()
            .filter(|(_, entry)| connections.get(&entry.agent) == Some(&entry.connection))
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Remembers that `connection` of `agent` took `key` at `at`, in `epoch`. A sender that never
    /// calls [`Sent::forget_agent_before`] gives 0.
    pub(crate) fn record(
        &mut self,
        key: K,
        agent: AgentId,
        connection: ConnectionId,
        at: Instant,
        epoch: u64,
    ) {
        let entry = Entry {
            agent,
            connection,
            at,
            epoch,
        };
        self.0.insert(key, entry);
    }

    pub(crate) fn forget(&mut self, key: &K) {
        self.0.remove(key);
    }

    /// Forgets what was sent to `agent` in an epoch lower than `epoch`.
    pub(crate) fn forget_agent_before(&mut self, agent: &AgentId, epoch: u64) {
        self.0
            .retain(|_, entry| entry.agent != *agent || entry.epoch >= epoch);
    }
}
