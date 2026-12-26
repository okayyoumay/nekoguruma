//! `POST /api/v1/jobs/{jobId}/on-site-approval-token`: the token with which an operator approves or
//! refuses, on the agent's device, a job that waits for on-site approval (design 6.3, 6.8,
//! ADR-559, ADR-562, ADR-580).
//!
//! The body, `{"decision":"approve"|"refuse"}`, names which of the two the token says. It is
//! judged before the job is looked up: a body that is not that object, or not sent as
//! `application/json`, is a 400 whatever the job. Then one statement reads the job of the caller's
//! tenant, and the first rule that applies answers: 404 when the tenant has no such job; 403
//! unless the job's agent is not revoked and its allow-list names the caller; 409
//! `NOT_AWAITING_APPROVAL` unless the job's confirmation level is `onSiteApproval`, it has not
//! started (`received`, `precheck` or `ready`), its start deadline has not been reached, no
//! approval is recorded for it and no cancel has been asked for it (ADR-569); 503 when the
//! process's instruction key is not the active one. The answer holds the signed envelope, its
//! expiry, [`LIFETIME_SECS`] after the database's time, and the port of the agent's loopback
//! listener, the registered one or [`DEFAULT_LOCAL_PORT`] (ADR-578). Nothing is written: issuing
//! has no audit row, the decision reported by the agent has.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use shared_proto::{
    APPROVAL_TOKEN_VERSION, AgentId, ApprovalToken, DEFAULT_LOCAL_PORT, JobId, OnSiteDecision,
    is_canonical_uuid,
};
use sqlx::PgPool;

use crate::db;
use crate::health::may_log;
use crate::instruction_key::InstructionKey;
use crate::jobs::{JobError, no_such_job, path_job_id};
use crate::operator_session::SessionOperator;
use crate::problem::Problem;
use crate::register::{bounded_body, json_strings};

/// The route's path.
pub const PATH: &str = "/api/v1/jobs/{jobId}/on-site-approval-token";
/// How long a token is accepted after its issue, in seconds (ADR-562).
pub const LIFETIME_SECS: u64 = 300;
/// A refusal for permission, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The read: `$1` the tenant, `$2` the operator, `$3` the job, `$4` the key's ID, `$5` the
/// lifetime in seconds.
const JOB_SQL: &str = concat!(
    "SELECT j.agent_id::text, a.revoked_at IS NULL AND ",
    db::on_allow_list!("j.tenant_id", "j.agent_id", "$2::uuid"),
    ", j.confirmation_level = 'onSiteApproval' AND j.state IN ('received', 'precheck', 'ready') \
         AND j.start_deadline > now() AND j.on_site_approved_at IS NULL \
         AND j.cancel_requested_at IS NULL, ",
    db::active_key!("$4"),
    ", floor(extract(epoch FROM now()))::bigint, \
     to_char(to_timestamp(floor(extract(epoch FROM now())) + $5::float8) AT TIME ZONE 'UTC', \
         'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     a.approval_port \
     FROM jobs j JOIN agents a ON a.id = j.agent_id \
     WHERE j.tenant_id = $1::uuid AND j.id = $3::uuid"
);

/// What the read returns: the agent, whether the caller is allowed on it, whether the job waits
/// for on-site approval, whether the key is active, the time, the expiry's text and the port the
/// agent registered.
type JobRow = (String, bool, bool, bool, i64, String, Option<i32>);

/// Why a request got no token.
enum Stop {
    NoSuchJob,
    NotAllowed,
    NotAwaiting,
    KeyNotActive,
    Failed(JobError),
}

impl From<JobError> for Stop {
    fn from(error: JobError) -> Stop {
        Stop::Failed(error)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(error: sqlx::Error) -> Stop {
        Stop::Failed(error.into())
    }
}

/// The log gates of one router, each its own so that one cannot silence another.
#[derive(Clone, Copy)]
enum Gate {
    NotAllowed = 0,
    KeyNotActive = 1,
    Unavailable = 2,
    Internal = 3,
}

/// The route's state: the pool, the key and the log gates of this router.
#[derive(Clone)]
pub struct ApprovalTokens(Arc<Inner>);

impl std::fmt::Debug for ApprovalTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalTokens").finish_non_exhaustive()
    }
}

struct Inner {
    pool: PgPool,
    key: Arc<InstructionKey>,
    gates: [Mutex<Option<Instant>>; 4],
}

impl ApprovalTokens {
    pub fn new(pool: PgPool, key: Arc<InstructionKey>) -> ApprovalTokens {
        ApprovalTokens(Arc::new(Inner {
            pool,
            key,
            gates: std::array::from_fn(|_| Mutex::new(None)),
        }))
    }
}

/// A token, its expiry and the agent's listener port, as the answer carries them.
struct Issued {
    token: String,
    expires_at: String,
    approval_port: i32,
}

impl Inner {
    fn may_log(&self, gate: Gate) -> bool {
        may_log(&self.gates[gate as usize], Instant::now(), LOG_EVERY)
    }

