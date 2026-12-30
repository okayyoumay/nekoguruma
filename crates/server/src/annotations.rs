//! Annotations (design 4.3, ADR-586, ADR-599): `POST` and `GET
//! /api/v1/datasets/{datasetId}/annotations` and `DELETE` of one of them.
//!
//! An annotation is an operator's remark or verdict about something in a dataset, kept beside the
//! acquired values, which cannot be edited. Each is a record of its own, so additions do not
//! conflict. Whoever reads the dataset reads its annotations; adding or deleting one also needs
//! the role `worker` with no scope, and a worker may delete one that another operator added. A
//! deletion marks the row (`deleted_at`): the list leaves it out, and the row goes with its
//! dataset. No route edits an annotation. Everyone who may not read the dataset gets the 404 of
//! `GET /api/v1/jobs/{jobId}` for no job.
//!
//! A creation is judged in this order, and the first step that applies answers: the request guard,
//! the method (405), the session layer (403 for the Origin, 401, 503, 500), the dataset's ID
//! (404), the read rule (404) and the role (403) in a transaction of their own, the body (at most
//! [`MAX_BODY`] bytes, 413; within 5 seconds, 408; broken, 400), the Content-Type and the body's
//! members (400), and then one transaction that judges the access again (404, 403) and the
//! annotation's ID (200 for the same request again, 409 when that annotation is deleted, 422)
//! before it inserts the annotation with its audit row and its change ([`crate::change_feed`])
//! (201).
//!
//! A deletion is judged in this order: the request guard, the method, the session layer, the path
//! (404), and then one transaction that judges the read rule (404), the role (403) and the
//! annotation (404 `NO_SUCH_ANNOTATION` when the dataset has none of that ID) before it marks the row and writes its
//! audit row and its change (204). One that is deleted already answers 204 and writes nothing.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use shared_proto::is_canonical_uuid;
use sqlx::{PgPool, Postgres, Transaction};

use crate::audit;
use crate::change_feed::{self, Change};
use crate::datasets::Hold;
use crate::db;
use crate::job_results::json_bytes_response;
use crate::jobs::{NO_SUCH_JOB, no_such_job, path_job_id};
use crate::operator_session::SessionOperator;
use crate::problem::Problem;
use crate::record_templates::template::Object;
use crate::register::closing;
use crate::work_records::value::has_refused_control;
use crate::work_records::{
    FAILED, Inner, List, Refusal, Subject, Target, is_uuid_v7, parsed_body, writer,
    writer_before_the_body,
};

/// The path of a dataset's annotations: creation and list.
pub const PATH: &str = "/api/v1/datasets/{datasetId}/annotations";
/// The path of one annotation of a dataset: deletion.
pub const ANNOTATION_PATH: &str = "/api/v1/datasets/{datasetId}/annotations/{annotationId}";
/// The largest creation request, in bytes; exactly this many pass.
pub const MAX_BODY: usize = 65_536;
/// The longest target, in Unicode scalar values.
const MAX_TARGET: usize = 256;
/// The longest text, in Unicode scalar values.
const MAX_TEXT: usize = 4000;

const ANNOTATIONS: Subject = Subject {
    one: "annotation",
    many: "annotations",
    forbidden: "Not permitted to write annotations",
    unavailable: "Annotations unavailable",
};

/// The members of an `Annotation` document of the row `a`, as a call of `json_build_object`.
macro_rules! annotation_object {
    () => {
        concat!(
            "json_build_object('annotationId', a.id, 'datasetId', a.dataset_id, \
             'target', a.target, 'text', a.text_body, 'verdict', a.verdict, \
             'authorId', a.author_id, 'createdAt', ",
            db::utc_micros!("a.created_at"),
            ")"
        )
    };
}

/// One annotation (`$1` tenant, `$2` annotation).
const ANNOTATION_SQL: &str = concat!(
    "SELECT ",
    annotation_object!(),
    "::text FROM annotations a WHERE a.tenant_id = $1::uuid AND a.id = $2::uuid"
);

