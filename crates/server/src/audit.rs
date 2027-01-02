//! Rows of `audit_log` (design 8.2.3, 4.3, ADR-484).
//!
//! Job creation writes one, copied from the job's own row by the database inside the creating
//! transaction, so that it cannot differ from the job and is never written for a creation that
//! rolls back. The document store writes one for a document it stored (ADR-500), in the
//! transaction of the row's insert. An operator's cancel writes one in the transaction that
//! records or applies it (ADR-568). Every end of a job writes one (`jobEnded`) in the statement
//! that ends it. A report on a job whose VIN was deleted gets one in the transaction that stores it
//! (ADR-604). A job reopened without its vehicle lock gets one in the transaction that stores
//! the report (ADR-520 item 6). An agent's report of an on-site approval or refusal writes one in
//! that same transaction (ADR-562). A stored version of a record template
//! writes one in the transaction of its insert (ADR-584), and so do a created work record
//! (ADR-585), an added annotation (ADR-586) and a deleted one (ADR-599), and a change of a
//! retention setting (ADR-587). A
//! batch of the removal of expired datasets writes one in the transaction that removes them
//! (ADR-588), as does a batch of the removal of expired job details (ADR-589).
//!
//! A row copies a job's VIN only under the job row's lock, which conflicts with the one a VIN
//! deletion redacts the job under (ADR-604 item 5): the copying statement locks the row it reads,
//! or ([`job_created`], [`insert_job_ended`]) its transaction inserted or updates it. So a row is
//! either committed before the redaction, which nulls its VIN, or copies the nulled one.

use sqlx::PgConnection;

use crate::db;

use crate::jobs::JobError;

/// The columns that a CTE named `ended`, the job update of a statement that ends jobs, returns
/// for [`insert_job_ended`] and for the deletion of the job's vehicle lock.
macro_rules! ended_columns {
    () => {
        "tenant_id, id, vin, agent_id, state, failure_code, confirmation_level"
    };
}
pub(crate) use ended_columns;

/// The insert of the `jobEnded` rows of the jobs that the CTE `ended` ([`ended_columns`]) ended
/// (design 8.2.3), as part of the statement that ends them, so that neither is committed without
/// the other. `$by_server` is `"true"` for an end the server made itself and `"false"` for one it
/// applied from the agent's report; `$reported_at` is the expression of `agent_reported_at`, the
/// device's time of that report (design 16.3), and `"NULL"` for the server's own ends; `$filter`
/// is a `WHERE` clause on `ended`, or empty.
///
/// No operator ended the job, so `operator_id` is NULL; the agent, the job, the VIN and the
/// confirmation level are those of the job's row. The detail holds the state, the failure code
/// when there is one and `endedByServer`: no VIN and no failure detail.
macro_rules! insert_job_ended {
    ($by_server:literal, $reported_at:literal, $filter:literal) => {
        concat!(
            "INSERT INTO audit_log (tenant_id, agent_id, job_id, vin, action, \
                 confirmation_level, agent_reported_at, detail) \
             SELECT tenant_id, agent_id, id, vin, 'jobEnded', confirmation_level, ",
            $reported_at,
            ", \
                 jsonb_strip_nulls(jsonb_build_object('state', state, \
                     'failureCode', failure_code, 'endedByServer', ",
            $by_server,
            ")) FROM ended ",
            $filter
        )
    };
}
pub(crate) use insert_job_ended;

/// Writes the `jobCreated` row of a job inserted in this transaction (ADR-484).
///
/// The detail holds the kind, the IR digests, the artifact digest when there is one and the
/// signing key ID. It holds no VIN (the `vin` column does), no request hash, no idempotency key
/// and no VCI ID (design 4.3). A failed insert, or a count other than one row, is an internal
/// error: the creation is not committed without its record.
pub(crate) async fn job_created(
    tx: &mut PgConnection,
    tenant_id: &str,
    job_id: &str,
) -> Result<(), JobError> {
    let written = sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, agent_id, job_id, vin, action, \
             confirmation_level, detail) \
         SELECT tenant_id, operator_id, agent_id, id, vin, 'jobCreated', confirmation_level, \
             jsonb_strip_nulls(jsonb_build_object('kind', kind, 'irDigests', to_jsonb(ir_digests), \
                 'artifactDigest', artifact_digest, 'signingKeyId', signing_key_id)) \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant_id)
    .bind(job_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if written != 1 {
        return Err(JobError::Internal(format!(
            "the audit row of a created job was written {written} times"
        )));
    }
    Ok(())
}

