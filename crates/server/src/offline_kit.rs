//! Which stored documents a tenant's offline kits carry (design 5.7.2, ADR-612):
//! `GET /api/v1/offline-kit/documents`, and `PUT` and `DELETE`
//! `/api/v1/offline-kit/documents/{sha256}`.
//!
//! An administrator (the role `admin` with no scope) marks, unmarks and lists. A mark is the
//! column `ir_documents.offline_kit`. An ECU document is marked only when
//! [`check_kit_procedure`], the check the agent applies to each procedure of a kit, accepts its
//! procedure, so that a marked document does not make an agent refuse a kit. A tenant has at most
//! one marked identification plan: marking another unmarks the earlier one in the same
//! transaction.
//!
//! A request is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (403 for the Origin, 401, 503, 500), the caller's
//! permission (403), the name (64 lowercase hex digits, else 400), the tenant's row for it (404),
//! for an ECU document that is not marked yet the stored bytes (503 when the object store fails,
//! 500 when they are not the recorded ones) and the check (422 `OFFLINE_KIT_DOCUMENT_REFUSED`,
//! naming the variant and the reason), and the transaction, which judges the permission again
//! (403, 503, 500). Marking a marked document and unmarking an unmarked one change nothing and
//! write no audit row.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use diag_ir::Program;
use diag_ir::declaration::load_ecu_document;
use diag_ir::policy::check_kit_procedure;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::audit;
use crate::db;
use crate::documents::{MAX_BYTES, bounded_reason};
use crate::health::may_log;
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::{Problem, database_failure};
use crate::register::closing;
use crate::storage::{
    MultipartStore, ObjectKey, ReadWholeError, StoreError, has_digest, read_whole,
};
use crate::uploads::{parse_sha256, store_error_response};

/// The path of the list.
pub const PATH: &str = "/api/v1/offline-kit/documents";
/// The path of one document's mark.
pub const DOCUMENT_PATH: &str = "/api/v1/offline-kit/documents/{sha256}";
/// The most marks that read and check a document at once; each holds up to [`MAX_BYTES`].
const MAX_CHECKS: usize = 2;
/// A refusal, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
const ADMIN_SQL: &str = concat!("SELECT ", db::unscoped_role!("admin"));
/// The kind of `ir_documents` rows that are identification plans (ADR-600).
const PLAN: &str = "identificationPlan";

/// The state of the three routes: the pool, the object store, the check slots and the log gates.
#[derive(Clone)]
pub struct OfflineKitMarks(Arc<Inner>);

impl std::fmt::Debug for OfflineKitMarks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineKitMarks").finish_non_exhaustive()
    }
}

struct Inner {
    pool: PgPool,
    store: Option<Arc<dyn MultipartStore>>,
    slots: Semaphore,
    not_admin: Mutex<Option<Instant>>,
    damaged: Mutex<Option<Instant>>,
    database: [Mutex<Option<Instant>>; 2],
}

impl OfflineKitMarks {
    pub fn new(pool: PgPool, backend: &crate::uploads::Backend) -> OfflineKitMarks {
        OfflineKitMarks(Arc::new(Inner {
            pool,
            store: backend.shared_store(),
            slots: Semaphore::new(MAX_CHECKS),
            not_admin: Mutex::new(None),
            damaged: Mutex::new(None),
            database: [Mutex::new(None), Mutex::new(None)],
        }))
    }
}

impl Inner {
    fn database_failure(&self, error: &sqlx::Error) -> Response {
        database_failure(
            error,
            "offline kit marks",
            ["Offline kit marks unavailable", "The request failed"],
            [&self.database[0], &self.database[1]],
            Instant::now(),
            LOG_EVERY,
        )
        .into_response()
    }

    fn not_permitted(&self, operator: &SessionOperator) -> Response {
        if may_log(&self.not_admin, Instant::now(), LOG_EVERY) {
            tracing::warn!(
                operator_id = %operator.operator_id,
                "offline kit marks refused: the caller is not an admin with an empty scope"
            );
        }
        closing(
            StatusCode::FORBIDDEN,
            "Not permitted to manage the offline kit",
        )
    }

