//! The change feed (design 4.4, ADR-597): the changes of work records and annotations, in the
//! order they committed, which `GET /api/v1/changes` serves from a cursor. A change says what to
//! read again: IDs and an item's version, and nothing of what was written.
//!
//! Each tenant numbers its changes itself. A writing transaction [`append`]s its change as its
//! last statement before it commits: the statement raises the tenant's row of `change_feed_head`,
//! whose lock the next writer of the tenant waits for until the first one has committed. A number
//! is therefore never visible before a lower one, and a reader that goes on from the last number
//! it saw misses nothing. The statement needs a READ COMMITTED transaction, as every writer's is.
//!
//! A row is served to a caller who may read its dataset when the row is read, by the dataset's
//! read rule (ADR-583 item 7); it asks for no role. A row whose dataset is gone is served to no
//! one, and the removal of a dataset removes its rows.
//!
//! A request is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (401, 503, 500), the query (400) and the read (503, 500),
//! which finds a cursor beyond the tenant's last change (410 `CURSOR_GONE`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use crate::cursor::{self, CursorError};
use crate::datasets::procedure_dataset_condition;
use crate::db;
use crate::job_results::json_bytes_response;
use crate::jobs::listed_job_condition;
use crate::operator_session::SessionOperator;
use crate::problem::{Problem, database_failure};

/// The path of the feed.
pub const PATH: &str = "/api/v1/changes";
/// The most changes a page looks at, after the cursor and before the read rule.
const PAGE_WINDOW: i64 = 500;
/// The version of the cursor, its first value.
const CURSOR_VERSION: u8 = 1;
/// A database failure is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Raises the number of the tenant `$1` and inserts the change of the dataset `$2`, of the kind
/// `$3` with the payload `$4`, under it. The time is that of the insert, not of the
/// transaction's start.
const APPEND_SQL: &str = "WITH head AS ( \
       INSERT INTO change_feed_head (tenant_id, last_seq) VALUES ($1::uuid, 1) \
       ON CONFLICT (tenant_id) DO UPDATE SET last_seq = change_feed_head.last_seq + 1 \
       RETURNING last_seq) \
     INSERT INTO change_feed (tenant_id, seq, dataset_id, kind, payload, occurred_at) \
     SELECT $1::uuid, last_seq, $2::uuid, $3, $4::jsonb, clock_timestamp() FROM head";

/// The page of the tenant `$1` for the operator `$2` after the number `$3`, of at most `$4`
/// changes: the tenant's last number, the last number looked at, and the changes the operator may
/// read, in order. A null `$3` looks at none. One statement, so the numbers and the rows are of
/// one snapshot.
const PAGE_SQL: &str = concat!(
    "WITH seen AS ( \
       SELECT seq, dataset_id, kind, payload FROM change_feed \
       WHERE tenant_id = $1::uuid AND seq > $3::bigint ORDER BY seq LIMIT $4) \
     SELECT coalesce((SELECT last_seq FROM change_feed_head WHERE tenant_id = $1::uuid), 0), \
       (SELECT max(seq) FROM seen), \
       coalesce((SELECT json_agg( \
               c.payload || jsonb_build_object('kind', c.kind, 'datasetId', c.dataset_id) \
               ORDER BY c.seq) \
           FROM seen c \
           JOIN datasets d ON d.tenant_id = $1::uuid AND d.id = c.dataset_id AND ",
    procedure_dataset_condition!("d."),
    " JOIN jobs j ON j.tenant_id = d.tenant_id AND j.id = d.job_id \
           WHERE ",
    listed_job_condition!("j", "$2::uuid"),
    "), '[]'::json)::text"
);

/// A change to append. `record`, `annotation` and `item` are IDs.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Change<'a> {
    WorkRecordCreated {
        record: &'a str,
    },
    /// `version` is the item's version the write made.
    WorkRecordItemWritten {
        record: &'a str,
        item: &'a str,
        version: i32,
    },
    AnnotationAdded {
        annotation: &'a str,
    },
    AnnotationDeleted {
        annotation: &'a str,
    },
}

impl Change<'_> {
    /// The change's kind and its members.
    fn entry(self) -> (&'static str, Value) {
        match self {
            Change::WorkRecordCreated { record } => {
                ("workRecordCreated", json!({ "recordId": record }))
            }
            Change::WorkRecordItemWritten {
                record,
                item,
                version,
            } => (
                "workRecordItemWritten",
                json!({ "recordId": record, "itemId": item, "itemVersion": version }),
            ),
            Change::AnnotationAdded { annotation } => {
                ("annotationAdded", json!({ "annotationId": annotation }))
            }
            Change::AnnotationDeleted { annotation } => {
                ("annotationDeleted", json!({ "annotationId": annotation }))
            }
        }
    }
}

/// Appends the change of the dataset to the tenant's feed. It must be the last statement of its
/// READ COMMITTED transaction: the tenant's other writers wait from here to the commit.
pub(crate) async fn append(
    tx: &mut PgConnection,
    tenant: &str,
    dataset: &str,
    change: Change<'_>,
) -> Result<(), sqlx::Error> {
    let (kind, payload) = change.entry();
    sqlx::query(APPEND_SQL)
        .bind(tenant)
        .bind(dataset)
        .bind(kind)
        .bind(payload.to_string())
        .execute(tx)
        .await?;
    Ok(())
}

