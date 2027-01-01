//! The IR document store: `PUT /api/v1/documents/{sha256}` (design 8.2.6, 14.3; ADR-500) and the
//! list of what a tenant has stored, `GET /api/v1/documents` (ADR-570; [`list`]). An
//! operator who may start jobs puts the bytes of one IR document, named by their SHA-256, and the
//! server keeps it in the object store and in `ir_documents` for the tenant, so that a job can
//! name it (ADR-454) and the download route can sign it (ADR-497). With `?kind=identificationPlan`
//! the bytes are an identification plan (design 8.8.2, ADR-600), whose row is of that kind and
//! whose named documents are recorded in `identification_plan_documents`.
//!
//! A store request is judged in this order, and the first step that applies answers: the request
//! guard (before routing), the method (405), the session layer (403 for the Origin, 401, 503,
//! 500), the name (64 lowercase hex digits, else 400), the query (nothing, or one `kind` of
//! `ecuDocument` or `identificationPlan`, else 400), the Content-Type (exactly one
//! `application/octet-stream`, else 400), the declared length (over [`MAX_BYTES`], 413), the
//! caller's permission (the role `worker` with no scope, as job creation needs, else 403), the
//! concurrent stores (at most [`MAX_CONCURRENT`], else 503 with `Retry-After`), the body (413,
//! 408 after [`BODY_TIMEOUT`], 400), its hash against the name (400 `DIGEST_MISMATCH`), the
//! tenant's row (a digest stored as the same kind answers 200 and nothing more happens; as the
//! other kind, 409 `DOCUMENT_KIND_CONFLICT`), the body as its kind (400 `INVALID_IR_DOCUMENT` for
//! what `diag_ir::declaration::load_ecu_document` refuses and for metadata out of bounds, or for
//! what `diag_ir::plan::IdentificationPlan::decode` refuses), for a plan the documents it names
//! (409 `PLAN_DOCUMENTS_MISSING` listing the first of those the tenant holds no ECU document for,
//! and their number), the object
//! store (503), the store's begin, part and completion, which
//! reads the object back (503; the object is deleted when a step after `begin` fails), and the
//! row's insert with its audit row and, for a plan, its document rows (201; 200 or 409 as above
//! when a concurrent store won; 500 when the key is
//! held by another table).
//!
//! The permission is judged before the body is read, so a refused caller costs no 16 MiB read.
//! The body goes through the server, unlike the captured data and artifacts of 14.3 that go to
//! the store directly: a document is bounded at [`MAX_BYTES`] and the server must parse it
//! before it keeps it (ADR-500 item 2).
//!
//! The documents a plan names are checked before the object store is called and not again: a row
//! of `ir_documents` never changes its kind and nothing deletes one.
//!
//! No transaction is open while the object store is called: the existing-row check, the check of
//! a plan's documents, and the insert with its audit row, are transactions of their own. The key a row names is only ever
//! one this request's `begin` issued, so a failure after the read-back deletes the object, which
//! no row names yet. The one exception is a commit whose outcome is unknown: the row may exist,
//! so the object is kept (a later store of the same bytes finds the row, or stores them again).
//!
//! Never logged or put in a problem: the body, the digest in the path, an object key or an upload
//! ID. A refused plan's reason, which is logged, may name one of its identifiers or document
//! hashes (the logged text is cut at [`MAX_LOGGED_REASON`] characters), and the 409 for missing
//! documents lists their hashes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::HttpBody;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, RawQuery, Request, State};
use axum::http::header::{self, HeaderMap};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use diag_ir::declaration::{EcuDocument, load_ecu_document};
use diag_ir::plan::{IdentificationPlan, PlanError};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use shared_proto::MAX_DOCUMENT_BYTES;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::audit;
use crate::cursor;
use crate::db;
use crate::health::may_log;
use crate::operator_session::{SessionOperator, ok_json};
use crate::problem::Problem;
use crate::register::{bounded_body_for, closing};
use crate::session::now;
use crate::storage::{MultipartStore, ObjectKey, StoreError};
use crate::uploads::{is_digest, json_answer, parse_sha256, store_error_response};

/// The route's path.
pub const PATH: &str = "/api/v1/documents/{sha256}";
/// The list route's path.
pub const LIST_PATH: &str = "/api/v1/documents";
/// The documents of a list page when the request names no `limit`.
pub const DEFAULT_LIMIT: usize = 50;
/// The largest `limit` of a list request.
pub const MAX_LIMIT: usize = 200;
/// The largest document, in bytes; exactly this many pass.
#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_DOCUMENT_BYTES is 16 MiB, which fits a usize on every target the server builds for"
)]
pub const MAX_BYTES: usize = MAX_DOCUMENT_BYTES as usize;
/// The most stores that run at once; one more is turned away with 503. Each holds up to
/// [`MAX_BYTES`] in memory.
pub const MAX_CONCURRENT: usize = 2;
/// How long the body may take to arrive. It is longer than the small routes' 5 seconds, since
/// 16 MiB is its largest size.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// The `Retry-After` of the 503 for a store beyond [`MAX_CONCURRENT`], in seconds.
pub const RETRY_AFTER_SECS: u64 = 5;
/// The longest metadata string (a variant name, part number, software version, source format or
/// source digest) taken from a document, in bytes.
pub const MAX_TEXT: usize = 256;
/// The most part numbers, and the most software versions, a document may list.
pub const MAX_LIST: usize = 1024;
/// A refusal reason, or a failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// The most characters of a refused plan's reason that are logged; it can quote the body.
const MAX_LOGGED_REASON: usize = 512;

