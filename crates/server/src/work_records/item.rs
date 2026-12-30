//! `PUT /api/v1/records/{recordId}/items/{itemId}` (design 4.3.1, ADR-585): writes one item of a
//! work record against the item's version, with its history row.
//!
//! A write is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (403 for the Origin, 401, 503, 500), the path (404), the
//! read rule (404) and the role (403) in a transaction of their own, the body (at most
//! [`MAX_ITEM_BODY`] bytes, 413; within 5 seconds, 408; broken, 400), the Content-Type and the
//! body's members (400), and then one transaction that locks the record's row and judges the
//! access again (404, 403), the item (404 `NO_SUCH_ITEM`), whether it is written by hand and
//! takes the value (422), and the stored item: the value it holds already is 200 and writes
//! nothing, whatever `baseVersion` says; another version is 409; a number that changes needs a
//! reason (422). An applied write stores the value's verdict ([`super::judgement`]), judged on the
//! value as the database stores it, with the item and its history row, and appends its change to
//! the feed ([`crate::change_feed`]).

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::document::{DamagedTemplate, stored_template};
use super::{
    Inner, Lock, ReadError, Refusal, Target, WorkRecords, document, item_object, judgement,
    parsed_body, record_dataset, value, writer, writer_before_the_body,
};
use crate::change_feed::{self, Change};
use crate::datasets::Hold;
use crate::db;
use crate::job_results::json_bytes_response;
use crate::jobs::NO_SUCH_JOB;
use crate::operator_session::SessionOperator;
use crate::problem::Problem;
use crate::record_templates::template::{Item, ItemType, Object, present};
use crate::register::closing;

/// The path of one item of a record.
pub const ITEM_PATH: &str = "/api/v1/records/{recordId}/items/{itemId}";
/// The largest item write, in bytes; exactly this many pass.
pub const MAX_ITEM_BODY: usize = 65_536;
/// The longest reason, in Unicode scalar values.
const MAX_REASON: usize = 1000;

/// One item's document (`$1` tenant, `$2` record, `$3` item).
const ITEM_SQL: &str = concat!(
    "SELECT ",
    item_object!(),
    "::text FROM work_record_items i \
     WHERE i.tenant_id = $1::uuid AND i.record_id = $2::uuid AND i.item_id = $3"
);

/// Writes the item (`$1` tenant, `$2` record, `$3` item, `$4` the value's JSON, `$5` the writer,
/// `$6` the reason, `$7` the verdict) and its history row, whose base value is the one the item
/// held before, and answers the version the write made. The
/// versions are `integer`: passing `i32::MAX` takes 2^31 applied writes, and the database then
/// refuses the write.
const WRITE_SQL: &str = "WITH old AS ( \
       SELECT value FROM work_record_items \
       WHERE tenant_id = $1::uuid AND record_id = $2::uuid AND item_id = $3), \
     i AS ( \
       INSERT INTO work_record_items (tenant_id, record_id, item_id, value, origin, updated_by, \
           verdict) \
       VALUES ($1::uuid, $2::uuid, $3, $4::jsonb, 'manual', $5::uuid, $7) \
       ON CONFLICT (tenant_id, record_id, item_id) DO UPDATE SET value = excluded.value, \
           version = work_record_items.version + 1, updated_by = excluded.updated_by, \
           updated_at = clock_timestamp(), verdict = excluded.verdict \
       RETURNING *) \
     INSERT INTO work_record_history (tenant_id, record_id, item_id, version, base_value, \
         new_value, reason, editor_id, edited_at, verdict) \
     SELECT tenant_id, record_id, item_id, version, (SELECT value FROM old), value, $6, \
         updated_by, updated_at, verdict FROM i \
     RETURNING version";

/// The body of an item write.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ItemWrite {
    base_version: i32,
    /// `null` clears the item.
    value: Value,
    #[serde(default, deserialize_with = "present")]
    reason: Option<String>,
}

/// The write a body holds: an object of `baseVersion`, `value` and, optionally, `reason`. A
/// reason that is empty or only white space is none.
fn item_write(body: &[u8]) -> Option<ItemWrite> {
    // Refusals are logged at `debug`: the client's own mistake. The parser's message can quote
    // the body, which holds vehicle data: its category and position only.
    let Object(mut write) = serde_json::from_slice::<Object<ItemWrite>>(body)
        .inspect_err(|error| {
            tracing::debug!(
                category = ?error.classify(),
                line = error.line(),
                column = error.column(),
                "a work record item write is refused"
            );
        })
        .ok()?;
    let reason = write.reason.as_deref().unwrap_or_default();
    let refused = if write.base_version < 0 {
        "the base version is below 0"
    } else if reason.chars().count() > MAX_REASON {
        "the reason is too long"
    } else if value::has_refused_control(reason) {
        "the reason holds a control character"
    } else {
        if reason.trim().is_empty() {
            write.reason = None;
        }
        return Some(write);
    };
    tracing::debug!(error = refused, "a work record item write is refused");
    None
}