    async fn run(
        &self,
        operator: &SessionOperator,
        job_id: String,
        decision: OnSiteDecision,
    ) -> Result<Issued, Stop> {
        if !is_canonical_uuid(&job_id) {
            return Err(Stop::NoSuchJob);
        }
        let mut tx = self.pool.begin().await?;
        db::statement_timeouts(&mut tx).await?;
        let row: Option<JobRow> = sqlx::query_as(JOB_SQL)
            .bind(&operator.tenant_id)
            .bind(&operator.operator_id)
            .bind(&job_id)
            .bind(self.key.key_id())
            .bind(LIFETIME_SECS as f64)
            .fetch_optional(&mut *tx)
            .await?;
        // The transaction is dropped, which rolls it back: nothing is written.
        let Some((agent_id, allowed, awaiting, key_active, now, expires_at, port)) = row else {
            return Err(Stop::NoSuchJob);
        };
        if !allowed {
            return Err(Stop::NotAllowed);
        }
        if !awaiting {
            return Err(Stop::NotAwaiting);
        }
        if !key_active {
            return Err(Stop::KeyNotActive);
        }
        let issued_at =
            u64::try_from(now).map_err(|e| JobError::Internal(format!("clock: {e}")))?;
        let sealed = self
            .key
            .seal_approval(&ApprovalToken {
                version: APPROVAL_TOKEN_VERSION,
                tenant_id: operator.tenant_id.clone(),
                operator_id: operator.operator_id.clone(),
                agent_id: AgentId(agent_id),
                job_id: JobId(job_id),
                decision,
                issued_at,
                expires_at: issued_at + LIFETIME_SECS,
            })
            .await
            .map_err(|e| JobError::Internal(e.to_string()))?;
        Ok(Issued {
            token: STANDARD.encode(sealed),
            expires_at,
            approval_port: port.unwrap_or(i32::from(DEFAULT_LOCAL_PORT)),
        })
    }

    /// The answer of a request that got no token.
    fn stopped(&self, operator: &SessionOperator, stop: Stop) -> Response {
        let problem = match stop {
            Stop::NoSuchJob => no_such_job(),
            Stop::NotAllowed => {
                if self.may_log(Gate::NotAllowed) {
                    tracing::warn!(
                        operator_id = %operator.operator_id,
                        "approval token refused: the caller is not allowed on the job's agent"
                    );
                }
                Problem::new(StatusCode::FORBIDDEN, "Not permitted to approve this job")
            }
            Stop::NotAwaiting => Problem::with_code(
                StatusCode::CONFLICT,
                "The job does not wait for on-site approval",
                "NOT_AWAITING_APPROVAL",
            ),
            Stop::KeyNotActive => {
                if self.may_log(Gate::KeyNotActive) {
                    tracing::error!(
                        "the instruction key is not the active key; no approval token is issued"
                    );
                }
                unavailable()
            }
            Stop::Failed(JobError::Unavailable(what)) => {
                if self.may_log(Gate::Unavailable) {
                    tracing::warn!(error = %what, "approval token unavailable");
                }
                unavailable()
            }
            Stop::Failed(JobError::Internal(what)) => {
                if self.may_log(Gate::Internal) {
                    tracing::error!(error = %what, "approval token failed");
                }
                Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "The request failed")
            }
        };
        problem.into_response()
    }
}

/// The decision the body names.
fn decision_of(headers: &HeaderMap, body: &[u8]) -> Result<OnSiteDecision, Problem> {
    let [decision] = json_strings(headers, body, ["decision"])?;
    match decision.as_str() {
        "approve" => Ok(OnSiteDecision::Approve),
        "refuse" => Ok(OnSiteDecision::Refuse),
        _ => Err(Problem::new(
            StatusCode::BAD_REQUEST,
            "The decision must be approve or refuse",
        )),
    }
}

fn unavailable() -> Problem {
    Problem::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Approval tokens unavailable",
    )
}

/// `POST /api/v1/jobs/{jobId}/on-site-approval-token`: 200 with the token, its expiry and the
/// agent's listener port.
pub async fn issue(
    State(tokens): State<ApprovalTokens>,
    Extension(operator): Extension<SessionOperator>,
    job_id: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let inner = &*tokens.0;
    let job_id = match path_job_id(job_id) {
        Ok(job_id) => job_id,
        Err(problem) => return problem.into_response(),
    };
    let (parts, body) = request.into_parts();
    let bytes = match bounded_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let decision = match decision_of(&parts.headers, &bytes) {
        Ok(decision) => decision,
        Err(problem) => return problem.into_response(),
    };
    match inner.run(&operator, job_id, decision).await {
        Ok(issued) => {
            let body = json!({
                "token": issued.token,
                "expiresAt": issued.expires_at,
                "approvalPort": issued.approval_port,
            });
            let mut response = (StatusCode::OK, axum::Json(body)).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(stop) => inner.stopped(&operator, stop),
    }
}