/// Writes the `documentStored` row of an IR document whose row was inserted in this transaction
/// (design 8.2.6, ADR-500).
///
/// `ir_documents` records no importer, so this row is the record of who stored the document. The
/// detail holds the digest, the size in bytes and the row's kind (`ir_documents.kind`, ADR-600); the row has no job, agent or VIN. A store that
/// finds the document already stored writes none.
pub(crate) async fn document_stored(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    digest: &str,
    size: u64,
    kind: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         VALUES ($1::uuid, $2::uuid, 'documentStored', \
                 jsonb_build_object('digest', $3::text, 'size', $4::bigint, 'kind', $5::text))",
    )
    .bind(tenant_id)
    .bind(operator_id)
    .bind(digest)
    .bind(i64::try_from(size).unwrap_or(i64::MAX))
    .bind(kind)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `recordTemplateStored` row of a record-template version inserted in this
/// transaction (ADR-584). The detail holds the template's ID, the version and the body's digest;
/// the row has no job, agent or VIN. A store that finds the same bytes stored writes none.
pub(crate) async fn record_template_stored(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    template_id: &str,
    version: i32,
    digest: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         VALUES ($1::uuid, $2::uuid, 'recordTemplateStored', \
                 jsonb_build_object('templateId', $3::text, 'version', $4::integer, \
                     'digest', $5::text))",
    )
    .bind(tenant_id)
    .bind(operator_id)
    .bind(template_id)
    .bind(version)
    .bind(digest)
    .execute(tx)
    .await?;
    Ok(())
}

/// What a change of a retention setting did: the months before and after (`None` for no setting)
/// and how many jobs and datasets got another date.
pub(crate) struct RetentionChange {
    pub(crate) kind: &'static str,
    pub(crate) previous_months: Option<i32>,
    pub(crate) months: Option<i32>,
    pub(crate) jobs: u64,
    pub(crate) datasets: u64,
}

/// Writes the `retentionSettingChanged` row of a setting that this transaction stored or removed
/// (design 4.3, ADR-587). The row has no job, agent or VIN. A request that changes nothing writes
/// none.
pub(crate) async fn retention_setting_changed(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    change: &RetentionChange,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         VALUES ($1::uuid, $2::uuid, 'retentionSettingChanged', \
                 jsonb_build_object('kind', $3::text, 'previousMonths', $4::integer, \
                     'months', $5::integer, 'jobs', $6::bigint, 'datasets', $7::bigint))",
    )
    .bind(tenant_id)
    .bind(operator_id)
    .bind(change.kind)
    .bind(change.previous_months)
    .bind(change.months)
    .bind(i64::try_from(change.jobs).unwrap_or(i64::MAX))
    .bind(i64::try_from(change.datasets).unwrap_or(i64::MAX))
    .execute(tx)
    .await?;
    Ok(())
}

/// A change of a document's offline-kit mark, and the plan a newly marked one unmarked.
pub(crate) struct OfflineKitMark<'a> {
    pub(crate) digest: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) marked: bool,
    pub(crate) replaced: Option<&'a str>,
}

/// Writes the `offlineKitDocumentMarked` or `offlineKitDocumentUnmarked` row of a mark that this
/// transaction set or cleared (design 5.7.2, ADR-612). The detail holds the document's digest and
/// kind, and for a plan that replaced another the replaced one's digest. The row has no job, agent
/// or VIN. A request that changes nothing writes none.
pub(crate) async fn offline_kit_mark_changed(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    mark: &OfflineKitMark<'_>,
) -> Result<(), sqlx::Error> {
    let action = if mark.marked {
        "offlineKitDocumentMarked"
    } else {
        "offlineKitDocumentUnmarked"
    };
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         VALUES ($1::uuid, $2::uuid, $3, jsonb_strip_nulls(jsonb_build_object(\
             'digest', $4::text, 'kind', $5::text, 'replaced', $6::text)))",
    )
    .bind(tenant_id)
    .bind(operator_id)
    .bind(action)
    .bind(mark.digest)
    .bind(mark.kind)
    .bind(mark.replaced)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `vinDeletionRequested` row of a VIN deletion request made in this transaction
