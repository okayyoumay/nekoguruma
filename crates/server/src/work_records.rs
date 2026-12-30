//! Work records (design 4.3.1, ADR-585): `POST /api/v1/datasets/{datasetId}/records`,
//! `GET /api/v1/datasets/{datasetId}/records`, `GET /api/v1/records/{recordId}`,
//! `GET /api/v1/records/{recordId}/history` and, in [`item`], the write of one item.
//!
//! A record belongs to a `procedure` dataset and names one stored version of a record template.
//! A dataset has at most one record per template version. Whoever reads the dataset reads its
//! records and their history; creating one or writing an item also needs the role `worker` with
//! no scope. A record is removed with
//! its dataset. Everyone who may not read the dataset gets the 404 of `GET /api/v1/jobs/{jobId}`
//! for no job.
//!
//! A creation is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (403 for the Origin, 401, 503, 500), the dataset's ID
//! (404), the read rule (404) and the role (403) in a transaction of their own, the body (at most
//! [`MAX_BODY`] bytes, 413; within 5 seconds, 408; broken, 400), the Content-Type and the body's
//! members (400), and then one transaction that judges the access again (404, 403), the template
//! version (422) and the record's ID and place (200 for the same request again, 422, 409) before
//! it inserts the record with its audit row and its change ([`crate::change_feed`]) (201).
//!
//! A record that is answered is judged against its template version ([`judgement`]): `complete`,
//! `missingRequired` and `failed`, or `failedCount` in a list (design 4.3.1, ADR-602).

mod document;
pub mod item;
mod judgement;
pub(crate) mod value;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::value::RawValue;
use shared_proto::is_canonical_uuid;
use sqlx::{PgConnection, PgPool};

use crate::audit;
use crate::change_feed::{self, Change};
use crate::datasets::{Hold, readable_job};
use crate::db;
use crate::health::may_log;
use crate::job_results::json_bytes_response;
use crate::jobs::{NO_SUCH_JOB, no_such_job, path_job_id};
use crate::operator_session::SessionOperator;
use crate::problem::{Problem, database_failure};
use crate::record_templates::template::{self, Object};
use crate::register::{bounded_body_within, closing, is_json};
use document::{DamagedTemplate, stored_template};

/// The path of a dataset's records: creation and list.
pub const PATH: &str = "/api/v1/datasets/{datasetId}/records";
/// The path of one record.
pub const RECORD_PATH: &str = "/api/v1/records/{recordId}";
/// The path of a record's history.
pub const HISTORY_PATH: &str = "/api/v1/records/{recordId}/history";
/// The largest creation request, in bytes; exactly this many pass.
pub const MAX_BODY: usize = 4096;
/// A refusal, or a database failure, is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);
/// The title of the 500.
pub(crate) const FAILED: &str = "The request failed";

/// The members of a `WorkRecordItem` document of the row `i`, as a call of `json_build_object`.
macro_rules! item_object {
    () => {
        concat!(
            "json_build_object('itemId', i.item_id, 'value', i.value, 'version', i.version, \
             'verdict', i.verdict, 'origin', i.origin, 'updatedBy', i.updated_by, 'updatedAt', ",
            db::utc_micros!("i.updated_at"),
            ")"
        )
    };
}
use item_object;

/// Each record that `$filter` names of the tenant (`$1`), oldest first: its `WorkRecord` document
/// with the items that have a row, in the byte order of their IDs, and its template version's ID,
/// number and body. One statement, so that each record is judged as it was at one moment.
macro_rules! records_sql {
    ($filter:literal) => {
        concat!(
            "SELECT json_build_object('recordId', r.id, 'datasetId', r.dataset_id, \
             'templateId', r.template_id, 'templateVersion', r.template_version, \
             'version', r.version, 'createdBy', r.created_by, 'createdAt', ",
            db::utc_micros!("r.created_at"),
            ", 'items', coalesce((SELECT json_agg(",
            item_object!(),
            " ORDER BY i.item_id COLLATE \"C\") \
             FROM work_record_items i \
             WHERE i.tenant_id = r.tenant_id AND i.record_id = r.id), '[]'::json))::text, \
             t.id, t.version, t.body \
             FROM work_records r \
             JOIN record_templates t ON t.tenant_id = r.tenant_id AND t.id = r.template_id \
                 AND t.version = r.template_version \
             WHERE r.tenant_id = $1::uuid AND ",
            $filter,
            " ORDER BY r.created_at, r.id"
        )
    };
}

