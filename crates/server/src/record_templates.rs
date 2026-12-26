//! The record-template store (design 4.3.1, ADR-584): `POST /api/v1/record-templates`,
//! `GET /api/v1/record-templates` and
//! `GET /api/v1/record-templates/{templateId}/versions/{version}`.
//!
//! An administrator (the role `admin` with no scope) stores a template; any signed-in operator of
//! the tenant lists and reads them. The server assigns the version: 1 for a new ID, one more than
//! the latest for a body that differs from the latest one's, and the latest itself for the same
//! bytes again. Versions are never changed or removed. The body is kept as it was sent.
//!
//! A store request is judged in this order, and the first step that applies answers: the request
//! guard (before routing), the method (405), the session layer (403 for the Origin, 401, 503,
//! 500), the caller's permission (403), the body (at most [`MAX_BODY`] bytes, 413; within 5
//! seconds, 408; broken, 400), the Content-Type (400), the template ([`template::judge`], 400
//! `INVALID_RECORD_TEMPLATE`) and the insert with its audit row, in one transaction (503, 500).

pub mod template;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::audit;
use crate::db;
use crate::health::may_log;
use crate::job_results::json_bytes_response;
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::{Problem, database_failure};
use crate::register::{bounded_body_within, closing, is_json};
use crate::uploads::json_answer;

/// The path of the store and the list.
pub const PATH: &str = "/api/v1/record-templates";
/// The path of one version's body.
pub const VERSION_PATH: &str = "/api/v1/record-templates/{templateId}/versions/{version}";
/// The largest template, in bytes; exactly this many pass.
pub const MAX_BODY: usize = 64 * 1024;
/// A refusal, or a database failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The state of the three routes: the pool and the log gates.
#[derive(Debug, Clone)]
pub struct RecordTemplates(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    pool: PgPool,
    not_admin: Mutex<Option<Instant>>,
    database: [Mutex<Option<Instant>>; 2],
}

impl RecordTemplates {
    pub fn new(pool: PgPool) -> RecordTemplates {
        RecordTemplates(Arc::new(Inner {
            pool,
            not_admin: Mutex::new(None),
            database: [Mutex::new(None), Mutex::new(None)],
        }))
    }
}

impl Inner {
    fn database_failure(&self, error: &sqlx::Error) -> Response {
        database_failure(
            error,
            "record templates",
            ["Record templates unavailable", "The request failed"],
            [&self.database[0], &self.database[1]],
            Instant::now(),
            LOG_EVERY,
        )
        .into_response()
    }
}

/// A stored version, without its body.
#[derive(Debug, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
struct Version {
    id: String,
    version: i32,
    digest: String,
    created_at: String,
}

/// The columns of a [`Version`].
macro_rules! version_columns {
    () => {
        "id, version, digest, \
         to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
             AS created_at"
    };
}

/// Stores `body` as the next version of `id`, with its audit row, unless the latest version holds
/// the same bytes: the version, and whether this call made it.
///
/// Stores of one ID take turns through an advisory lock that lasts as long as the transaction, so
/// that each reads the version the one before it committed.
async fn insert(
    pool: &PgPool,
    operator: &SessionOperator,
    id: &str,
    body: &str,
    digest: &str,
) -> Result<(Version, bool), sqlx::Error> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('recordTemplate/' || $1 || '/' || $2, 0))",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let latest: Option<Version> = sqlx::query_as(concat!(
        "SELECT ",
        version_columns!(),
        " FROM record_templates WHERE tenant_id = $1::uuid AND id = $2 \
         ORDER BY version DESC LIMIT 1"
    ))
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let version = match latest {
        Some(latest) if latest.digest == digest => return Ok((latest, false)),
        // At the column's maximum this stays the latest, and the primary key refuses it.
        Some(latest) => latest.version.saturating_add(1),
        None => 1,
    };
    let stored: Version = sqlx::query_as(concat!(
        "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
         VALUES ($1::uuid, $2, $3, $4, $5, $6::uuid) RETURNING ",
        version_columns!()
    ))
    .bind(tenant)
    .bind(id)
    .bind(version)
    .bind(body)
    .bind(digest)
    .bind(&operator.operator_id)
    .fetch_one(&mut *tx)
    .await?;
    audit::record_template_stored(&mut tx, tenant, &operator.operator_id, id, version, digest)
        .await?;
    tx.commit().await?;
    Ok((stored, true))
}

fn invalid_template() -> Response {
    Problem::with_code(
        StatusCode::BAD_REQUEST,
        "The body is not a record template this server accepts",
        "INVALID_RECORD_TEMPLATE",
    )
    .into_response()
}