// ---------------------------------------------------------------------------------------------
// The document

/// What a stored document's row holds, taken from the document (ADR-500 items 7 and 9).
#[derive(Debug, PartialEq, Eq)]
struct Meta {
    schema_version: i32,
    variant_name: String,
    part_numbers: Vec<String>,
    sw_versions: Vec<String>,
    source_format: String,
    source_digest: String,
    actuator_test: bool,
}

/// What a row of `ir_documents` holds, as `?kind=` and the column `kind` name it (ADR-600).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DocumentKind {
    /// The bytes of one ECU variant's IR document.
    #[default]
    EcuDocument,
    /// An identification plan (`diag_ir::plan`).
    IdentificationPlan,
}

impl DocumentKind {
    fn name(self) -> &'static str {
        match self {
            DocumentKind::EcuDocument => "ecuDocument",
            DocumentKind::IdentificationPlan => "identificationPlan",
        }
    }

    fn parse(name: &str) -> Option<DocumentKind> {
        [DocumentKind::EcuDocument, DocumentKind::IdentificationPlan]
            .into_iter()
            .find(|kind| kind.name() == name)
    }
}

/// What a store request's body was judged to be: what its row, and for a plan its document
/// rows, hold.
#[derive(Debug)]
enum Judged {
    Ecu(Meta),
    Plan {
        schema_version: i32,
        /// The documents the plan names, each once, as lowercase hex.
        documents: Vec<String>,
    },
}

impl Judged {
    fn kind(&self) -> DocumentKind {
        match self {
            Judged::Ecu(_) => DocumentKind::EcuDocument,
            Judged::Plan { .. } => DocumentKind::IdentificationPlan,
        }
    }
}

/// Why a body is not what its `kind` says.
#[derive(Debug, thiserror::Error)]
enum Invalid {
    #[error("not an ECU document this server accepts")]
    Document,
    #[error("not an identification plan: {0}")]
    Plan(#[from] PlanError),
}

/// A character a name shown to an operator may not hold: a control character, or one that changes
/// how text reads without showing (zero-width and direction marks, the bidi embeddings and
/// isolates, the word joiner and invisible operators, the byte order mark, the line and
/// paragraph separators).
fn unfit(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{2028}'
                | '\u{2029}'
        )
}

/// A string kept in a row: at most [`MAX_TEXT`] bytes and no control character (a NUL would be
/// a database error, and the others have no place in a name shown to an operator).
fn text(value: &str) -> Option<String> {
    (value.len() <= MAX_TEXT && !value.chars().any(unfit)).then(|| value.to_owned())
}

/// A list of `len` strings kept in a row: at most [`MAX_LIST`] of them, each as [`text`] says.
fn strings<'a>(len: usize, values: impl Iterator<Item = &'a str>) -> Option<Vec<String>> {
    if len > MAX_LIST {
        return None;
    }
    values.map(text).collect()
}

/// Whether the document's procedure program is marked as an actuator test (ADR-558). The loader
/// treats the procedure as opaque bytes, so a document with no procedure, or with bytes that are
/// not exactly one program, is stored all the same, without the mark.
fn actuator_test(document: &EcuDocument<'_>) -> bool {
    document
        .procedure()
        .and_then(|bytes| diag_ir::Program::from_procedure(bytes.bytes()).ok())
        .is_some_and(|program| program.actuator_test)
}

/// The metadata of a loaded document, or `None` when any of it is out of bounds: a variant with
/// no name, a string that is too long or holds a control character, more than [`MAX_LIST`] part
/// numbers or software versions.
fn meta(document: &EcuDocument<'_>) -> Option<Meta> {
    let variant = document.variant()?;
    let variant_name = text(variant.short_name().filter(|name| !name.is_empty())?)?;
    Some(Meta {
        schema_version: i32::try_from(document.schema_version()).ok()?,
        variant_name,
        part_numbers: variant
            .part_numbers()
            .map_or(Some(Vec::new()), |v| strings(v.len(), v.iter()))?,
        sw_versions: variant
            .sw_versions()
            .map_or(Some(Vec::new()), |v| strings(v.len(), v.iter()))?,
        source_format: text(document.source_format()?)?,
        source_digest: text(document.source_digest()?)?,
        actuator_test: actuator_test(document),
    })
}

/// The row for a document the loader accepts, or `None` for anything else.
fn judge_document(bytes: &[u8]) -> Option<Meta> {
    meta(&load_ecu_document(bytes).ok()?)
}