/// (design 4.3, ADR-604). It is not of one job and holds no VIN-derived value.
pub(crate) async fn vin_deletion_requested(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    request_id: &str,
    jobs: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         VALUES ($1::uuid, $2::uuid, 'vinDeletionRequested', \
                 jsonb_build_object('requestId', $3::text, 'jobs', $4::bigint))",
    )
    .bind(tenant_id)
    .bind(operator_id)
    .bind(request_id)
    .bind(i64::try_from(jobs).unwrap_or(i64::MAX))
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `vinDeletionCompleted` row of the request that this transaction completes (design
/// 4.3, ADR-604): the requester, the request's ID and time and the counts, all read from the
/// request's row. It is not of one job and holds no VIN-derived value.
pub(crate) async fn vin_deletion_completed(
    tx: &mut PgConnection,
    tenant_id: &str,
    request_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "INSERT INTO audit_log (tenant_id, operator_id, action, detail) \
         SELECT tenant_id, requested_by, 'vinDeletionCompleted', \
             jsonb_build_object('requestId', id, 'requestedAt', ",
        db::utc_micros!("requested_at"),
        ", 'jobsRedacted', jobs_redacted, 'eventsDeleted', events_deleted, \
             'failureDetailsRemoved', failure_details_removed, \
             'objectsRemoved', objects_removed, \
             'commLogRequestsRemoved', comm_log_requests_removed, \
             'datasetsRemoved', datasets_removed, \
             'workRecordsRemoved', work_records_removed, \
             'annotationsRemoved', annotations_removed, \
             'auditRowsRedacted', audit_rows_redacted, 'locksRemoved', locks_removed) \
         FROM vin_deletion_requests WHERE tenant_id = $1::uuid AND id = $2::uuid"
    ))
    .bind(tenant_id)
    .bind(request_id)
    .execute(tx)
    .await?;
    Ok(())
}

/// What a batch of the removal of expired datasets removed, and the first and last retention date
/// (`YYYY-MM-DD`) of what it removed.
pub(crate) struct RetentionRemoval<'a> {
    pub(crate) datasets: i64,
    pub(crate) work_records: i64,
    pub(crate) annotations: i64,
    pub(crate) oldest_retain_until: &'a str,
    pub(crate) newest_retain_until: &'a str,
}

/// Writes the `retentionRecordsRemoved` row of the datasets that this transaction removed because
/// their retention date had passed (design 4.3, ADR-588). No operator acted, and the row is not
/// of one job: it has no operator, agent, job or VIN, and no ID in its detail.
pub(crate) async fn retention_records_removed(
    tx: &mut PgConnection,
    tenant_id: &str,
    removal: &RetentionRemoval<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, action, detail) \
         VALUES ($1::uuid, 'retentionRecordsRemoved', \
                 jsonb_build_object('datasets', $2::bigint, 'workRecords', $3::bigint, \
                     'annotations', $4::bigint, 'oldestRetainUntil', $5::text, \
                     'newestRetainUntil', $6::text))",
    )
    .bind(tenant_id)
    .bind(removal.datasets)
    .bind(removal.work_records)
    .bind(removal.annotations)
    .bind(removal.oldest_retain_until)
    .bind(removal.newest_retain_until)
    .execute(tx)
    .await?;
    Ok(())
}

/// What a batch of the removal of expired job details removed, and the first and last retention
/// date (`YYYY-MM-DD`) of what it took: of the jobs it marked, or of the events dated by their
/// receipt.
pub(crate) struct JobDetailsRemoval<'a> {
    /// The events removed with their jobs.
    pub(crate) events: i64,
    /// The events removed by the date of their receipt.
    pub(crate) events_without_job: i64,
    pub(crate) failure_details: i64,
    /// The stored objects handed to the sweep.
    pub(crate) objects: i64,
    pub(crate) comm_log_requests: i64,
    pub(crate) datasets: i64,
    /// The work records and annotations removed with those datasets.
    pub(crate) work_records: i64,
    pub(crate) annotations: i64,
    pub(crate) oldest_retain_until: &'a str,
    pub(crate) newest_retain_until: &'a str,
}

/// Writes the `retentionJobDetailsRemoved` row of what this transaction removed of jobs, or of
/// events, because their retention date had passed (design 4.3, ADR-589, ADR-590). No
/// operator acted, and the row is not of one job: it has no operator, agent, job or VIN, and no
/// ID in its detail.
pub(crate) async fn retention_job_details_removed(
    tx: &mut PgConnection,
    tenant_id: &str,
    removal: &JobDetailsRemoval<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, action, detail) \
         VALUES ($1::uuid, 'retentionJobDetailsRemoved', \
                 jsonb_build_object('events', $2::bigint, 'eventsWithoutJob', $3::bigint, \
                     'failureDetails', $4::bigint, 'oldestRetainUntil', $5::text, \
                     'newestRetainUntil', $6::text, 'objects', $7::bigint, \
                     'commLogRequests', $8::bigint, 'datasets', $9::bigint, \
                     'workRecords', $10::bigint, 'annotations', $11::bigint))",
    )
    .bind(tenant_id)
    .bind(removal.events)
    .bind(removal.events_without_job)
    .bind(removal.failure_details)
    .bind(removal.oldest_retain_until)
    .bind(removal.newest_retain_until)
    .bind(removal.objects)
    .bind(removal.comm_log_requests)
    .bind(removal.datasets)
    .bind(removal.work_records)
    .bind(removal.annotations)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `commLogUploadRequested` row of a communication-log request that this transaction