/// The record `$2`.
const RECORD_SQL: &str = records_sql!("r.id = $2::uuid");

/// The records of the dataset `$2`.
const LIST_SQL: &str = records_sql!("r.dataset_id = $2::uuid");

/// The history of a record (`$1` tenant, `$2` record), by the time of the edit, then item ID,
/// then item version.
const HISTORY_SQL: &str = concat!(
    "SELECT json_build_object('history', coalesce((SELECT json_agg(json_build_object( \
         'itemId', h.item_id, 'version', h.version, 'baseValue', h.base_value, \
         'newValue', h.new_value, 'verdict', h.verdict, 'reason', h.reason, \
         'editorId', h.editor_id, 'editedAt', ",
    db::utc_micros!("h.edited_at"),
    ") ORDER BY h.edited_at, h.item_id COLLATE \"C\", h.version) \
     FROM work_record_history h \
     WHERE h.tenant_id = r.tenant_id AND h.record_id = r.id), '[]'::json))::text \
     FROM work_records r WHERE r.tenant_id = $1::uuid AND r.id = $2::uuid"
);

/// What the routes of one kind of record write about a dataset, as their answers and log lines
/// name it.
#[derive(Debug)]
pub(crate) struct Subject {
    pub(crate) one: &'static str,
    pub(crate) many: &'static str,
    /// The title of the 403.
    pub(crate) forbidden: &'static str,
    /// The title of the 503.
    pub(crate) unavailable: &'static str,
}

const WORK_RECORDS: Subject = Subject {
    one: "work record",
    many: "work records",
    forbidden: "Not permitted to write work records",
    unavailable: "Work records unavailable",
};

/// The state of the routes: the pool and the log gates.
#[derive(Debug, Clone)]
pub struct WorkRecords(Arc<Inner>);

/// The pool, the log gates and the refusals of the routes that write about a dataset, shared with
/// [`crate::annotations`].
#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) pool: PgPool,
    subject: &'static Subject,
    not_worker: Mutex<Option<Instant>>,
    database: [Mutex<Option<Instant>>; 2],
}

impl WorkRecords {
    pub fn new(pool: PgPool) -> WorkRecords {
        WorkRecords(Arc::new(Inner::new(pool, &WORK_RECORDS)))
    }
}

impl Inner {
    pub(crate) fn new(pool: PgPool, subject: &'static Subject) -> Inner {
        Inner {
            pool,
            subject,
            not_worker: Mutex::new(None),
            database: [Mutex::new(None), Mutex::new(None)],
        }
    }

    pub(crate) fn database_failure(&self, error: &sqlx::Error) -> Response {
        database_failure(
            error,
            self.subject.many,
            [self.subject.unavailable, FAILED],
            [&self.database[0], &self.database[1]],
            Instant::now(),
            LOG_EVERY,
        )
        .into_response()
    }

    fn not_permitted(&self, operator: &SessionOperator) -> Response {
        if may_log(&self.not_worker, Instant::now(), LOG_EVERY) {
            tracing::warn!(
                operator_id = %operator.operator_id,
                "{} refused: the caller is not a worker with an empty scope",
                self.subject.one
            );
        }
        closing(StatusCode::FORBIDDEN, self.subject.forbidden)
    }