/// The annotations of a dataset (`$1` tenant, `$2` dataset) that are not deleted, oldest first.
const LIST_SQL: &str = concat!(
    "SELECT json_build_object('annotations', coalesce(json_agg(",
    annotation_object!(),
    " ORDER BY a.created_at, a.id), '[]'::json))::text \
     FROM annotations a WHERE a.tenant_id = $1::uuid AND a.dataset_id = $2::uuid \
         AND a.deleted_at IS NULL"
);

/// The state of the routes.
#[derive(Debug, Clone)]
pub struct Annotations(Arc<Inner>);

impl Annotations {
    pub fn new(pool: PgPool) -> Annotations {
        Annotations(Arc::new(Inner::new(pool, &ANNOTATIONS)))
    }
}

/// A creation request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewAnnotation {
    annotation_id: String,
    /// What in the dataset the annotation is about.
    target: String,
    text: Option<String>,
    verdict: Option<String>,
}

/// The request a body holds: an object of `annotationId`, a UUIDv7, `target` and at least one of
/// `text` and `verdict`; `null` is an absent member. `target` is one line, and neither string is
/// white space alone.
fn new_annotation(body: &[u8]) -> Option<NewAnnotation> {
    // Refusals are logged at `debug`: the client's own mistake. The parser's message can quote
    // the body, which holds vehicle data: its category and position only.
    let Object(new) = serde_json::from_slice::<Object<NewAnnotation>>(body)
        .inspect_err(|error| {
            tracing::debug!(
                category = ?error.classify(),
                line = error.line(),
                column = error.column(),
                "an annotation request is refused"
            );
        })
        .ok()?;
    let fits =
        |text: &str, longest: usize| !text.trim().is_empty() && text.chars().count() <= longest;
    let reason = if !is_uuid_v7(&new.annotation_id) {
        "the annotation ID is no UUIDv7"
    } else if !fits(&new.target, MAX_TARGET) {
        "the target is blank or too long"
    } else if new.text.as_deref().is_some_and(|t| !fits(t, MAX_TEXT)) {
        "the text is blank or too long"
    } else if new.target.chars().any(char::is_control) {
        "the target holds a control character"
    } else if new.text.as_deref().is_some_and(has_refused_control) {
        "the text holds a control character"
    } else if new
        .verdict
        .as_deref()
        .is_some_and(|v| !matches!(v, "ok" | "needsCheck" | "ng"))
    {
        "the verdict is none of the three"
    } else if new.text.is_none() && new.verdict.is_none() {
        "there is neither a text nor a verdict"
    } else {
        return Some(new);
    };
    tracing::debug!(error = reason, "an annotation request is refused");
    None
}

/// What the creating transaction decided. Only `Created` wrote anything.
enum Creation {
    Refused(Refusal),
    /// The annotation ID belongs to an annotation of another dataset or content.
    IdInUse,
    /// The same request made the annotation before, and it has since been deleted.
    Deleted,
    /// The annotation's document.
    Created(String),
    /// The annotation's document, which the same request made before.
    Repeated(String),
}