/// inserted or renewed (design 8.11, ADR-484, ADR-508).
///
/// The row names the operator who asked; the agent, the job, the VIN and the confirmation level
/// are copied from the job's row by the database. The detail holds the ownership generation
/// only: no VIN, and no scope digest, which is derived from the VIN. A count other than one row
/// is an internal error: the request is not committed without its record.
pub(crate) async fn comm_log_upload_requested(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    job_id: &str,
    generation: i64,
) -> Result<(), JobError> {
    let written = sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, agent_id, job_id, vin, action, \
             confirmation_level, detail) \
         SELECT tenant_id, $3::uuid, agent_id, id, vin, 'commLogUploadRequested', \
             confirmation_level, jsonb_build_object('generation', $4::bigint) \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid FOR SHARE",
    )
    .bind(tenant_id)
    .bind(job_id)
    .bind(operator_id)
    .bind(generation)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if written != 1 {
        return Err(JobError::Internal(format!(
            "the audit row of a log request was written {written} times"
        )));
    }
    Ok(())
}

/// Writes the `jobCancelRequested` row of an operator's cancel that this transaction recorded or
/// applied (ADR-568).
///
/// The row names the operator who asked; the agent, the job, the VIN and the confirmation level
/// are copied from the job's row. The detail says whether the server ended the job itself, as it
/// does for one it never sent.
pub(crate) async fn job_cancel_requested(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    job_id: &str,
    ended_by_server: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, agent_id, job_id, vin, action, \
             confirmation_level, detail) \
         SELECT tenant_id, $3::uuid, agent_id, id, vin, 'jobCancelRequested', \
             confirmation_level, jsonb_build_object('endedByServer', $4::boolean) \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid FOR SHARE",
    )
    .bind(tenant_id)
    .bind(job_id)
    .bind(operator_id)
    .bind(ended_by_server)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `jobReopenedWithoutLock` row of a job that a report from its agent reopened after the
/// expiry task had ended it at a deadline, and whose vehicle lock another job held (ADR-520 item 6),
/// in the transaction that stores the report.
///
/// No operator acted, so `operator_id` is NULL; the agent, the job, the VIN and the confirmation
/// level are copied from the job's row. The detail holds the reported state and the job that holds
/// the lock: no VIN.
pub(crate) async fn job_reopened_without_lock(
    tx: &mut PgConnection,
    tenant_id: &str,
    job_id: &str,
    state: &str,
    holder: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, agent_id, job_id, vin, action, confirmation_level, \
             detail) \
         SELECT tenant_id, agent_id, id, vin, 'jobReopenedWithoutLock', confirmation_level, \
             jsonb_build_object('state', $3::text, 'lockHeldBy', $4::text) \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid FOR SHARE",
    )
    .bind(tenant_id)
    .bind(job_id)
    .bind(state)
    .bind(holder)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `jobReportAfterVinDeletion` row of a report that changed nothing because its job's
/// VIN was deleted (ADR-604), in the transaction that stores the report. The detail holds the
/// reported state only.
pub(crate) async fn job_report_after_vin_deletion(
    tx: &mut PgConnection,
    tenant_id: &str,
    job_id: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, agent_id, job_id, action, detail) \
         SELECT tenant_id, agent_id, id, 'jobReportAfterVinDeletion', \
             jsonb_build_object('state', $3::text) \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid",
    )
    .bind(tenant_id)
    .bind(job_id)
    .bind(state)
    .execute(tx)
    .await?;
    Ok(())
}