    /// The answer to a refusal before the body is read, which ends the connection.
    pub(crate) fn refused_unread(&self, operator: &SessionOperator, refusal: Refusal) -> Response {
        match refusal {
            Refusal::NoDataset => closing(StatusCode::NOT_FOUND, NO_SUCH_JOB),
            Refusal::NotWorker => self.not_permitted(operator),
        }
    }

    /// The answer to a refusal of the writing transaction.
    pub(crate) fn refused(&self, operator: &SessionOperator, refusal: Refusal) -> Response {
        match refusal {
            Refusal::NoDataset => no_such_job().into_response(),
            Refusal::NotWorker => self.not_permitted(operator),
        }
    }

    /// The answer to an audit row that is not there.
    pub(crate) fn write_failure(&self, error: &audit::WriteError) -> Response {
        match error {
            audit::WriteError::Database(error) => self.database_failure(error),
            error @ audit::WriteError::Count(_) => {
                tracing::error!(error = %error, "{} failed", self.subject.many);
                Problem::new(StatusCode::INTERNAL_SERVER_ERROR, FAILED).into_response()
            }
        }
    }

    /// The answer to a read that failed.
    fn read_failure(&self, error: ReadError) -> Response {
        match error {
            ReadError::Database(error) => self.database_failure(&error),
            ReadError::Template(damaged) => damaged.answer().into_response(),
            ReadError::Document(error) => {
                tracing::error!(error = %error, "{} failed", self.subject.many);
                Problem::new(StatusCode::INTERNAL_SERVER_ERROR, FAILED).into_response()
            }
        }
    }

    /// The answer of a list of what is bound to a dataset: `list` is read when the caller reads
    /// the dataset.
    pub(crate) async fn answer_list(
        &self,
        operator: &SessionOperator,
        dataset_id: Result<Path<String>, PathRejection>,
        list: List,
    ) -> Response {
        let dataset = match path_job_id(dataset_id) {
            Ok(dataset) if is_canonical_uuid(&dataset) => dataset,
            Ok(_) => return no_such_job().into_response(),
            Err(problem) => return problem.into_response(),
        };
        match read_list(&self.pool, operator, &dataset, list).await {
            Ok(Some(document)) => json_bytes_response(Bytes::from(document)),
            Ok(None) => no_such_job().into_response(),
            Err(error) => self.read_failure(error),
        }
    }
}

/// What a list of a dataset is read from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum List {
    /// The query makes the document of the tenant (`$1`) and the dataset (`$2`).
    Document(&'static str),
    /// The dataset's work records, each judged.
    WorkRecords,
}

/// Why a read of work records or annotations failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Template(#[from] DamagedTemplate),
    #[error("a stored document does not read back: {0}")]
    Document(#[from] serde_json::Error),
}

/// A row of [`records_sql`]: the document, then the template version's ID, number and body.
type RecordRow = (String, String, i32, String);

/// The `WorkRecord` of one row.
fn judged_record((document, id, version, body): RecordRow) -> Result<String, ReadError> {
    let template = stored_template(id, version, &body)?;
    Ok(document::judge(&document, &template)?.record()?)
}

/// The `WorkRecord` of a record, `None` when there is none.
async fn record_document(
    tx: &mut PgConnection,
    tenant: &str,
    record: &str,
) -> Result<Option<String>, ReadError> {
    let row: Option<RecordRow> = sqlx::query_as(RECORD_SQL)
        .bind(tenant)
        .bind(record)
        .fetch_optional(tx)
        .await?;
    row.map(judged_record).transpose()
}

/// The list of a dataset's work records.
async fn record_list(
    tx: &mut PgConnection,
    tenant: &str,
    dataset: &str,
) -> Result<String, ReadError> {
    #[derive(serde::Serialize)]
    struct Records {
        records: Vec<Box<RawValue>>,
    }
    let rows: Vec<RecordRow> = sqlx::query_as(LIST_SQL)
        .bind(tenant)
        .bind(dataset)
        .fetch_all(tx)
        .await?;
    let records = rows
        .into_iter()
        .map(|(document, id, version, body)| {
            let template = stored_template(id, version, &body)?;
            Ok(document::judge(&document, &template)?.summary()?)
        })
        .collect::<Result<_, ReadError>>()?;
    Ok(serde_json::to_string(&Records { records })?)
}

