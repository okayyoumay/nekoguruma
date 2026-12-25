//! What a task that repeats an unanswered command to the agents remembers: where each item was
//! last sent, so that it is sent again after a lease, or at once on a newer connection of its agent
//! (design 5.3; ADR-508, ADR-568). The memory is one process's: after a restart of the server it is
//! empty.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use shared_proto::AgentId;

use crate::hub::ConnectionId;

/// The items sent within one lease, each with the agent and the connection that took it.
#[derive(Debug)]
pub(crate) struct Sent<K>(HashMap<K, (AgentId, ConnectionId, Instant)>);

impl<K> Default for Sent<K> {
    fn default() -> Sent<K> {
        Sent(HashMap::new())
    }
}

impl<K: Clone + Eq + Hash> Sent<K> {
    /// Forgets what was sent `lease` or longer before `at`.
    pub(crate) fn expire(&mut self, at: Instant, lease: Duration) {
        self.0
            .retain(|_, (_, _, when)| at.duration_since(*when) < lease);
    }

    /// The items whose agent has a newer connection than the one they were sent on.
    pub(crate) fn replaced(&self, connections: &HashMap<AgentId, ConnectionId>) -> Vec<K> {
        self.0
            .iter()
            .filter(|(_, (agent, connection, _))| {
                connections.get(agent).is_some_and(|now| now != connection)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// The items that were sent on their agent's current connection.
    pub(crate) fn on_current(&self, connections: &HashMap<AgentId, ConnectionId>) -> Vec<K> {
        self.0
            .iter()
            .filter(|(_, (agent, connection, _))| connections.get(agent) == Some(connection))
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Remembers that `connection` of `agent` took `key` at `at`.
    pub(crate) fn record(&mut self, key: K, agent: AgentId, connection: ConnectionId, at: Instant) {
        self.0.insert(key, (agent, connection, at));
    }

    pub(crate) fn forget(&mut self, key: &K) {
        self.0.remove(key);
    }

    /// Forgets everything sent to `agent`.
    pub(crate) fn forget_agent(&mut self, agent: &AgentId) {
        self.0.retain(|_, (to, _, _)| to != agent);
    }
}