/// Writes the `onSiteApproved` or `onSiteRefused` row of a decision that `agent_id` reported about
/// its own job (design 6.3, ADR-559, ADR-562), in the transaction that stores the report. The
/// operator, the decision and the device time are the report's; the agent, the job, the VIN and
/// the confirmation level are copied from the job's row, which stays locked until the transaction
/// ends, in the mode a report's own lock of its job takes, so that neither upgrades the other's.
/// `false` when the tenant has no such job of that agent: nothing is written.
pub(crate) async fn on_site_decision(
    tx: &mut PgConnection,
    tenant_id: &str,
    agent_id: &str,
    job_id: &str,
    operator_id: &str,
    approved: bool,
    decided_at: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let action = if approved {
        "onSiteApproved"
    } else {
        "onSiteRefused"
    };
    let written = sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, agent_id, job_id, vin, action, \
             confirmation_level, on_site_approved, agent_reported_at) \
         SELECT tenant_id, $4::uuid, agent_id, id, vin, $5, confirmation_level, $6, \
             $7::timestamptz \
         FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid AND agent_id = $3::uuid \
         FOR UPDATE",
    )
    .bind(tenant_id)
    .bind(job_id)
    .bind(agent_id)
    .bind(operator_id)
    .bind(action)
    .bind(approved)
    .bind(decided_at)
    .execute(tx)
    .await?
    .rows_affected();
    Ok(written > 0)
}

/// Why the audit row of a write about a dataset is not there.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WriteError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("the audit row of a write about a dataset was written {0} times")]
    Count(u64),
}

/// Writes the row of `action` for something made about a dataset in this transaction.
///
/// The row names the operator who made it; the job, the agent and the VIN are copied from the job
/// of the dataset. The detail is `detail`, an object, with the dataset's ID as `datasetId`. A
/// count other than one row is [`WriteError::Count`]: what was made is not committed without it.
/// The caller took the job's row lock before the dataset's ([`crate::datasets::Hold::Dataset`]).
async fn about_a_dataset(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    dataset_id: &str,
    action: &'static str,
    detail: serde_json::Value,
) -> Result<(), WriteError> {
    let written = sqlx::query(
        "INSERT INTO audit_log (tenant_id, operator_id, agent_id, job_id, vin, action, detail) \
         SELECT j.tenant_id, $3::uuid, j.agent_id, j.id, j.vin, $4, \
             $5::jsonb || jsonb_build_object('datasetId', d.id) \
         FROM datasets d JOIN jobs j ON j.tenant_id = d.tenant_id AND j.id = d.job_id \
         WHERE d.tenant_id = $1::uuid AND d.id = $2::uuid FOR SHARE OF j",
    )
    .bind(tenant_id)
    .bind(dataset_id)
    .bind(operator_id)
    .bind(action)
    .bind(detail.to_string())
    .execute(tx)
    .await?
    .rows_affected();
    if written != 1 {
        return Err(WriteError::Count(written));
    }
    Ok(())
}

/// Writes the `workRecordCreated` row of a work record inserted in this transaction (ADR-585).
/// The detail holds the record's ID, its dataset's and the template's ID and version, and no
/// value of a record ([`about_a_dataset`]).
pub(crate) async fn work_record_created(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    record_id: &str,
    dataset_id: &str,
    template_id: &str,
    template_version: i32,
) -> Result<(), WriteError> {
    let detail = serde_json::json!({
        "recordId": record_id,
        "templateId": template_id,
        "templateVersion": template_version,
    });
    about_a_dataset(
        tx,
        tenant_id,
        operator_id,
        dataset_id,
        "workRecordCreated",
        detail,
    )
    .await
}

/// Writes the `annotationAdded` row of an annotation inserted in this transaction (ADR-586). The
/// detail holds the annotation's ID and its dataset's, and nothing of what it says
/// ([`about_a_dataset`]).
pub(crate) async fn annotation_added(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    annotation_id: &str,
    dataset_id: &str,
) -> Result<(), WriteError> {
    let detail = serde_json::json!({ "annotationId": annotation_id });
    about_a_dataset(
        tx,
        tenant_id,
        operator_id,
        dataset_id,
        "annotationAdded",
        detail,
    )
    .await
}

/// Writes the `annotationDeleted` row of an annotation marked deleted in this transaction
/// (ADR-599). The detail holds the annotation's ID and its dataset's, and nothing of what it says
/// ([`about_a_dataset`]).
pub(crate) async fn annotation_deleted(
    tx: &mut PgConnection,
    tenant_id: &str,
    operator_id: &str,
    annotation_id: &str,
    dataset_id: &str,
) -> Result<(), WriteError> {
    let detail = serde_json::json!({ "annotationId": annotation_id });
    about_a_dataset(
        tx,
        tenant_id,
        operator_id,
        dataset_id,
        "annotationDeleted",
        detail,
    )
    .await
}