/// A creation request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewRecord {
    record_id: String,
    template_id: String,
    template_version: i32,
}

/// Whether `id` is a UUIDv7 as a canonical lowercase UUID: version 7 and variant `10`. The time
/// in it is not judged (design 16.3).
pub(crate) fn is_uuid_v7(id: &str) -> bool {
    is_canonical_uuid(id)
        && id.as_bytes()[14] == b'7'
        && matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b')
}

/// The request a body holds: an object of exactly the three members, the record's ID a UUIDv7,
/// the template's ID one a template can have and the version a positive integer.
fn new_record(body: &[u8]) -> Option<NewRecord> {
    // Refusals are logged at `debug`: the client's own mistake.
    let Object(new) = serde_json::from_slice::<Object<NewRecord>>(body)
        .inspect_err(|error| {
            tracing::debug!(error = %error, "a work record request is refused");
        })
        .ok()?;
    let reason = if !is_uuid_v7(&new.record_id) {
        "the record ID is no UUIDv7"
    } else if !template::is_id(&new.template_id) {
        "the template ID is no template's"
    } else if new.template_version < 1 {
        "the template version is below 1"
    } else {
        return Some(new);
    };
    tracing::debug!(error = reason, "a work record request is refused");
    None
}

/// Why the caller may not write a record of the dataset.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Refusal {
    /// The caller reads no `procedure` dataset of this ID, or no record of it.
    NoDataset,
    /// The caller reads it and is no worker with an empty scope.
    NotWorker,
}

/// The read rule of the dataset, then the role.
pub(crate) async fn writer(
    tx: &mut PgConnection,
    operator: &SessionOperator,
    dataset: &str,
    hold: Hold,
) -> Result<Option<Refusal>, sqlx::Error> {
    if readable_job(tx, operator, dataset, hold).await?.is_none() {
        return Ok(Some(Refusal::NoDataset));
    }
    let worker = db::holds_role_in(
        tx,
        concat!("SELECT ", db::worker_unscoped!()),
        &operator.tenant_id,
        &operator.operator_id,
    )
    .await?;
    Ok((!worker).then_some(Refusal::NotWorker))
}

/// What [`record_dataset`] locks until its transaction ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock {
    Nothing,
    /// The record's row, for a write of the record.
    Record,
}

/// The dataset of the record. `record` is a canonical UUID.
async fn record_dataset(
    tx: &mut PgConnection,
    tenant: &str,
    record: &str,
    lock: Lock,
) -> Result<Option<String>, sqlx::Error> {
    macro_rules! dataset_of_record {
        () => {
            "SELECT dataset_id::text FROM work_records \
             WHERE tenant_id = $1::uuid AND id = $2::uuid"
        };
    }
    let query = match lock {
        Lock::Nothing => dataset_of_record!(),
        Lock::Record => concat!(dataset_of_record!(), " FOR UPDATE"),
    };
    let dataset: Option<(String,)> = sqlx::query_as(query)
        .bind(tenant)
        .bind(record)
        .fetch_optional(tx)
        .await?;
    Ok(dataset.map(|(dataset,)| dataset))
}

