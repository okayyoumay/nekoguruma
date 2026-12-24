//! `GET /api/v1/agents`: the agents an operator may operate (design 6.6, 13.3; ADR-463,
//! ADR-469), behind the operator session.
//!
//! One statement reads the agents of the caller's tenant that are not revoked and whose
//! allow-list names the caller; the list is the whole authorization, so no role is asked for.
//! They are ordered by display name, then ID, and not paged. `online` is this process's own
//! knowledge: true while the hub holds a control connection of the agent. `capabilities` is the
//! report the delivery queue last stored (ADR-521 item 5), which may come from an earlier
//! connection, and is left out until one has been stored. Nothing is written.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::db;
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
    " ORDER BY a.display_name, a.id"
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
}

impl Agents {
    pub fn new(pool: PgPool, hub: Hub) -> Agents {
        Agents(Arc::new(Inner {
            pool,
            hub,
            gates: std::array::from_fn(|_| Mutex::new(None)),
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
}

/// The `Agent` of a row, with `online` as the hub has it.
fn document(row: AgentRow, online: bool) -> Value {
    let (id, display_name, mode, allow_remote, preset, capabilities) = row;
    let mut agent = json!({
        "agentId": id,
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
}

/// `GET /api/v1/agents`: 200 with the caller's agents, an empty array when there are none.
pub async fn list(
    State(agents): State<Agents>,
    Extension(operator): Extension<SessionOperator>,
) -> Response {
    let inner = &*agents.0;
    match inner.read(&operator).await {
        Ok(rows) => {
            // Read after the rows, so that the answer is as late as it can be.
            let connected: HashSet<String> = inner
                .hub
                .connected()
                .into_iter()
                .map(|(agent, _)| agent.0)
                .collect();
            let listed = rows
                .into_iter()
                .map(|row| {
                    let online = connected.contains(&row.0);
                    document(row, online)
                })
                .collect();
            ok_json(Value::Array(listed))
        }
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