/// The creating transaction. Read committed is stated: the read after an insert that found the ID
/// taken must see the row another request committed. An early return drops the transaction, which
/// rolls back.
async fn insert(
    pool: &PgPool,
    operator: &SessionOperator,
    dataset: &str,
    new: &NewAnnotation,
) -> Result<Creation, audit::WriteError> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    if let Some(refusal) = writer(&mut tx, operator, dataset, Hold::Dataset).await? {
        return Ok(Creation::Refused(refusal));
    }
    let mut retried = false;
    let made = loop {
        let made = sqlx::query(
            "INSERT INTO annotations (tenant_id, id, dataset_id, target, text_body, verdict, \
                 author_id) \
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7::uuid) \
             ON CONFLICT (tenant_id, id) DO NOTHING",
        )
        .bind(tenant)
        .bind(&new.annotation_id)
        .bind(dataset)
        .bind(&new.target)
        .bind(new.text.as_deref())
        .bind(new.verdict.as_deref())
        .bind(&operator.operator_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if made {
            break true;
        }
        let same: Option<(bool, bool)> = sqlx::query_as(
            "SELECT dataset_id = $3::uuid AND target = $4 \
                 AND text_body IS NOT DISTINCT FROM $5 AND verdict IS NOT DISTINCT FROM $6, \
                 deleted_at IS NOT NULL \
             FROM annotations WHERE tenant_id = $1::uuid AND id = $2::uuid",
        )
        .bind(tenant)
        .bind(&new.annotation_id)
        .bind(dataset)
        .bind(&new.target)
        .bind(new.text.as_deref())
        .bind(new.verdict.as_deref())
        .fetch_optional(&mut *tx)
        .await?;
        match same {
            Some((true, false)) => break false,
            Some((true, true)) => return Ok(Creation::Deleted),
            Some((false, _)) => return Ok(Creation::IdInUse),
            // The annotation that held the ID went with its dataset after the insert met it.
            None if retried => return Ok(Creation::IdInUse),
            None => retried = true,
        }
    };
    let (document,): (String,) = sqlx::query_as(ANNOTATION_SQL)
        .bind(tenant)
        .bind(&new.annotation_id)
        .fetch_one(&mut *tx)
        .await?;
    if !made {
        return Ok(Creation::Repeated(document));
    }
    audit::annotation_added(
        &mut tx,
        tenant,
        &operator.operator_id,
        &new.annotation_id,
        dataset,
    )
    .await?;
    let change = Change::AnnotationAdded {
        annotation: &new.annotation_id,
    };
    change_feed::append(&mut tx, tenant, dataset, change).await?;
    tx.commit().await?;
    Ok(Creation::Created(document))
}

/// `POST /api/v1/datasets/{datasetId}/annotations`: 201 with the `Annotation` this request made,
/// or 200 with it when the same request made it before, or 409 `ANNOTATION_DELETED` when the
/// annotation that request made has been deleted since.
pub async fn create(
    State(annotations): State<Annotations>,
    Extension(operator): Extension<SessionOperator>,
    dataset_id: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let inner = &*annotations.0;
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
    let invalid = "The body is not a request for an annotation";
    let new = match parsed_body(request, MAX_BODY, new_annotation, invalid).await {
        Ok(new) => new,
        Err(response) => return response,
    };
    let creation = match insert(&inner.pool, &operator, &dataset, &new).await {
        Ok(creation) => creation,
        Err(error) => return inner.write_failure(&error),
    };
    match creation {
        Creation::Created(document) => {
            tracing::info!(operator_id = %operator.operator_id, "annotation added");
            let mut response = json_bytes_response(Bytes::from(document));
            *response.status_mut() = StatusCode::CREATED;
            response
        }
        Creation::Repeated(document) => json_bytes_response(Bytes::from(document)),
        Creation::Refused(refusal) => inner.refused(&operator, refusal),
        Creation::IdInUse => Problem::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The annotation ID belongs to another annotation",
            "ANNOTATION_ID_IN_USE",
        )
        .into_response(),
        Creation::Deleted => Problem::with_code(
            StatusCode::CONFLICT,
            "The annotation has been deleted",
            "ANNOTATION_DELETED",
        )
        .into_response(),
    }
}

/// What the deleting transaction decided. Only `Deleted` wrote anything.
enum Deletion {
    Refused(Refusal),
    /// The dataset has no annotation of this ID.
    NoAnnotation,
    Deleted,
    /// The annotation was deleted before.
    AlreadyDeleted,
    /// The annotation reads as not deleted and two updates did not mark it: an invariant broke.
    Unmarkable,
}