/// What a write names in its path, as the path gave it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Target<'a> {
    Dataset(&'a str),
    Record(&'a str),
}

/// [`writer`] in a transaction of its own, before the body is read.
pub(crate) async fn writer_before_the_body(
    pool: &PgPool,
    operator: &SessionOperator,
    target: Target<'_>,
) -> Result<Option<Refusal>, sqlx::Error> {
    let (Target::Dataset(id) | Target::Record(id)) = target;
    if !is_canonical_uuid(id) {
        return Ok(Some(Refusal::NoDataset));
    }
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let dataset = match target {
        Target::Dataset(dataset) => Some(dataset.to_owned()),
        Target::Record(record) => {
            record_dataset(&mut tx, &operator.tenant_id, record, Lock::Nothing).await?
        }
    };
    let Some(dataset) = dataset else {
        return Ok(Some(Refusal::NoDataset));
    };
    writer(&mut tx, operator, &dataset, Hold::Nothing).await
}

/// The request of a write, from a body of at most `limit` bytes that is sent as JSON and that
/// `parse` takes; else the answer, a 400 of the title `invalid` for the last two.
pub(crate) async fn parsed_body<T>(
    request: Request,
    limit: usize,
    parse: fn(&[u8]) -> Option<T>,
    invalid: &'static str,
) -> Result<T, Response> {
    let (parts, body) = request.into_parts();
    let bytes = bounded_body_within(body, limit).await?;
    is_json(&parts.headers)
        .then(|| parse(&bytes))
        .flatten()
        .ok_or_else(|| Problem::new(StatusCode::BAD_REQUEST, invalid).into_response())
}

/// What the creating transaction decided. Only `Created` wrote anything.
enum Creation {
    Refused(Refusal),
    TemplateNotStored,
    /// The record ID belongs to a record of another dataset or template version.
    IdInUse,
    /// The dataset has a record of this template version under another ID.
    RecordExists,
    /// The record's document cannot be made; a record this request made is not kept.
    Unreadable(ReadError),
    /// The record's document.
    Created(String),
    /// The record's document, which the same request made before.
    Repeated(String),
}

/// The creating transaction. Read committed is stated: the read after an insert that found the
/// record or its place taken must see the row another request committed. An early return drops
/// the transaction, which rolls back.
async fn insert(
    pool: &PgPool,
    operator: &SessionOperator,
    dataset: &str,
    new: &NewRecord,
) -> Result<Creation, audit::WriteError> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    if let Some(refusal) = writer(&mut tx, operator, dataset, Hold::Dataset).await? {
        return Ok(Creation::Refused(refusal));
    }
    let (stored,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM record_templates \
         WHERE tenant_id = $1::uuid AND id = $2 AND version = $3)",
    )
    .bind(tenant)
    .bind(&new.template_id)
    .bind(new.template_version)
    .fetch_one(&mut *tx)
    .await?;
    if !stored {
        return Ok(Creation::TemplateNotStored);
    }
    let mut retried = false;
    let made = loop {
        // No conflict target: the record's ID and its place are both arbiters.
        let made = sqlx::query(
            "INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                 template_version, created_by) \
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6::uuid) ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(&new.record_id)
        .bind(dataset)
        .bind(&new.template_id)
        .bind(new.template_version)
        .bind(&operator.operator_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if made {
            break true;
        }
        let same: Option<(bool,)> = sqlx::query_as(
            "SELECT dataset_id = $3::uuid AND template_id = $4 AND template_version = $5 \
             FROM work_records WHERE tenant_id = $1::uuid AND id = $2::uuid",
        )
        .bind(tenant)
        .bind(&new.record_id)
        .bind(dataset)
        .bind(&new.template_id)
        .bind(new.template_version)
        .fetch_optional(&mut *tx)
        .await?;
        match same {
            Some((true,)) => break false,
            Some((false,)) => return Ok(Creation::IdInUse),
            // The place is another record's, or the record that held the ID went with its
            // dataset after the insert met it. A second insert tells the two apart: the
            // dataset's lock keeps a record in this place from going.
            None if retried => return Ok(Creation::RecordExists),
            None => retried = true,
        }
    };
    let document = match record_document(&mut tx, tenant, &new.record_id).await {
        Ok(Some(document)) => document,
        // The record was inserted or found under the dataset's lock, so it is there.
        Ok(None) => return Err(sqlx::Error::RowNotFound.into()),
        Err(error) => return Ok(Creation::Unreadable(error)),
    };
    if !made {
        return Ok(Creation::Repeated(document));
    }
    audit::work_record_created(
        &mut tx,
        tenant,
        &operator.operator_id,
        &new.record_id,
        dataset,
        &new.template_id,
        new.template_version,
    )
    .await?;
    let change = Change::WorkRecordCreated {
        record: &new.record_id,
    };
    change_feed::append(&mut tx, tenant, dataset, change).await?;
    tx.commit().await?;
    Ok(Creation::Created(document))
}

/// The 201 or 200 of a creation.
fn record_response(status: StatusCode, record_id: &str, document: String) -> Response {
    let mut response = json_bytes_response(Bytes::from(document));
    *response.status_mut() = status;
    let location = RECORD_PATH.replace("{recordId}", record_id);
    let location = HeaderValue::from_str(&location).unwrap_or_else(|error| {
        panic!("a record ID is a UUID's text, so {location:?} is a header value: {error}")
    });
    response.headers_mut().insert(header::LOCATION, location);
    response
}

/// `POST /api/v1/datasets/{datasetId}/records`: 201 with the `WorkRecord` this request made, or
/// 200 with it as it is now when the same request made it before.
pub async fn create(
    State(records): State<WorkRecords>,
    Extension(operator): Extension<SessionOperator>,
    dataset_id: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let inner = &*records.0;
    let dataset = match path_job_id(dataset_id) {
        Ok(dataset) => dataset,
        // The path holds no ID. The body is unread, so the connection ends.
        Err(_) => return closing(StatusCode::NOT_FOUND, NO_SUCH_JOB),
    };
    match writer_before_the_body(&inner.pool, &operator, Target::Dataset(&dataset)).await {
        Ok(None) => {}
        Ok(Some(refusal)) => return inner.refused_unread(&operator, refusal),
        Err(error) => return inner.database_failure(&error),
    }
    let invalid = "The body is not a request for a work record";
    let new = match parsed_body(request, MAX_BODY, new_record, invalid).await {
        Ok(new) => new,
        Err(response) => return response,
    };
    let creation = match insert(&inner.pool, &operator, &dataset, &new).await {
        Ok(creation) => creation,
        Err(error) => return inner.write_failure(&error),
    };
    match creation {
        Creation::Created(document) => {
            tracing::info!(operator_id = %operator.operator_id, "work record created");
            record_response(StatusCode::CREATED, &new.record_id, document)
        }
        Creation::Repeated(document) => record_response(StatusCode::OK, &new.record_id, document),
        Creation::Refused(refusal) => inner.refused(&operator, refusal),
        Creation::Unreadable(error) => inner.read_failure(error),
        Creation::TemplateNotStored => Problem::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The named record template version is not stored",
            "RECORD_TEMPLATE_NOT_STORED",
        )
        .into_response(),
        Creation::IdInUse => Problem::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The record ID belongs to another record",
            "RECORD_ID_IN_USE",
        )
        .into_response(),
        Creation::RecordExists => Problem::with_code(
            StatusCode::CONFLICT,
            "The dataset has a record of this template version",
            "RECORD_EXISTS",
        )
        .into_response(),
    }
}