/// What the body is, read as `kind` says.
fn judge(kind: DocumentKind, bytes: &[u8]) -> Result<Judged, Invalid> {
    match kind {
        DocumentKind::EcuDocument => judge_document(bytes)
            .map(Judged::Ecu)
            .ok_or(Invalid::Document),
        DocumentKind::IdentificationPlan => {
            let plan = IdentificationPlan::decode(bytes)?;
            Ok(Judged::Plan {
                schema_version: i32::try_from(plan.schema_version)
                    .expect("`decode` accepts only this build's plan version, which fits an i32"),
                documents: plan.document_hashes().iter().map(|h| hex(h)).collect(),
            })
        }
    }
}

/// `reason` cut after [`MAX_LOGGED_REASON`] characters, with a mark when it was cut.
pub(crate) fn bounded_reason(mut reason: String) -> String {
    if let Some((end, _)) = reason.char_indices().nth(MAX_LOGGED_REASON) {
        reason.truncate(end);
        reason.push_str("... (truncated)");
    }
    reason
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------
// State

/// The state the two document routes share: the pool, the object store, the slots and the log
/// gates.
#[derive(Clone)]
pub struct Documents(Arc<Inner>);

impl std::fmt::Debug for Documents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Documents").finish_non_exhaustive()
    }
}

struct Inner {
    pool: PgPool,
    store: Option<Arc<dyn MultipartStore>>,
    body_timeout: Duration,
    slots: Arc<Semaphore>,
    gates: [Mutex<Option<Instant>>; 7],
}

/// Why the route warns; each reason has its own log gate, so a flood of one cannot silence
/// another.
#[derive(Clone, Copy)]
enum Warning {
    /// The caller lacks the role (the reason of a 403).
    NotWorker = 0,
    /// The database is unavailable (503).
    Unavailable = 1,
    /// A statement failed in this code (500).
    Internal = 2,
    /// The object store failed.
    Store = 3,
    /// The key the store issued is held by another table (500).
    KeyHeld = 4,
    /// The object of a refused or lost store could not be deleted.
    Cleanup = 5,
    /// The body of a plan's store is not a plan (400).
    BadPlan = 6,
}

impl Documents {
    pub fn new(pool: PgPool, backend: &crate::uploads::Backend) -> Documents {
        Documents(Arc::new(Inner {
            pool,
            store: backend.shared_store(),
            body_timeout: backend.document_body_timeout(),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            gates: std::array::from_fn(|_| Mutex::new(None)),
        }))
    }
}

impl Inner {
    fn warn(&self, reason: Warning, operator: &str, what: &str, why: &str) {
        if may_log(&self.gates[reason as usize], now(), LOG_EVERY) {
            tracing::warn!(operator_id = %operator, why, "document store: {what}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Answers

fn problem(status: StatusCode, title: &'static str) -> Response {
    Problem::new(status, title).into_response()
}

/// A refusal that ends the connection: the body may be unread.
fn closed(status: StatusCode, title: &'static str) -> Response {
    closing(status, title)
}

fn invalid_document() -> Response {
    Problem::with_code(
        StatusCode::BAD_REQUEST,
        "The body is not an IR document this server accepts",
        "INVALID_IR_DOCUMENT",
    )
    .into_response()
}

fn kind_conflict() -> Response {
    Problem::with_code(
        StatusCode::CONFLICT,
        "The name is stored as another kind of document",
        "DOCUMENT_KIND_CONFLICT",
    )
    .into_response()
}

fn documents_missing(missing: Vec<String>) -> Response {
    Problem::with_missing(
        StatusCode::CONFLICT,
        "The plan names documents that are not stored",
        "PLAN_DOCUMENTS_MISSING",
        missing,
    )
    .into_response()
}

/// The answer for a digest the tenant already holds as `held`, to a request for `asked`.
fn already_stored(held: DocumentKind, asked: DocumentKind, name: &str) -> Response {
    if held == asked {
        stored(StatusCode::OK, name)
    } else {
        kind_conflict()
    }
}

fn digest_mismatch() -> Response {
    Problem::with_code(
        StatusCode::BAD_REQUEST,
        "The body does not hash to the name in the path",
        "DIGEST_MISMATCH",
    )
    .into_response()
}

fn no_store() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "The object store is unavailable",
    )
}

fn internal() -> Response {
    problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed")
}

fn stored(status: StatusCode, name: &str) -> Response {
    json_answer(status, &json!({ "sha256": name }))
}

fn db_failure(inner: &Inner, operator: &str, error: &sqlx::Error) -> Response {
    match db::failure(error) {
        db::Failure::Unavailable(why) => {
            inner.warn(
                Warning::Unavailable,
                operator,
                "the database is unavailable",
                &why,
            );
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database is unavailable",
            )
        }
        db::Failure::Internal(why) => {
            inner.warn(Warning::Internal, operator, "a statement failed", &why);
            internal()
        }
    }
}

fn store_failure(inner: &Inner, operator: &str, error: &StoreError) -> Response {
    // The store's messages are fixed text: no key, URL or upload ID.
    inner.warn(
        Warning::Store,
        operator,
        "the object store failed",
        &error.to_string(),
    );
    store_error_response(error)
}

/// Whether the headers carry exactly one Content-Type whose media type is
/// `application/octet-stream` (parameters allowed).
fn is_octet_stream(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    value
        .to_str()
        .ok()
        .and_then(|v| v.split(';').next())
        .is_some_and(|essence| {
            essence
                .trim()
                .eq_ignore_ascii_case("application/octet-stream")
        })
}

// ---------------------------------------------------------------------------------------------
// The database

/// Whether the caller holds the role `worker` with an empty scope, which storing a document,
/// listing the documents and creating a job need (design 6.8).
async fn is_unscoped_worker(
    pool: &PgPool,
    tenant: &str,
    operator: &str,
) -> Result<bool, sqlx::Error> {
    db::holds_role(
        pool,
        concat!("SELECT ", db::worker_unscoped!()),
        tenant,
        operator,
    )
    .await
}

/// The kind of the tenant's row for the digest, when it holds one.
async fn stored_kind(
    pool: &PgPool,
    tenant: &str,
    digest: &str,
) -> Result<Option<DocumentKind>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    row_kind(&mut tx, tenant, digest).await
}

