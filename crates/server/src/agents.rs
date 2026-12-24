//! `GET /api/v1/agents`: the agents an operator may operate (design 6.6, 13.3; ADR-463,
//! ADR-469), behind the operator session.
//!
//! One statement reads the agents of the caller's tenant that are not revoked and whose
//! allow-list names the caller; the list is the whole authorization, so no role is asked for.
//! They are ordered by display name in byte order (code-point order of UTF-8), whatever the
//! database's collation, then ID, and not paged. `online` is this process's own knowledge: true
//! while the hub holds a control connection of the agent. `capabilities` is the report the
//! delivery queue last stored (ADR-521 item 5), which may come from an earlier connection. It is
//! left out until one has been stored, and when the stored value does not read as a report, which
//! is logged. Nothing is written.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use shared_proto::{AgentId, CapabilitiesReport};
use sqlx::PgPool;

use crate::db;
use crate::health::may_log;
use crate::hub::Hub;
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::database_failure;

/// The route's path.
pub const PATH: &str = "/api/v1/agents";
/// A failure is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The read: `$1` the tenant, `$2` the operator.
const LIST_SQL: &str = concat!(
    "SELECT a.id::text, a.display_name, a.mode, a.allow_remote, a.preset, \
     CASE WHEN a.capabilities_at IS NOT NULL THEN a.capabilities END \
     FROM agents a \
     WHERE a.tenant_id = $1::uuid AND a.revoked_at IS NULL AND ",
    db::on_allow_list!("a.tenant_id", "a.id", "$2::uuid"),
    " ORDER BY a.display_name COLLATE \"C\", a.id"
);

/// What the read returns: the ID, the display name, the mode, whether remote use is allowed, the
/// preset and the stored capabilities report.
type AgentRow = (String, String, String, bool, String, Option<Value>);

/// The route's state: the pool, the hub and the log gates of this router.
#[derive(Clone)]
pub struct Agents(Arc<Inner>);

impl fmt::Debug for Agents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agents").finish_non_exhaustive()
    }
}

struct Inner {
    pool: PgPool,
    hub: Hub,
    /// Unavailable, then internal.
    gates: [Mutex<Option<Instant>>; 2],
    /// A stored capabilities report that does not read.
    unreadable_report: Mutex<Option<Instant>>,
}

impl Agents {
    pub fn new(pool: PgPool, hub: Hub) -> Agents {
        Agents(Arc::new(Inner {
            pool,
            hub,
            gates: std::array::from_fn(|_| Mutex::new(None)),
            unreadable_report: Mutex::new(None),
        }))
    }
}

impl Inner {
    async fn read(&self, operator: &SessionOperator) -> Result<Vec<AgentRow>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        db::statement_timeouts(&mut tx).await?;
        sqlx::query_as(LIST_SQL)
            .bind(&operator.tenant_id)
            .bind(&operator.operator_id)
            .fetch_all(&mut *tx)
            .await
    }

    /// The stored report of `agent` as the report type writes it, or `None` when it does not
    /// read as one (logged), so that no other stored shape is served.
    fn report(&self, agent: &AgentId, stored: Value) -> Option<Value> {
        match serde_json::from_value::<CapabilitiesReport>(stored).and_then(serde_json::to_value) {
            Ok(report) => Some(report),
            Err(error) => {
                if may_log(&self.unreadable_report, Instant::now(), LOG_EVERY) {
                    tracing::warn!(
                        agent_id = %agent.0,
                        error = %error,
                        "a stored capabilities report does not read; it is left out"
                    );
                }
                None
            }
        }
    }

    /// The `Agent` documents of `rows`, in their order.
    fn documents(&self, mut rows: Vec<AgentRow>) -> Vec<Value> {
        let ids: Vec<AgentId> = rows
            .iter_mut()
            .map(|row| AgentId(std::mem::take(&mut row.0)))
            .collect();
        let online = self.hub.are_connected(&ids);
        rows.into_iter()
            .zip(ids)
            .zip(online)
            .map(|((row, id), online)| {
                let (_, display_name, mode, allow_remote, preset, capabilities) = row;
                let capabilities = capabilities.and_then(|stored| self.report(&id, stored));
                let mut agent = json!({
                    "agentId": id.0,
                    "displayName": display_name,
                    "online": online,
                    "mode": mode,
                    "allowRemote": allow_remote,
                    "preset": preset,
                });
                if let Some(capabilities) = capabilities {
                    agent["capabilities"] = capabilities;
                }
                agent
            })
            .collect()
    }
}

/// `GET /api/v1/agents`: 200 with the caller's agents, an empty array when there are none.
pub async fn list(
    State(agents): State<Agents>,
    Extension(operator): Extension<SessionOperator>,
) -> Response {
    let inner = &*agents.0;
    match inner.read(&operator).await {
        // The hub is asked after the rows are read, so that the answer is as late as it can be.
        Ok(rows) => ok_json(Value::Array(inner.documents(rows))),
        Err(error) => database_failure(
            &error,
            "agent list",
            ["Agents unavailable", "The request failed"],
            inner.gates.each_ref(),
            Instant::now(),
            LOG_EVERY,
        )
        .into_response(),
    }
}