/// What the writing transaction decided. Only `Applied` wrote anything.
enum Written {
    Refused(Refusal),
    NoItem,
    /// The record's template version does not read back as a template.
    DamagedTemplate(DamagedTemplate),
    /// The item is not written by hand, or holds no value at all.
    NotWritable,
    InvalidValue,
    Stale,
    ReasonRequired,
    /// The item's document; it holds the value already.
    Unchanged(String),
    /// The item's document as written.
    Applied(String),
}

/// The writing transaction. It locks the record's row first, which orders the writes of a record
/// and keeps a removal of its dataset waiting; the dataset's row is not locked, since the removal
/// locks that one before the record's. An early return drops the transaction, which rolls back.
async fn apply(
    pool: &PgPool,
    operator: &SessionOperator,
    record: &str,
    item_id: &str,
    write: &ItemWrite,
) -> Result<Written, ReadError> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    let Some(dataset) = record_dataset(&mut tx, tenant, record, Lock::Record).await? else {
        return Ok(Written::Refused(Refusal::NoDataset));
    };
    if let Some(refusal) = writer(&mut tx, operator, &dataset, Hold::Nothing).await? {
        return Ok(Written::Refused(refusal));
    }
    let (template_id, version, body): (String, i32, String) = sqlx::query_as(
        "SELECT t.id, t.version, t.body FROM work_records r \
         JOIN record_templates t ON t.tenant_id = r.tenant_id AND t.id = r.template_id \
             AND t.version = r.template_version \
         WHERE r.tenant_id = $1::uuid AND r.id = $2::uuid",
    )
    .bind(tenant)
    .bind(record)
    .fetch_one(&mut *tx)
    .await?;
    let template = match stored_template(template_id, version, &body) {
        Ok(template) => template,
        Err(damaged) => return Ok(Written::DamagedTemplate(damaged)),
    };
    let Some((place, Object(item))) = template
        .items
        .iter()
        .enumerate()
        .find(|(_, Object(item))| item.id == item_id)
    else {
        return Ok(Written::NoItem);
    };
    // An item that is filled automatically takes no value by hand (design 4.3.1).
    if item.auto_fill.is_some() {
        return Ok(Written::NotWritable);
    }
    if let Err(refused) = value::judge(item, &write.value) {
        tracing::debug!(item = place, error = %refused, "a work record item write is refused");
        return Ok(match refused {
            value::Refused::Attachment => Written::NotWritable,
            _ => Written::InvalidValue,
        });
    }
    let new = (!write.value.is_null()).then(|| write.value.to_string());
    // The database compares the values: numbers by value, strings exactly.
    let stored: Option<(i32, String, bool, bool)> = sqlx::query_as(
        "SELECT version, origin, value IS NOT DISTINCT FROM $4::jsonb, value IS NOT NULL \
         FROM work_record_items \
         WHERE tenant_id = $1::uuid AND record_id = $2::uuid AND item_id = $3",
    )
    .bind(tenant)
    .bind(record)
    .bind(item_id)
    .bind(new.as_deref())
    .fetch_optional(&mut *tx)
    .await?;
    let (stored_version, same, held) = match &stored {
        Some((_, origin, _, _)) if origin == "autoFilled" => return Ok(Written::NotWritable),
        Some((version, _, same, held)) => (*version, *same, *held),
        None => (0, new.is_none(), false),
    };
    if same {
        let document = if stored.is_none() {
            json!({ "itemId": item_id, "value": null, "version": 0, "verdict": null }).to_string()
        } else {
            read_item(&mut tx, tenant, record, item).await?
        };
        return Ok(Written::Unchanged(document));
    }
    if write.base_version != stored_version {
        return Ok(Written::Stale);
    }
    if item.kind == ItemType::Number && held && write.reason.is_none() {
        return Ok(Written::ReasonRequired);
    }
    let held_from_now = as_stored(&mut tx, new.as_deref()).await?;
    let verdict = judgement::verdict(item, &held_from_now).map(judgement::Verdict::name);
    let (version,): (i32,) = sqlx::query_as(WRITE_SQL)
        .bind(tenant)
        .bind(record)
        .bind(item_id)
        .bind(new.as_deref())
        .bind(&operator.operator_id)
        .bind(write.reason.as_deref())
        .bind(verdict)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE work_records SET version = version + 1 \
         WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant)
    .bind(record)
    .execute(&mut *tx)
    .await?;
    let document = read_item(&mut tx, tenant, record, item).await?;
    let change = Change::WorkRecordItemWritten {
        record,
        item: item_id,
        version,
    };
    change_feed::append(&mut tx, tenant, &dataset, change).await?;
    tx.commit().await?;
    Ok(Written::Applied(document))
}