    /// The answer that refuses the caller before the name is looked at.
    async fn refuse_non_admin(&self, operator: &SessionOperator) -> Result<(), Response> {
        match db::holds_role(
            &self.pool,
            ADMIN_SQL,
            &operator.tenant_id,
            &operator.operator_id,
        )
        .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(self.not_permitted(operator)),
            Err(error) => Err(self.database_failure(&error)),
        }
    }

    /// The answer for a stored document that cannot be what its row says: 500, with the cause
    /// in the log.
    fn damaged(&self, why: &str) -> Response {
        if may_log(&self.damaged, Instant::now(), LOG_EVERY) {
            tracing::error!(why, "offline kit marks: a stored document is damaged");
        }
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "The request failed").into_response()
    }

    /// The bytes of the stored document `digest` under `key`, checked against the digest.
    async fn stored_bytes(&self, key: &str, digest: [u8; 32]) -> Result<Vec<u8>, Response> {
        let key = ObjectKey::parse(key).map_err(|error| self.damaged(&error.to_string()))?;
        let Some(store) = self.store.as_deref() else {
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "The object store is unavailable",
            )
            .into_response());
        };
        // `ir_documents` records no size: the store's own is read, up to the document bound.
        let size = match store.get(&key).await {
            Ok(body) if body.length <= MAX_BYTES as u64 => body.length,
            Ok(body) => return Err(self.damaged(&format!("{} bytes", body.length))),
            Err(error) => return Err(self.store_failure(&error)),
        };
        let bytes =
            read_whole(store, &key, size, Vec::new(), 0)
                .await
                .map_err(|error| match error {
                    ReadWholeError::Get(error) => self.store_failure(&error),
                    error => self.damaged(&error.to_string()),
                })?;
        if has_digest(&bytes, &digest) {
            Ok(bytes)
        } else {
            Err(self.damaged("the SHA-256 differs"))
        }
    }

    fn store_failure(&self, error: &StoreError) -> Response {
        match error {
            StoreError::NotFound | StoreError::NotFinished => self.damaged(&error.to_string()),
            _ => {
                if may_log(&self.damaged, Instant::now(), LOG_EVERY) {
                    // The store's messages are fixed text: no key or URL.
                    tracing::warn!(%error, "offline kit marks: the object store failed");
                }
                store_error_response(error)
            }
        }
    }
}

/// Why a document cannot be marked, as the answer names it: the variant, when the document
/// loads, and the reason.
fn judge(bytes: &[u8]) -> Result<(), String> {
    let document =
        load_ecu_document(bytes).map_err(|error| format!("the document does not load: {error}"))?;
    let variant = document
        .variant()
        .ok_or("the document does not load: it has no variant")?;
    let refused = |why: String| {
        format!(
            "variant {}: {why}",
            variant.short_name().unwrap_or_default()
        )
    };
    let procedure = document
        .procedure()
        .ok_or_else(|| refused("the document carries no procedure".to_owned()))?;
    let program = Program::from_procedure(procedure.bytes())
        .map_err(|error| refused(format!("the procedure is not an IR program: {error}")))?;
    check_kit_procedure(&program, &variant).map_err(|error| refused(error.to_string()))
}

fn refused_document(detail: String) -> Response {
    Problem::with_detail(
        StatusCode::UNPROCESSABLE_ENTITY,
        "The document cannot be carried by an offline kit",
        "OFFLINE_KIT_DOCUMENT_REFUSED",
        bounded_reason(detail),
    )
    .into_response()
}

fn not_found() -> Response {
    Problem::new(StatusCode::NOT_FOUND, "No such document").into_response()
}

/// The digest a path names: its text and its bytes.
fn named(path: Result<Path<String>, PathRejection>) -> Result<(String, [u8; 32]), Response> {
    let name = match path {
        Ok(Path(name)) => Some(name),
        Err(rejection) => {
            // At `debug`: any signed-in caller can send one.
            tracing::debug!(error = %rejection, "an offline kit mark's path is refused");
            None
        }
    };
    name.and_then(|name| parse_sha256(&name).map(|digest| (name, digest)))
        .ok_or_else(|| closing(StatusCode::BAD_REQUEST, "The name is not a SHA-256"))
}

/// What the tenant's row says of a document.
#[derive(Debug, sqlx::FromRow)]
struct Stored {
    kind: String,
    storage_key: String,
    offline_kit: bool,
}

async fn stored(pool: &PgPool, tenant: &str, digest: &str) -> Result<Option<Stored>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query_as(
        "SELECT kind, storage_key, offline_kit FROM ir_documents \
         WHERE tenant_id = $1::uuid AND digest = $2",
    )
    .bind(tenant)
    .bind(digest)
    .fetch_optional(&mut *tx)
    .await
}

/// What the writing transaction did.
enum Change {
    /// The caller is no unscoped administrator; nothing was written.
    Refused,
    /// The mark already was as asked; nothing was written.
    Unchanged,
    Changed,
}

/// Sets or clears the mark of the tenant's document `digest`, of kind `kind`, with its audit row,
/// in one transaction. Changes of one tenant's marks take turns through an advisory lock, so that
/// of two plans marked at once the later one replaces the earlier.
async fn change(
    pool: &PgPool,
    operator: &SessionOperator,
    digest: &str,
    kind: &str,
    mark: bool,
) -> Result<Change, sqlx::Error> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('offlineKitMark/' || $1, 0))")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    if !db::holds_role_in(&mut tx, ADMIN_SQL, tenant, &operator.operator_id).await? {
        return Ok(Change::Refused);
    }
    let replaced: Option<(String,)> = if mark && kind == PLAN {
        sqlx::query_as(
            "UPDATE ir_documents SET offline_kit = false \
             WHERE tenant_id = $1::uuid AND offline_kit AND kind = $2 AND digest <> $3 \
             RETURNING digest",
        )
        .bind(tenant)
        .bind(PLAN)
        .bind(digest)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let changed = sqlx::query(
        "UPDATE ir_documents SET offline_kit = $3 \
         WHERE tenant_id = $1::uuid AND digest = $2 AND offline_kit <> $3",
    )
    .bind(tenant)
    .bind(digest)
    .bind(mark)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(Change::Unchanged);
    }
    audit::offline_kit_mark_changed(
        &mut tx,
        tenant,
        &operator.operator_id,
        &audit::OfflineKitMark {
            digest,
            kind,
            marked: mark,
            replaced: replaced.as_ref().map(|(digest,)| digest.as_str()),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Change::Changed)
}