async fn row_kind(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    digest: &str,
) -> Result<Option<DocumentKind>, sqlx::Error> {
    let kind: Option<(String,)> =
        sqlx::query_as("SELECT kind FROM ir_documents WHERE tenant_id = $1::uuid AND digest = $2")
            .bind(tenant)
            .bind(digest)
            .fetch_optional(tx)
            .await?;
    kind.map(|(kind,)| {
        DocumentKind::parse(&kind).ok_or_else(|| {
            sqlx::Error::Decode("ir_documents.kind holds a kind this build does not know".into())
        })
    })
    .transpose()
}

/// Those of `documents` the tenant holds no ECU document for, in the order given.
async fn missing_documents(
    pool: &PgPool,
    tenant: &str,
    documents: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let missing: Vec<(String,)> = sqlx::query_as(
        "SELECT named.digest FROM unnest($2::text[]) WITH ORDINALITY AS named (digest, position) \
         WHERE NOT EXISTS (SELECT 1 FROM ir_documents d WHERE d.tenant_id = $1::uuid \
             AND d.digest = named.digest AND d.kind = 'ecuDocument') \
         ORDER BY named.position",
    )
    .bind(tenant)
    .bind(documents)
    .fetch_all(&mut *tx)
    .await?;
    Ok(missing.into_iter().map(|(digest,)| digest).collect())
}

/// What the insert came to.
enum Recorded {
    /// This request's row is committed, with its audit row.
    Won,
    /// A concurrent store committed the digest's row first, of this kind; nothing was written.
    Lost(DocumentKind),
    /// The key is held by `artifacts` or `job_objects`; nothing was written.
    KeyHeld,
}

/// How the insert failed: before the commit, the key is in no row; at the commit, the row may
/// exist.
enum RecordFailure {
    Statement(sqlx::Error),
    Commit(sqlx::Error),
}

impl From<sqlx::Error> for RecordFailure {
    fn from(error: sqlx::Error) -> Self {
        RecordFailure::Statement(error)
    }
}

/// The row, then a plan's document rows and the audit row, in one transaction. The insert loses quietly to a row of the same
/// tenant and digest, and does not happen at all when another table already holds the key (the
/// unique index of `ir_documents` covers its own table only, ADR-500 item 13).
async fn record(
    pool: &PgPool,
    tenant: &str,
    operator: &str,
    digest: &str,
    size: u64,
    judged: &Judged,
    key: &ObjectKey,
) -> Result<Recorded, RecordFailure> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    let (ecu, schema_version) = match judged {
        Judged::Ecu(meta) => (Some(meta), meta.schema_version),
        Judged::Plan { schema_version, .. } => (None, *schema_version),
    };
    let inserted = sqlx::query(
        "INSERT INTO ir_documents (tenant_id, digest, extension_id, schema_version, variant_name, \
             part_numbers, sw_versions, source_format, source_digest, storage_key, actuator_test, \
             kind) \
         SELECT $1::uuid, $2, NULL::text, $3, $4, $5, $6, $7, $8, $9, $10, $11 \
         WHERE NOT EXISTS (SELECT 1 FROM artifacts WHERE storage_key = $9) \
           AND NOT EXISTS (SELECT 1 FROM job_objects WHERE storage_key = $9) \
           AND NOT EXISTS (SELECT 1 FROM ir_documents WHERE storage_key = $9) \
         ON CONFLICT (tenant_id, digest) DO NOTHING",
    )
    .bind(tenant)
    .bind(digest)
    .bind(schema_version)
    .bind(ecu.map(|meta| meta.variant_name.as_str()))
    .bind(ecu.map_or(&[][..], |meta| meta.part_numbers.as_slice()))
    .bind(ecu.map_or(&[][..], |meta| meta.sw_versions.as_slice()))
    .bind(ecu.map(|meta| meta.source_format.as_str()))
    .bind(ecu.map(|meta| meta.source_digest.as_str()))
    .bind(key.as_str())
    .bind(ecu.is_some_and(|meta| meta.actuator_test))
    .bind(judged.kind().name())
    .execute(&mut *tx)
    .await;
    let inserted = match inserted {
        Ok(done) => done.rows_affected(),
        // The guard reads the other tables' committed rows; a concurrent commit of the same key
        // in `ir_documents` is caught by its unique constraint. The key is held either way.
        Err(sqlx::Error::Database(e))
            if e.constraint() == Some("ir_documents_storage_key_unique") =>
        {
            return Ok(Recorded::KeyHeld);
        }
        Err(error) => return Err(error.into()),
    };
    if inserted == 0 {
        // Either the guard held the key back, or a concurrent store holds the digest (committed
        // now: this statement waited for it). The key's own presence decides, not the digest's:
        // a key held elsewhere is never this request's to delete, whatever else is stored.
        // The transaction's end writes nothing.
        let (held,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM artifacts WHERE storage_key = $1) \
                 OR EXISTS (SELECT 1 FROM job_objects WHERE storage_key = $1) \
                 OR EXISTS (SELECT 1 FROM ir_documents WHERE storage_key = $1)",
        )
        .bind(key.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if held {
            return Ok(Recorded::KeyHeld);
        }
        return Ok(match row_kind(&mut tx, tenant, digest).await? {
            Some(kind) => Recorded::Lost(kind),
            // Neither: not reachable; treated as a fault and the object is kept.
            None => Recorded::KeyHeld,
        });
    }
    if let Judged::Plan { documents, .. } = judged {
        sqlx::query(
            "INSERT INTO identification_plan_documents (tenant_id, plan_digest, document_digest) \
             SELECT $1::uuid, $2, unnest($3::text[])",
        )
        .bind(tenant)
        .bind(digest)
        .bind(documents)
        .execute(&mut *tx)
        .await?;
    }
    audit::document_stored(
        &mut tx,
        tenant,
        operator,
        digest,
        size,
        judged.kind().name(),
    )
    .await?;
    tx.commit().await.map_err(RecordFailure::Commit)?;
    Ok(Recorded::Won)
}