/// The state of the route: the pool and the log gates.
#[derive(Debug, Clone)]
pub struct ChangeFeed(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    pool: PgPool,
    database: [Mutex<Option<Instant>>; 2],
}

impl ChangeFeed {
    pub fn new(pool: PgPool) -> ChangeFeed {
        ChangeFeed(Arc::new(Inner {
            pool,
            database: [Mutex::new(None), Mutex::new(None)],
        }))
    }
}

/// Why the query of a request is refused.
#[derive(Debug, thiserror::Error)]
enum QueryError {
    #[error("a parameter is unknown, repeated or has no value")]
    Parameter,
    #[error(transparent)]
    Cursor(#[from] CursorError),
    #[error("the cursor is not one a page gives")]
    NotGiven,
}

/// The cursor after the change numbered `number`.
fn cursor_of(number: i64) -> String {
    cursor::encode(&json!([CURSOR_VERSION, number]))
}

/// The number the query's cursor names: at most one `cursor` and nothing else. `None` without
/// one. Nothing is percent-decoded: a cursor needs no escape.
fn page_query(query: Option<&str>) -> Result<Option<i64>, QueryError> {
    let mut after = None;
    for pair in cursor::query_pairs(query) {
        match pair.ok_or(QueryError::Parameter)? {
            ("cursor", value) if after.is_none() => {
                let (_, number): (u8, i64) = cursor::decode(value)?;
                // Only the text a page gives: that fixes the version and the spelling too.
                if number < 0 || cursor_of(number) != value {
                    return Err(QueryError::NotGiven);
                }
                after = Some(number);
            }
            _ => return Err(QueryError::Parameter),
        }
    }
    Ok(after)
}

/// The tenant's last number, the last number looked at and the changes, as [`PAGE_SQL`] answers.
async fn read_page(
    pool: &PgPool,
    operator: &SessionOperator,
    after: Option<i64>,
) -> Result<(i64, Option<i64>, String), sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    sqlx::query_as(PAGE_SQL)
        .bind(&operator.tenant_id)
        .bind(&operator.operator_id)
        .bind(after)
        .bind(PAGE_WINDOW)
        .fetch_one(&mut *tx)
        .await
}

/// `GET /api/v1/changes`: 200 with the changes after the cursor and the cursor to go on from.
/// Without a cursor it answers no change and the cursor of the tenant's last one.
pub async fn list(
    State(feed): State<ChangeFeed>,
    Extension(operator): Extension<SessionOperator>,
    RawQuery(query): RawQuery,
) -> Response {
    let inner = &*feed.0;
    let after = match page_query(query.as_deref()) {
        Ok(after) => after,
        Err(error) => {
            // At `debug`: any signed-in caller can send one.
            tracing::debug!(error = %error, "a change feed's query is refused");
            return Problem::new(
                StatusCode::BAD_REQUEST,
                "The query may hold one cursor of an earlier page, and nothing else",
            )
            .into_response();
        }
    };
    let (head, last, changes) = match read_page(&inner.pool, &operator, after).await {
        Ok(page) => page,
        Err(error) => {
            return database_failure(
                &error,
                "the change feed",
                ["The change feed is unavailable", "The request failed"],
                [&inner.database[0], &inner.database[1]],
                Instant::now(),
                LOG_EVERY,
            )
            .into_response();
        }
    };
    if after.is_some_and(|after| after > head) {
        return Problem::with_code(
            StatusCode::GONE,
            "The feed does not reach the cursor",
            "CURSOR_GONE",
        )
        .into_response();
    }
    let next = cursor_of(last.or(after).unwrap_or(head));
    // `changes` is the database's JSON text and a cursor needs no escape.
    let body = format!(r#"{{"changes":{changes},"nextCursor":"{next}"}}"#);
    json_bytes_response(Bytes::from(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    #[test]
    fn a_query_takes_only_one_cursor_of_this_version() {
        let cursor = cursor_of(7);
        assert_eq!(page_query(None).unwrap(), None);
        assert_eq!(page_query(Some("")).unwrap(), None);
        assert_eq!(
            page_query(Some(&format!("cursor={cursor}"))).unwrap(),
            Some(7)
        );
        for refused in [
            format!("cursor={cursor}&cursor={cursor}"),
            format!("cursor={cursor}&limit=1"),
            "cursor".to_owned(),
            "cursor=".to_owned(),
            "cursor=***".to_owned(),
            format!("cursor={}", cursor::encode(&json!([2, 7]))),
            format!("cursor={}", cursor::encode(&json!([1, -1]))),
            format!("cursor={}", cursor::encode(&json!([1, 7, 8]))),
            format!("cursor={}", cursor::encode(&json!([1]))),
            format!("cursor={}", cursor::encode(&json!(["a", "b"]))),
            // The right values in another spelling.
            format!("cursor={}", URL_SAFE_NO_PAD.encode("[1, 7]")),
            format!("cursor={}", URL_SAFE_NO_PAD.encode("[1,7] ")),
            format!("cursor={}", URL_SAFE_NO_PAD.encode("[1,-0]")),
        ] {
            assert!(page_query(Some(&refused)).is_err(), "{refused}");
        }
    }
}