/// The list document of a dataset the caller reads. `dataset` is a canonical UUID.
async fn read_list(
    pool: &PgPool,
    operator: &SessionOperator,
    dataset: &str,
    list: List,
) -> Result<Option<String>, ReadError> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    if readable_job(&mut tx, operator, dataset, Hold::Nothing)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let document = match list {
        List::Document(query) => {
            let (document,): (String,) = sqlx::query_as(query)
                .bind(&operator.tenant_id)
                .bind(dataset)
                .fetch_one(&mut *tx)
                .await?;
            document
        }
        List::WorkRecords => record_list(&mut tx, &operator.tenant_id, dataset).await?,
    };
    Ok(Some(document))
}

/// What is read of one record.
#[derive(Debug, Clone, Copy)]
enum Read {
    Record,
    History,
}

/// The document of a record whose dataset the caller reads. `record` is a canonical UUID.
async fn read_of_record(
    pool: &PgPool,
    operator: &SessionOperator,
    record: &str,
    read: Read,
) -> Result<Option<String>, ReadError> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let Some(dataset) = record_dataset(&mut tx, &operator.tenant_id, record, Lock::Nothing).await?
    else {
        return Ok(None);
    };
    if readable_job(&mut tx, operator, &dataset, Hold::Nothing)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    // No row when the dataset was removed since the first read.
    Ok(match read {
        Read::Record => record_document(&mut tx, &operator.tenant_id, record).await?,
        Read::History => {
            let document: Option<(String,)> = sqlx::query_as(HISTORY_SQL)
                .bind(&operator.tenant_id)
                .bind(record)
                .fetch_optional(&mut *tx)
                .await?;
            document.map(|(document,)| document)
        }
    })
}