/// `POST /api/v1/record-templates`: 201 with the version this request made, or 200 with the
/// latest version when it holds the same bytes.
pub async fn store(
    State(templates): State<RecordTemplates>,
    Extension(operator): Extension<SessionOperator>,
    request: Request,
) -> Response {
    let inner = &*templates.0;
    let (parts, body) = request.into_parts();
    let admin = db::holds_role(
        &inner.pool,
        concat!("SELECT ", db::unscoped_role!("admin")),
        &operator.tenant_id,
        &operator.operator_id,
    )
    .await;
    match admin {
        Ok(true) => {}
        Ok(false) => {
            if may_log(&inner.not_admin, Instant::now(), LOG_EVERY) {
                tracing::warn!(
                    operator_id = %operator.operator_id,
                    "record template refused: the caller is not an admin with an empty scope"
                );
            }
            return closing(
                StatusCode::FORBIDDEN,
                "Not permitted to store record templates",
            );
        }
        Err(error) => return inner.database_failure(&error),
    }
    let bytes = match bounded_body_within(body, MAX_BODY).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    if !is_json(&parts.headers) {
        return Problem::new(
            StatusCode::BAD_REQUEST,
            "Content-Type must be application/json",
        )
        .into_response();
    }
    let id = match template::judge(&bytes) {
        Ok(template) => template.id,
        Err(error) => {
            // At `debug`: an administrator's own mistake.
            tracing::debug!(error = %error, "a record template is refused");
            return invalid_template();
        }
    };
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            tracing::debug!(error = %error, "a record template is refused");
            return invalid_template();
        }
    };
    let (stored, made) = match insert(&inner.pool, &operator, &id, &text, &digest).await {
        Ok(done) => done,
        Err(error) => return inner.database_failure(&error),
    };
    let status = if made {
        tracing::info!(operator_id = %operator.operator_id, "record template stored");
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut response = json_answer(status, &json!(stored));
    let location = format!("{PATH}/{}/versions/{}", stored.id, stored.version);
    // An ID is a header's text ([`template::is_id`]).
    if let Ok(location) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// The latest version of each of the tenant's templates, in the byte order of their IDs.
async fn read_latest(pool: &PgPool, tenant: &str) -> Result<Vec<Version>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query_as(concat!(
        "SELECT DISTINCT ON (id COLLATE \"C\") ",
        version_columns!(),
        " FROM record_templates WHERE tenant_id = $1::uuid \
         ORDER BY id COLLATE \"C\", version DESC"
    ))
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await
}

/// `GET /api/v1/record-templates`: 200 with the latest version of each template of the caller's
/// tenant.
pub async fn list(
    State(templates): State<RecordTemplates>,
    Extension(operator): Extension<SessionOperator>,
) -> Response {
    let inner = &*templates.0;
    match read_latest(&inner.pool, &operator.tenant_id).await {
        Ok(rows) => ok_json(json!({ "templates": rows })),
        Err(error) => inner.database_failure(&error),
    }
}

/// The version a path segment names: digits without a sign or a leading zero.
fn version_number(text: &str) -> Option<i32> {
    (text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'))
        .then(|| text.parse().ok())
        .flatten()
}

async fn read_body_of(
    pool: &PgPool,
    tenant: &str,
    id: &str,
    version: i32,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let body: Option<(String,)> = sqlx::query_as(
        "SELECT body FROM record_templates \
         WHERE tenant_id = $1::uuid AND id = $2 AND version = $3",
    )
    .bind(tenant)
    .bind(id)
    .bind(version)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(body.map(|(body,)| body))
}

fn no_such_template() -> Response {
    Problem::new(StatusCode::NOT_FOUND, "No such record template").into_response()
}

/// `GET /api/v1/record-templates/{templateId}/versions/{version}`: 200 with the template as it
/// was stored, or the same 404 for every path that names none of the caller's tenant.
pub async fn read(
    State(templates): State<RecordTemplates>,
    Extension(operator): Extension<SessionOperator>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let inner = &*templates.0;
    let Path((id, version)) = match path {
        Ok(path) => path,
        Err(rejection) => {
            // At `debug`: any signed-in caller can send one.
            tracing::debug!(error = %rejection, "a record template's path is refused");
            return no_such_template();
        }
    };
    let Some(version) = version_number(&version).filter(|_| template::is_id(&id)) else {
        return no_such_template();
    };
    match read_body_of(&inner.pool, &operator.tenant_id, &id, version).await {
        Ok(Some(body)) => json_bytes_response(Bytes::from(body)),
        Ok(None) => no_such_template(),
        Err(error) => inner.database_failure(&error),
    }
}