/// The value that a `jsonb` column answers once it holds `value`; `null` for none. A `jsonb`
/// number is a `numeric`, which keeps the digits of the text it is given, so it can read back as
/// another number than a float written with an exponent was parsed to. A verdict is judged on
/// this value, which is the one a read judges.
async fn as_stored(tx: &mut sqlx::PgConnection, value: Option<&str>) -> Result<Value, ReadError> {
    let (stored,): (Option<String>,) = sqlx::query_as("SELECT $1::jsonb::text")
        .bind(value)
        .fetch_one(tx)
        .await?;
    Ok(match stored {
        Some(stored) => serde_json::from_str(&stored)?,
        None => Value::Null,
    })
}

/// The document of an item that has a row, with its verdict.
async fn read_item(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    record: &str,
    item: &Item,
) -> Result<String, ReadError> {
    let (document,): (String,) = sqlx::query_as(ITEM_SQL)
        .bind(tenant)
        .bind(record)
        .bind(&item.id)
        .fetch_one(tx)
        .await?;
    Ok(document::item(&document, item)?)
}

fn unprocessable(title: &'static str, code: &'static str) -> Response {
    Problem::with_code(StatusCode::UNPROCESSABLE_ENTITY, title, code).into_response()
}

fn respond(inner: &Inner, operator: &SessionOperator, written: Written) -> Response {
    match written {
        Written::Applied(document) => {
            tracing::info!(operator_id = %operator.operator_id, "work record item written");
            json_bytes_response(document.into())
        }
        Written::Unchanged(document) => json_bytes_response(document.into()),
        Written::Refused(refusal) => inner.refused(operator, refusal),
        Written::NoItem => Problem::with_code(
            StatusCode::NOT_FOUND,
            "The record's template version has no such item",
            "NO_SUCH_ITEM",
        )
        .into_response(),
        Written::DamagedTemplate(damaged) => damaged.answer().into_response(),
        Written::NotWritable => {
            unprocessable("The item is not written by hand", "ITEM_NOT_WRITABLE")
        }
        Written::InvalidValue => {
            unprocessable("The item does not take this value", "INVALID_ITEM_VALUE")
        }
        Written::Stale => Problem::with_code(
            StatusCode::CONFLICT,
            "The item's version is another one",
            "STALE_ITEM_VERSION",
        )
        .into_response(),
        Written::ReasonRequired => {
            unprocessable("Changing a number needs a reason", "REASON_REQUIRED")
        }
    }
}

/// `PUT /api/v1/records/{recordId}/items/{itemId}`: 200 with the `WorkRecordItem` as it is after
/// the request.
pub async fn write(
    State(records): State<WorkRecords>,
    Extension(operator): Extension<SessionOperator>,
    ids: Result<Path<(String, String)>, PathRejection>,
    request: Request,
) -> Response {
    let inner = &*records.0;
    let (record, item) = match ids {
        Ok(Path(ids)) => ids,
        Err(rejection) => {
            tracing::debug!(error = %rejection, "a work record item's path names no IDs");
            // The body is unread, so the connection ends.
            return closing(StatusCode::NOT_FOUND, NO_SUCH_JOB);
        }
    };
    match writer_before_the_body(&inner.pool, &operator, Target::Record(&record)).await {
        Ok(None) => {}
        Ok(Some(refusal)) => return inner.refused_unread(&operator, refusal),
        Err(error) => return inner.database_failure(&error),
    }
    let invalid = "The body is not a write of a work record item";
    let write = match parsed_body(request, MAX_ITEM_BODY, item_write, invalid).await {
        Ok(write) => write,
        Err(response) => return response,
    };
    match apply(&inner.pool, &operator, &record, &item, &write).await {
        Ok(written) => respond(inner, &operator, written),
        Err(error) => inner.read_failure(error),
    }
}