/// `GET /api/v1/datasets/{datasetId}/records`: 200 with the dataset's records, without their
/// items, each with `complete` and `failedCount`.
pub async fn list(
    State(records): State<WorkRecords>,
    Extension(operator): Extension<SessionOperator>,
    dataset_id: Result<Path<String>, PathRejection>,
) -> Response {
    records
        .0
        .answer_list(&operator, dataset_id, List::WorkRecords)
        .await
}

/// The answer of a read of one record.
async fn answer_read(
    records: &WorkRecords,
    operator: &SessionOperator,
    record_id: Result<Path<String>, PathRejection>,
    read: Read,
) -> Response {
    let inner = &*records.0;
    let record = match path_job_id(record_id) {
        Ok(record) if is_canonical_uuid(&record) => record,
        Ok(_) => return no_such_job().into_response(),
        Err(problem) => return problem.into_response(),
    };
    match read_of_record(&inner.pool, operator, &record, read).await {
        Ok(Some(document)) => json_bytes_response(Bytes::from(document)),
        Ok(None) => no_such_job().into_response(),
        Err(error) => inner.read_failure(error),
    }
}

/// `GET /api/v1/records/{recordId}`: 200 with the `WorkRecord` and its items.
pub async fn read(
    State(records): State<WorkRecords>,
    Extension(operator): Extension<SessionOperator>,
    record_id: Result<Path<String>, PathRejection>,
) -> Response {
    answer_read(&records, &operator, record_id, Read::Record).await
}

/// `GET /api/v1/records/{recordId}/history`: 200 with the record's edits.
pub async fn history(
    State(records): State<WorkRecords>,
    Extension(operator): Extension<SessionOperator>,
    record_id: Result<Path<String>, PathRejection>,
) -> Response {
    answer_read(&records, &operator, record_id, Read::History).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_canonical_uuid_of_version_7_and_the_rfc_variant_is_a_record_id() {
        for id in [
            "01890a5d-ac96-774b-8bcc-b302099a8057",
            "01890a5d-ac96-774b-9bcc-b302099a8057",
            "01890a5d-ac96-774b-abcc-b302099a8057",
            "01890a5d-ac96-774b-bbcc-b302099a8057",
        ] {
            assert!(is_uuid_v7(id), "{id}");
        }
        for id in [
            "",
            "00000000-0000-0000-0000-000000000000",
            "01890a5d-ac96-474b-8bcc-b302099a8057",
            "01890a5d-ac96-874b-8bcc-b302099a8057",
            "01890a5d-ac96-774b-7bcc-b302099a8057",
            "01890a5d-ac96-774b-cbcc-b302099a8057",
            "01890A5D-AC96-774B-8BCC-B302099A8057",
            "01890a5dac96774b8bccb302099a8057",
            "{01890a5d-ac96-774b-8bcc-b302099a8057}",
        ] {
            assert!(!is_uuid_v7(id), "{id}");
        }
    }
}