/// [`change`] with its log line and its refusals answered; `done` answers a request that left the
/// mark as asked.
async fn apply(
    inner: &Inner,
    operator: &SessionOperator,
    digest: &str,
    kind: &str,
    mark: bool,
    done: Response,
) -> Response {
    match change(&inner.pool, operator, digest, kind, mark).await {
        Ok(Change::Refused) => inner.not_permitted(operator),
        Ok(Change::Unchanged) => done,
        Ok(Change::Changed) => {
            tracing::info!(
                operator_id = %operator.operator_id,
                marked = mark,
                "an offline kit mark changed"
            );
            done
        }
        Err(error) => inner.database_failure(&error),
    }
}

/// `PUT /api/v1/offline-kit/documents/{sha256}`: 200 with the document's name and kind, whether
/// it was marked now or already.
pub async fn mark(
    State(marks): State<OfflineKitMarks>,
    Extension(operator): Extension<SessionOperator>,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let inner = &*marks.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    let (name, digest) = match named(path) {
        Ok(named) => named,
        Err(response) => return response,
    };
    let row = match stored(&inner.pool, &operator.tenant_id, &name).await {
        Ok(Some(row)) => row,
        Ok(None) => return not_found(),
        Err(error) => return inner.database_failure(&error),
    };
    let done = ok_json(json!({ "sha256": name, "kind": row.kind }));
    if row.offline_kit {
        return done;
    }
    // A plan was judged whole when it was stored. A stored document never changes, so what is
    // judged here still holds when the mark is written.
    if row.kind != PLAN {
        // Closed only by the server's end: the semaphore is never closed.
        let Ok(_slot) = inner.slots.acquire().await else {
            return Problem::new(StatusCode::SERVICE_UNAVAILABLE, "The server is stopping")
                .into_response();
        };
        let bytes = match inner.stored_bytes(&row.storage_key, digest).await {
            Ok(bytes) => bytes,
            Err(response) => return response,
        };
        // Decoding and walking up to 16 MiB is CPU work: off the runtime's threads.
        match tokio::task::spawn_blocking(move || judge(&bytes)).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return refused_document(why),
            Err(error) => return inner.damaged(&error.to_string()),
        }
    }
    apply(inner, &operator, &name, &row.kind, true, done).await
}

/// `DELETE /api/v1/offline-kit/documents/{sha256}`: 204, whether or not the document was marked.
pub async fn unmark(
    State(marks): State<OfflineKitMarks>,
    Extension(operator): Extension<SessionOperator>,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let inner = &*marks.0;
    if let Err(response) = inner.refuse_non_admin(&operator).await {
        return response;
    }
    let (name, _) = match named(path) {
        Ok(named) => named,
        Err(response) => return response,
    };
    let row = match stored(&inner.pool, &operator.tenant_id, &name).await {
        Ok(Some(row)) => row,
        Ok(None) => return not_found(),
        Err(error) => return inner.database_failure(&error),
    };
    let mut done = StatusCode::NO_CONTENT.into_response();
    done.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    apply(inner, &operator, &name, &row.kind, false, done).await
}

/// A marked document as the list gives it.
#[derive(Debug, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
struct Marked {
    sha256: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    variant_name: Option<String>,
}

/// The tenant's marked documents, or `None` when the caller is no unscoped administrator.
async fn read_all(
    pool: &PgPool,
    operator: &SessionOperator,
) -> Result<Option<Vec<Marked>>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let admin = db::holds_role_in(
        &mut tx,
        ADMIN_SQL,
        &operator.tenant_id,
        &operator.operator_id,
    )
    .await?;
    if !admin {
        return Ok(None);
    }
    sqlx::query_as(
        "SELECT digest AS sha256, kind, variant_name FROM ir_documents \
         WHERE tenant_id = $1::uuid AND offline_kit ORDER BY digest COLLATE \"C\"",
    )
    .bind(&operator.tenant_id)
    .fetch_all(&mut *tx)
    .await
    .map(Some)
}

/// `GET /api/v1/offline-kit/documents`: 200 with the marked documents of the caller's tenant.
pub async fn list(
    State(marks): State<OfflineKitMarks>,
    Extension(operator): Extension<SessionOperator>,
) -> Response {
    let inner = &*marks.0;
    match read_all(&inner.pool, &operator).await {
        Ok(Some(rows)) => ok_json(json!({ "documents": rows })),
        Ok(None) => inner.not_permitted(&operator),
        Err(error) => inner.database_failure(&error),
    }
}