// ---------------------------------------------------------------------------------------------
// The route

/// The kind a store request's query names: none is an ECU document, else exactly one `kind`.
/// Nothing is percent-decoded: neither value needs an escape.
fn store_query(query: Option<&str>) -> Option<DocumentKind> {
    let mut pairs = cursor::query_pairs(query);
    match (pairs.next(), pairs.next()) {
        (None, _) => Some(DocumentKind::default()),
        (Some(Some(("kind", value))), None) => DocumentKind::parse(value),
        _ => None,
    }
}

/// `PUT /api/v1/documents/{sha256}`: 201 with `{"sha256": ...}` when this request stored the
/// document, 200 with the same body when the tenant already held it.
pub async fn store(
    State(docs): State<Documents>,
    Extension(operator): Extension<SessionOperator>,
    path: Result<Path<String>, PathRejection>,
    RawQuery(query): RawQuery,
    request: Request,
) -> Response {
    let inner = &*docs.0;
    let (parts, body) = request.into_parts();
    // A name that does not decode (invalid UTF-8 after percent-decoding) is refused like any
    // other that is not a digest.
    let name = path.map(|Path(name)| name).unwrap_or_default();
    if !is_digest(&name) {
        return closed(
            StatusCode::BAD_REQUEST,
            "The name must be 64 lowercase hexadecimal digits",
        );
    }
    let Some(kind) = store_query(query.as_deref()) else {
        return closed(
            StatusCode::BAD_REQUEST,
            "The query may hold one kind, ecuDocument or identificationPlan, and nothing else",
        );
    };
    if !is_octet_stream(&parts.headers) {
        return closed(
            StatusCode::BAD_REQUEST,
            "Content-Type must be application/octet-stream",
        );
    }
    if body.size_hint().lower() > MAX_BYTES as u64 {
        return closed(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The request body is too large",
        );
    }
    let who = operator.operator_id.as_str();

    match is_unscoped_worker(&inner.pool, &operator.tenant_id, who).await {
        Ok(true) => {}
        Ok(false) => {
            inner.warn(
                Warning::NotWorker,
                who,
                "refused: the caller is not a worker with an empty scope",
                "",
            );
            return closed(StatusCode::FORBIDDEN, "Not permitted to store documents");
        }
        Err(error) => return db_failure(inner, who, &error),
    }

    let Ok(_slot) = Arc::clone(&inner.slots).try_acquire_owned() else {
        let mut response = closed(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many documents are being stored",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECS));
        return response;
    };

    let bytes = match bounded_body_for(
        body,
        MAX_BYTES,
        inner.body_timeout,
        "The request body broke before its end",
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };

    // The hash and the parse of up to 16 MiB are CPU work: off the runtime's threads. The bytes
    // come back for the store.
    let Ok((bytes, hash)) = tokio::task::spawn_blocking(move || {
        let hash = hex(&Sha256::digest(&bytes));
        (bytes, hash)
    })
    .await
    else {
        return internal();
    };
    if hash != name {
        return digest_mismatch();
    }

    match stored_kind(&inner.pool, &operator.tenant_id, &name).await {
        Ok(Some(held)) => return already_stored(held, kind, &name),
        Ok(None) => {}
        Err(error) => return db_failure(inner, who, &error),
    }

    let Ok((bytes, judged)) = tokio::task::spawn_blocking(move || {
        let judged = judge(kind, &bytes);
        (bytes, judged)
    })
    .await
    else {
        return internal();
    };
    let judged = match judged {
        Ok(judged) => judged,
        Err(error @ Invalid::Plan(_)) => {
            inner.warn(
                Warning::BadPlan,
                who,
                "refused: not an identification plan",
                &bounded_reason(error.to_string()),
            );
            return invalid_document();
        }
        Err(Invalid::Document) => return invalid_document(),
    };
    if let Judged::Plan { documents, .. } = &judged {
        match missing_documents(&inner.pool, &operator.tenant_id, documents).await {
            Ok(missing) if missing.is_empty() => {}
            Ok(missing) => return documents_missing(missing),
            Err(error) => return db_failure(inner, who, &error),
        }
    }
    let size = bytes.len() as u64;

    let Some(store) = inner.store.as_deref() else {
        return no_store();
    };
    let upload = match store.begin().await {
        Ok(upload) => upload,
        Err(error) => return store_failure(inner, who, &error),
    };
    // From here the object exists under a key no row names: a failure deletes it.
    if let Err(error) = store.put_part(&upload, 1, bytes).await {
        discard(inner, store, &upload.key, who).await;
        return store_failure(inner, who, &error);
    }
    // The name parsed as a digest above, and equals the body's hash.
    let Some(sha) = parse_sha256(&name) else {
        discard(inner, store, &upload.key, who).await;
        return internal();
    };
    if let Err(error) = store.complete(&upload, sha, size).await {
        // A mismatch has deleted the object already; the delete again is harmless.
        discard(inner, store, &upload.key, who).await;
        return store_failure(inner, who, &error);
    }

    match record(
        &inner.pool,
        &operator.tenant_id,
        who,
        &name,
        size,
        &judged,
        &upload.key,
    )
    .await
    {
        Ok(Recorded::Won) => {
            tracing::info!(operator_id = %who, "document stored");
            stored(StatusCode::CREATED, &name)
        }
        Ok(Recorded::Lost(held)) => {
            // The winner's object is the row's; this request's is in no row.
            discard(inner, store, &upload.key, who).await;
            already_stored(held, kind, &name)
        }
        Ok(Recorded::KeyHeld) => {
            // The key may be another row's object: it is not deleted.
            inner.warn(
                Warning::KeyHeld,
                who,
                "the object store issued a key another table holds",
                "",
            );
            internal()
        }
        Err(RecordFailure::Statement(error)) => {
            discard(inner, store, &upload.key, who).await;
            db_failure(inner, who, &error)
        }
        Err(RecordFailure::Commit(error)) => {
            // Whether the row committed is unknown, so the object may be one a row names: it is
            // kept. If the row is not there, the object is one that nothing names, and a later
            // store of the same bytes makes its own.
            db_failure(inner, who, &error)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The list

/// The read: `$1` the tenant, `$2` and `$3` the name and digest of the last document of the page
/// before, both null for the first page, `$4` the most rows, `$5` the only kind listed, or null
/// for all. The order and the comparison with the cursor are byte order, whatever the database's
/// collation; a plan, which has no variant name, sorts as the empty name, before every document.
const LIST_SQL: &str = "SELECT digest, kind, variant_name, \
         CASE WHEN kind = 'ecuDocument' THEN part_numbers END AS part_numbers, \
         CASE WHEN kind = 'ecuDocument' THEN sw_versions END AS sw_versions, \
         source_format, \
         CASE WHEN kind = 'ecuDocument' THEN actuator_test END AS actuator_test, \
         schema_version \
     FROM ir_documents \
     WHERE tenant_id = $1::uuid \
       AND ($5::text IS NULL OR kind = $5) \
       AND ($2::text IS NULL \
           OR (COALESCE(variant_name, '') COLLATE \"C\", digest COLLATE \"C\") > ($2, $3)) \
     ORDER BY COALESCE(variant_name, '') COLLATE \"C\", digest COLLATE \"C\" \
     LIMIT $4";

/// A listed document: what its row holds that a caller is shown. The members that describe an
/// ECU document are null for a plan.
#[derive(Debug, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    digest: String,
    kind: String,
    variant_name: Option<String>,
    part_numbers: Option<Vec<String>>,
    sw_versions: Option<Vec<String>>,
    source_format: Option<String>,
    actuator_test: Option<bool>,
    schema_version: i32,
}

/// Where a page ends: the next one starts after this name and digest.
#[derive(Debug, PartialEq, Eq)]
struct Position {
    variant_name: String,
    digest: String,
}

impl Position {
    /// The cursor's text ([`cursor`]) of the two values.
    fn cursor(&self) -> String {
        cursor::encode(&json!([self.variant_name, self.digest]))
    }

    /// The position `cursor` names, refusing a text that [`Position::cursor`] cannot have
    /// written. The two values are held to what a row may hold ([`text`], a digest), so no other
    /// value reaches the database.
    fn parse(cursor: &str) -> Result<Position, QueryError> {
        let (variant_name, digest): (String, String) = cursor::decode(cursor)?;
        if text(&variant_name).is_none() || !is_digest(&digest) {
            return Err(QueryError::Values);
        }
        Ok(Position {
            variant_name,
            digest,
        })
    }
}

/// Why the query of a list request is refused.
#[derive(Debug, thiserror::Error)]
enum QueryError {
    #[error("a parameter is unknown, repeated or has no value")]
    Parameter,
    #[error("limit is not a number from 1 to {MAX_LIMIT}")]
    Limit,
    #[error("kind is not ecuDocument or identificationPlan")]
    Kind,
    #[error(transparent)]
    Cursor(#[from] cursor::CursorError),
    #[error("the cursor's values are not ones a row holds")]
    Values,
}

/// What a list request asks for.
#[derive(Debug, PartialEq, Eq)]
struct PageQuery {
    limit: usize,
    after: Option<Position>,
    kind: Option<DocumentKind>,
}

/// The query of a list request: at most one `limit` (1 to [`MAX_LIMIT`], in digits), one
/// `cursor` and one `kind`, and nothing else. Nothing is percent-decoded: no value needs an
/// escape.
fn page_query(query: Option<&str>) -> Result<PageQuery, QueryError> {
    let mut limit = None;
    let mut after = None;
    let mut kind = None;
    for pair in cursor::query_pairs(query) {
        match pair.ok_or(QueryError::Parameter)? {
            ("limit", value) if limit.is_none() => limit = Some(page_limit(value)?),
            ("cursor", value) if after.is_none() => after = Some(Position::parse(value)?),
            ("kind", value) if kind.is_none() => {
                kind = Some(DocumentKind::parse(value).ok_or(QueryError::Kind)?);
            }
            _ => return Err(QueryError::Parameter),
        }
    }
    Ok(PageQuery {
        limit: limit.unwrap_or(DEFAULT_LIMIT),
        after,
        kind,
    })
}

/// A `limit` value: digits only (no sign), 1 to [`MAX_LIMIT`].
fn page_limit(value: &str) -> Result<usize, QueryError> {
    value
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| value.parse().ok())
        .flatten()
        .filter(|limit| (1..=MAX_LIMIT).contains(limit))
        .ok_or(QueryError::Limit)
}

/// The documents of the tenant after `query.after`, one more than the limit when there are that
/// many, which tells that another page follows.
async fn read_page(
    pool: &PgPool,
    tenant: &str,
    query: &PageQuery,
) -> Result<Vec<Summary>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let after = query.after.as_ref();
    sqlx::query_as(LIST_SQL)
        .bind(tenant)
        .bind(after.map(|p| p.variant_name.as_str()))
        .bind(after.map(|p| p.digest.as_str()))
        // At most `MAX_LIMIT + 1`, so it fits.
        .bind(i64::try_from(query.limit + 1).unwrap_or(i64::MAX))
        .bind(query.kind.map(DocumentKind::name))
        .fetch_all(&mut *tx)
        .await
}

/// The answer's body: the first `limit` of `rows`, and `nextCursor` when there are more.
fn page(mut rows: Vec<Summary>, limit: usize) -> serde_json::Value {
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| more).map(|last| {
        Position {
            variant_name: last.variant_name.clone().unwrap_or_default(),
            digest: last.digest.clone(),
        }
        .cursor()
    });
    let mut body = json!({ "documents": rows });
    if let Some(next) = next {
        body["nextCursor"] = next.into();
    }
    body
}

/// `GET /api/v1/documents`: 200 with a page of the caller's tenant's documents, ordered by
/// variant name and then digest.
///
/// The first step that applies answers: the session layer (401, 503, 500), the query (400), the
/// caller's permission (the role `worker` with no scope, else 403) and the read (503, 500).
pub async fn list(
    State(docs): State<Documents>,
    Extension(operator): Extension<SessionOperator>,
    RawQuery(query): RawQuery,
) -> Response {
    let inner = &*docs.0;
    let query = match page_query(query.as_deref()) {
        Ok(query) => query,
        Err(error) => {
            // At `debug`: any signed-in caller can send one.
            tracing::debug!(error = %error, "a document list's query is refused");
            return problem(
                StatusCode::BAD_REQUEST,
                "The query may hold one limit from 1 to 200, one cursor of an earlier page and \
                 one kind, and nothing else",
            );
        }
    };
    let who = operator.operator_id.as_str();
    match is_unscoped_worker(&inner.pool, &operator.tenant_id, who).await {
        Ok(true) => {}
        Ok(false) => {
            inner.warn(
                Warning::NotWorker,
                who,
                "refused: the caller is not a worker with an empty scope",
                "",
            );
            return problem(StatusCode::FORBIDDEN, "Not permitted to list documents");
        }
        Err(error) => return db_failure(inner, who, &error),
    }
    match read_page(&inner.pool, &operator.tenant_id, &query).await {
        Ok(rows) => ok_json(page(rows, query.limit)),
        Err(error) => db_failure(inner, who, &error),
    }
}

/// Deletes an object no row names, best effort: a failure is logged and the answer stays what
/// it was.
async fn discard(inner: &Inner, store: &dyn MultipartStore, key: &ObjectKey, operator: &str) {
    if let Err(error) = store.delete(key).await {
        inner.warn(
            Warning::Cleanup,
            operator,
            "an object nothing names could not be deleted",
            &error.to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diag_ir::IR_SCHEMA_VERSION;
    use diag_ir::declaration::{EcuDocumentT, EcuVariantT, encode_ecu_document};

    /// The bytes of a document with these header strings (`diag-ir`'s types are non-exhaustive,
    /// so they are filled in field by field).
    fn encoded(format: &str, digest: &str, variant: EcuVariantT) -> Vec<u8> {
        let mut document = EcuDocumentT::default();
        document.schema_version = IR_SCHEMA_VERSION;
        document.source_format = Some(format.to_owned());
        document.source_digest = Some(digest.to_owned());
        document.variant = Some(Box::new(variant));
        encode_ecu_document(&document)
    }

    #[test]
    fn a_logged_reason_is_cut_and_says_so() {
        let short = "a".repeat(MAX_LOGGED_REASON);
        assert_eq!(bounded_reason(short.clone()), short);
        // Cut between characters, not inside one.
        let long = "\u{e9}".repeat(100_000);
        let cut = bounded_reason(long);
        assert!(cut.ends_with("(truncated)"), "{cut}");
        assert!(cut.chars().count() < MAX_LOGGED_REASON + 20);
    }

    fn document(variant: EcuVariantT) -> Vec<u8> {
        encoded("odx", &"ab".repeat(32), variant)
    }

    fn named(name: &str) -> EcuVariantT {
        let mut variant = EcuVariantT::default();
        variant.short_name = Some(name.to_owned());
        variant
    }

    fn judged(variant: EcuVariantT) -> Option<Meta> {
        judge_document(&document(variant))
    }

    // R12
    #[test]
    fn metadata_is_bounded_and_free_of_control_characters() {
        let mut variant = named("Engine");
        variant.part_numbers = Some(vec!["P-1".to_owned(), "P-2".to_owned()]);
        variant.sw_versions = Some(vec!["1.0".to_owned()]);
        let meta = judged(variant).expect("a document within the bounds");
        assert_eq!(meta.variant_name, "Engine");
        assert_eq!(meta.part_numbers, ["P-1", "P-2"]);
        assert_eq!(meta.sw_versions, ["1.0"]);
        assert_eq!(meta.source_format, "odx");
        assert_eq!(
            meta.schema_version,
            i32::try_from(IR_SCHEMA_VERSION).expect("the schema version fits an i32")
        );

        // The names of a variant: present, not empty, within the bound, no control character.
        let longest = "n".repeat(MAX_TEXT);
        assert!(judged(named(&longest)).is_some());
        assert!(judged(named(&format!("{longest}n"))).is_none());
        assert!(judged(EcuVariantT::default()).is_none());
        assert!(judged(named("")).is_none());
        for bad in [
            "a\0b",
            "a\nb",
            "a\tb",
            "\u{7f}",
            "\u{85}",
            "a\u{200B}b",
            "a\u{200F}b",
            "a\u{202E}b",
            "a\u{2060}b",
            "a\u{2066}b",
            "a\u{2069}b",
            "a\u{FEFF}b",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            assert!(judged(named(bad)).is_none(), "{bad:?}");
        }
        // Text that is not ASCII is allowed, counted in bytes.
        assert!(judged(named("Motorsteuerung ä")).is_some());
        let wide = "ä".repeat(MAX_TEXT / 2);
        assert!(judged(named(&wide)).is_some());
        assert!(judged(named(&format!("{wide}ä"))).is_none());

        // The lists: the count and each string.
        let list = |n: usize| (0..n).map(|i| format!("v{i}")).collect::<Vec<_>>();
        let mut variant = named("Engine");
        variant.part_numbers = Some(list(MAX_LIST));
        variant.sw_versions = Some(list(MAX_LIST));
        assert!(judged(variant).is_some());
        let mut variant = named("Engine");
        variant.part_numbers = Some(list(MAX_LIST + 1));
        assert!(judged(variant).is_none());
        let mut variant = named("Engine");
        variant.sw_versions = Some(list(MAX_LIST + 1));
        assert!(judged(variant).is_none());
        for field in 0..2 {
            let mut variant = named("Engine");
            let bad = Some(vec!["fine".to_owned(), "x\0y".to_owned()]);
            if field == 0 {
                variant.part_numbers = bad;
            } else {
                variant.sw_versions = bad;
            }
            assert!(judged(variant).is_none(), "field {field}");
            let mut variant = named("Engine");
            let long = Some(vec!["v".repeat(MAX_TEXT + 1)]);
            if field == 0 {
                variant.part_numbers = long;
            } else {
                variant.sw_versions = long;
            }
            assert!(judged(variant).is_none(), "long field {field}");
        }

        // The header strings of the document.
        let bytes = encoded("od\0x", "", named("Engine"));
        assert!(judge_document(&bytes).is_none());
        let bytes = encoded("odx", &"d".repeat(MAX_TEXT + 1), named("Engine"));
        assert!(judge_document(&bytes).is_none());
    }

    #[test]
    fn the_content_type_is_exactly_one_octet_stream() {
        let with = |values: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
            }
            is_octet_stream(&headers)
        };
        assert!(with(&["application/octet-stream"]));
        assert!(with(&["Application/Octet-Stream; x=y"]));
        assert!(!with(&[]));
        assert!(!with(&["application/json"]));
        assert!(!with(&[
            "application/octet-stream",
            "application/octet-stream"
        ]));
    }
}