/// The deleting transaction. Read committed is stated: of two deletions at once, the second's
/// update waits for the first to commit and then finds the row marked. `dataset` is a canonical
/// UUID. An early return drops the transaction, which rolls back.
async fn mark_deleted(
    pool: &PgPool,
    operator: &SessionOperator,
    dataset: &str,
    annotation: &str,
) -> Result<Deletion, audit::WriteError> {
    let tenant = &operator.tenant_id;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    db::statement_timeouts(&mut tx).await?;
    if let Some(refusal) = writer(&mut tx, operator, dataset, Hold::Dataset).await? {
        return Ok(Deletion::Refused(refusal));
    }
    if !is_canonical_uuid(annotation) {
        return Ok(Deletion::NoAnnotation);
    }
    // An annotation goes from absent to live to deleted and never back, and the dataset's lock
    // keeps its row. But a creation can commit between the update that finds no row and the read
    // that then finds it live; the second update sees that row, so it either marks it or finds
    // that another deletion has.
    for _ in 0..2 {
        let marked = sqlx::query(
            "UPDATE annotations SET deleted_at = clock.now, updated_at = clock.now, \
                 version = version + 1 \
             FROM (SELECT clock_timestamp() AS now) AS clock \
             WHERE tenant_id = $1::uuid AND dataset_id = $2::uuid AND id = $3::uuid \
                 AND deleted_at IS NULL",
        )
        .bind(tenant)
        .bind(dataset)
        .bind(annotation)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if marked {
            return record_deletion(tx, operator, dataset, annotation).await;
        }
        let found: Option<(bool,)> = sqlx::query_as(
            "SELECT deleted_at IS NOT NULL FROM annotations \
             WHERE tenant_id = $1::uuid AND dataset_id = $2::uuid AND id = $3::uuid",
        )
        .bind(tenant)
        .bind(dataset)
        .bind(annotation)
        .fetch_optional(&mut *tx)
        .await?;
        match found {
            None => return Ok(Deletion::NoAnnotation),
            Some((true,)) => return Ok(Deletion::AlreadyDeleted),
            Some((false,)) => {}
        }
    }
    Ok(Deletion::Unmarkable)
}

/// Writes the audit row and the change of the annotation that `tx` marked deleted, and commits.
async fn record_deletion(
    mut tx: Transaction<'_, Postgres>,
    operator: &SessionOperator,
    dataset: &str,
    annotation: &str,
) -> Result<Deletion, audit::WriteError> {
    let tenant = &operator.tenant_id;
    audit::annotation_deleted(&mut tx, tenant, &operator.operator_id, annotation, dataset).await?;
    let change = Change::AnnotationDeleted { annotation };
    change_feed::append(&mut tx, tenant, dataset, change).await?;
    tx.commit().await?;
    Ok(Deletion::Deleted)
}

/// `DELETE /api/v1/datasets/{datasetId}/annotations/{annotationId}`: 204, whether this request
/// deleted the annotation or it was deleted before.
pub async fn delete(
    State(annotations): State<Annotations>,
    Extension(operator): Extension<SessionOperator>,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let inner = &*annotations.0;
    let (dataset, annotation) = match ids {
        Ok(Path(ids)) => ids,
        Err(rejection) => {
            tracing::debug!(error = %rejection, "an annotation's path names no IDs");
            return no_such_job().into_response();
        }
    };
    if !is_canonical_uuid(&dataset) {
        return no_such_job().into_response();
    }
    let deletion = match mark_deleted(&inner.pool, &operator, &dataset, &annotation).await {
        Ok(deletion) => deletion,
        Err(error) => return inner.write_failure(&error),
    };
    match deletion {
        Deletion::Deleted => {
            tracing::info!(operator_id = %operator.operator_id, "annotation deleted");
        }
        Deletion::AlreadyDeleted => {}
        Deletion::Unmarkable => {
            tracing::error!(
                tenant_id = %operator.tenant_id,
                dataset_id = %dataset,
                annotation_id = %annotation,
                "a live annotation was not marked deleted by two updates"
            );
            return Problem::new(StatusCode::INTERNAL_SERVER_ERROR, FAILED).into_response();
        }
        Deletion::Refused(refusal) => return inner.refused(&operator, refusal),
        Deletion::NoAnnotation => {
            return Problem::with_code(
                StatusCode::NOT_FOUND,
                "No such annotation",
                "NO_SUCH_ANNOTATION",
            )
            .into_response();
        }
    }
    let mut done = StatusCode::NO_CONTENT.into_response();
    done.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    done
}

/// `GET /api/v1/datasets/{datasetId}/annotations`: 200 with the dataset's annotations.
pub async fn list(
    State(annotations): State<Annotations>,
    Extension(operator): Extension<SessionOperator>,
    dataset_id: Result<Path<String>, PathRejection>,
) -> Response {
    annotations
        .0
        .answer_list(&operator, dataset_id, List::Document(LIST_SQL))
        .await
}
