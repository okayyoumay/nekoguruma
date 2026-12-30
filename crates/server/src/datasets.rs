//! The dataset of a completed job's result (design 4.3, 4.5; ADR-583): its ingest and
//! `GET /api/v1/datasets/{datasetId}`.
//!
//! The ingest has two halves. The completion of a `result` upload reads the object back and judges
//! it ([`judge`]) before it writes the row `finished` with that verdict. The dataset is then made,
//! or the job marked with why it has none, by [`settle_dataset`], which the transaction that
//! completes the job and the one that finishes the upload both call, each with the job's row
//! locked, so that whichever comes second finds both and only it writes. A job that ends any other
//! way gets neither, and neither does a job whose dataset was removed because its retention date
//! had passed (`dataset_removed_at`, ADR-588). Neither half reads the object store inside a
//! transaction.
//!
//! A dataset of the kind `procedure` holds no copy of the values: its one chunk, of the format
//! `vmstate/1`, names the job's `result` object.
//!
//! A read is judged in this order: the request guard, the method (405), the session layer, the
//! dataset's job under the rule of `GET /api/v1/jobs/{jobId}` (ADR-567: the same 404 for every
//! dataset the caller may not read), then the values, read as the job's result is
//! ([`crate::job_results`], whose slots this route shares); values the store no longer holds are
//! 404 when the dataset is gone with them, as after the retention pass of job details (ADR-590).
//! Nothing is written. Never logged: the content, a digest or an object key.

use std::time::{Duration, Instant};

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::response::{IntoResponse, Response};
use diag_ir::{IR_SCHEMA_VERSION, VmState};
use serde::Deserialize;
use shared_proto::is_canonical_uuid;
use sqlx::{PgConnection, PgPool};

use crate::db;
use crate::job_results::{JobResults, Unread, json_bytes_response};
use crate::jobs::{listed_job, no_such_job, path_job_id};
use crate::operator_session::SessionOperator;
use crate::problem::database_failure;
use crate::uploads::{FinishedObject, StoredInstruction, finished_result, stored_instruction};

/// The route's path.
pub const PATH: &str = "/api/v1/datasets/{datasetId}";
/// A database failure is logged at most this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// What a finished `result` object is to the ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DatasetVerdict {
    /// A run's final state of this build's schema version.
    Ok,
    /// Not a run's final state.
    Malformed,
    /// A state of another schema version than this build's.
    UnknownSchemaVersion,
}

impl DatasetVerdict {
    /// The value of `job_objects.verdict` and, for a verdict that makes no dataset, of
    /// `jobs.dataset_error`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            DatasetVerdict::Ok => "ok",
            DatasetVerdict::Malformed => "malformed",
            DatasetVerdict::UnknownSchemaVersion => "unknownSchemaVersion",
        }
    }
}

/// Judges the bytes of a `result`: a JSON object, in UTF-8, whose `schema_version` is this build's
/// and that parses as a [`VmState`]. The version is looked at first, since a state of another
/// version need not parse; any other integer is another version. With a verdict other than `Ok`
/// comes where and why, without the content.
pub(crate) fn judge(bytes: &[u8]) -> (DatasetVerdict, Option<String>) {
    #[derive(Deserialize)]
    struct Probe {
        schema_version: serde_json::Number,
    }
    // Checked as a whole: the parser does not look at the text of the members it skips, and the
    // read of a dataset answers these bytes as JSON.
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let cause = format!("not UTF-8 after byte {}", error.valid_up_to());
            return (DatasetVerdict::Malformed, Some(cause));
        }
    };
    // A struct also reads from a JSON array, which is not the document the agent writes.
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return (
            DatasetVerdict::Malformed,
            Some("not a JSON object".to_owned()),
        );
    }
    // The parser's message can quote the content: its position and category only.
    let cause = |error: serde_json::Error| {
        format!(
            "{:?} error at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        )
    };
    let version = match serde_json::from_str::<Probe>(text) {
        Ok(probe) => probe.schema_version,
        Err(error) => return (DatasetVerdict::Malformed, Some(cause(error))),
    };
    if !is_integer(&version) {
        return (
            DatasetVerdict::Malformed,
            Some("schema_version is not an integer".to_owned()),
        );
    }
    if version.as_u64() != Some(u64::from(IR_SCHEMA_VERSION)) {
        let cause = format!("schema version {version}, this build's is {IR_SCHEMA_VERSION}");
        return (DatasetVerdict::UnknownSchemaVersion, Some(cause));
    }
    match serde_json::from_str::<VmState>(text) {
        Ok(_) => (DatasetVerdict::Ok, None),
        Err(error) => (DatasetVerdict::Malformed, Some(cause(error))),
    }
}

/// Whether the number is an integer. The parser holds one past 64 bits as a float, so an integral
/// float of 2^63 or more in magnitude counts as one.
fn is_integer(number: &serde_json::Number) -> bool {
    const PAST_I64: f64 = 9_223_372_036_854_775_808.0;
    number.is_i64()
        || number.is_u64()
        || number
            .as_f64()
            .is_some_and(|float| float.fract() == 0.0 && float.abs() >= PAST_I64)
}

/// Locks the job's row, which orders the two transactions that call [`settle_dataset`].
pub(crate) async fn lock_job(
    tx: &mut PgConnection,
    tenant: &str,
    job: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1 FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid FOR UPDATE")
        .bind(tenant)
        .bind(job)
        .execute(tx)
        .await?;
    Ok(())
}

/// What [`settle_dataset`] leaves for its caller to say after the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
    /// Nothing to say, whether or not anything was written.
    Done,
    /// The job's stored instruction does not decode, so its result is not known and nothing was
    /// written.
    Undecodable,
}

impl Settled {
    pub(crate) fn log(self, job: &str) {
        if self == Settled::Undecodable {
            tracing::warn!(
                job_id = %job,
                "dataset ingest: the stored job instruction does not decode"
            );
        }
    }
}

/// The dataset and its one chunk, made of the job's row and the result's row (`$3` key, `$4`
/// digest, `$5` size), and `jobs.dataset_id`. The times are the server's time of the job's end,
/// and the retention date is the job's (ADR-587).
/// The acquisition metadata the server does not know stays empty, and `ir_digest` is set only for
/// a job of one IR document.
const INGEST_SQL: &str = "WITH d AS ( \
       INSERT INTO datasets (tenant_id, id, job_id, kind, vin, ir_digest, captured_at, \
           retain_until) \
       SELECT tenant_id, gen_random_uuid(), id, 'procedure', vin, \
           CASE WHEN cardinality(ir_digests) = 1 THEN ir_digests[1] END, finished_at, \
           retain_until \
       FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid AND dataset_removed_at IS NULL \
       ON CONFLICT (tenant_id, job_id) WHERE kind = 'procedure' DO NOTHING \
       RETURNING tenant_id, id, job_id, captured_at), \
     c AS ( \
       INSERT INTO dataset_chunks (tenant_id, dataset_id, seq, from_time, to_time, storage_key, \
           digest, size_bytes, chunk_format) \
       SELECT tenant_id, id, 0, captured_at, captured_at, $3, $4, $5, 'vmstate/1' FROM d) \
     UPDATE jobs SET dataset_id = d.id FROM d \
     WHERE jobs.tenant_id = d.tenant_id AND jobs.id = d.job_id \
       AND jobs.dataset_id IS NULL AND jobs.dataset_error IS NULL \
       AND jobs.dataset_removed_at IS NULL";

/// Makes the job's dataset, or records why it has none, once the job has `completed` and the
/// result of the generation its instruction names is `finished` and judged, and neither has been
/// written; else nothing (an identification job's result is never a dataset, and a removed
/// dataset is not made again). The caller holds the job's row lock in a READ COMMITTED transaction.
pub(crate) async fn settle_dataset(
    tx: &mut PgConnection,
    tenant: &str,
    job: &str,
) -> Result<Settled, sqlx::Error> {
    let due: Option<(String,)> = sqlx::query_as(
        "SELECT agent_id::text FROM jobs WHERE tenant_id = $1::uuid AND id = $2::uuid \
         AND state = 'completed' AND kind <> 'identify' AND dataset_id IS NULL \
         AND dataset_error IS NULL AND dataset_removed_at IS NULL",
    )
    .bind(tenant)
    .bind(job)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((agent,)) = due else {
        return Ok(Settled::Done);
    };
    let generation = match stored_instruction(tx, tenant, job, &agent).await? {
        StoredInstruction::NoJob | StoredInstruction::Redacted => return Ok(Settled::Done),
        StoredInstruction::Undecodable => return Ok(Settled::Undecodable),
        StoredInstruction::Instruction(instruction) => instruction.ownership_generation,
    };
    let Some(result) = finished_result(tx, tenant, job, generation).await? else {
        return Ok(Settled::Done);
    };
    let Some(verdict) = result.verdict else {
        return Ok(Settled::Done);
    };
    if verdict == DatasetVerdict::Ok.name() {
        sqlx::query(INGEST_SQL)
            .bind(tenant)
            .bind(job)
            .bind(&result.storage_key)
            .bind(&result.digest)
            .bind(db::bigint(result.size)?)
            .execute(tx)
            .await?;
    } else {
        sqlx::query(
            "UPDATE jobs SET dataset_error = $3 WHERE tenant_id = $1::uuid AND id = $2::uuid \
             AND dataset_id IS NULL AND dataset_error IS NULL AND dataset_removed_at IS NULL",
        )
        .bind(tenant)
        .bind(job)
        .bind(&verdict)
        .execute(tx)
        .await?;
    }
    Ok(Settled::Done)
}

/// The SQL condition, as a string literal, for whether a row of `datasets` is of a kind that is
/// read under its job's rule (ADR-583 item 7). `$prefix` is the row's name with its dot, or empty.
macro_rules! procedure_dataset_condition {
    ($prefix:literal) => {
        concat!(
            $prefix,
            "kind = 'procedure' AND ",
            $prefix,
            "job_id IS NOT NULL"
        )
    };
}
pub(crate) use procedure_dataset_condition;

/// What [`readable_job`] keeps locked until its transaction ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    Nothing,
    /// The dataset's row, so that it is not removed while the caller writes something that names
    /// it (ADR-585), and before it its job's row, shared, under which the write's audit row
    /// copies the job's VIN (ADR-604). The job comes first, as in the passes that hold a job and
    /// then remove its datasets.
    Dataset,
}

/// The job of the `procedure` dataset `dataset`, if `operator` may read it: the read rule of a
/// dataset and of what is bound to it (ADR-583 item 7), which is that of its job ([`listed_job`]).
/// `dataset` is a canonical UUID.
pub(crate) async fn readable_job(
    tx: &mut PgConnection,
    operator: &SessionOperator,
    dataset: &str,
    hold: Hold,
) -> Result<Option<String>, sqlx::Error> {
    macro_rules! job_of_dataset {
        () => {
            concat!(
                "SELECT job_id::text FROM datasets WHERE tenant_id = $1::uuid AND id = $2::uuid \
                 AND ",
                procedure_dataset_condition!("")
            )
        };
    }
    if hold == Hold::Dataset {
        sqlx::query(concat!(
            "SELECT 1 FROM jobs WHERE tenant_id = $1::uuid AND id = \
             (SELECT job_id FROM datasets WHERE tenant_id = $1::uuid AND id = $2::uuid AND ",
            procedure_dataset_condition!(""),
            ") FOR SHARE"
        ))
        .bind(&operator.tenant_id)
        .bind(dataset)
        .execute(&mut *tx)
        .await?;
    }
    let query = match hold {
        Hold::Nothing => job_of_dataset!(),
        Hold::Dataset => concat!(job_of_dataset!(), " FOR KEY SHARE"),
    };
    let job: Option<(String,)> = sqlx::query_as(query)
        .bind(&operator.tenant_id)
        .bind(dataset)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((job,)) = job else {
        return Ok(None);
    };
    Ok(listed_job(tx, operator, &job).await?.map(|_| job))
}

/// What the database says of a dataset for a caller.
enum Found {
    NoSuchDataset,
    /// The dataset has no chunk that holds its values, or one of a size that cannot be.
    NoValues(String),
    Dataset {
        job: String,
        /// The `Dataset` document without `values`.
        metadata: String,
        values: FinishedObject,
    },
}

/// The dataset's job, that job under the read's rule, and the dataset, in one transaction.
async fn lookup(
    pool: &PgPool,
    operator: &SessionOperator,
    dataset: &str,
) -> Result<Found, sqlx::Error> {
    if !is_canonical_uuid(dataset) {
        return Ok(Found::NoSuchDataset);
    }
    let tenant = &operator.tenant_id;
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let Some(job) = readable_job(&mut tx, operator, dataset, Hold::Nothing).await? else {
        return Ok(Found::NoSuchDataset);
    };
    type Stored = (
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    );
    let row: Option<Stored> = sqlx::query_as(concat!(
        "SELECT json_build_object( \
             'datasetId', d.id, 'jobId', d.job_id, 'kind', d.kind, 'vin', d.vin, \
             'ecu', json_build_object('address', d.ecu_address, \
                 'partNumber', d.part_number, 'swVersion', d.sw_version), \
             'vci', json_build_object('model', d.vci_model, 'serial', d.vci_serial), \
             'versions', json_build_object('library', d.library_version, 'ir', d.ir_digest, \
                 'agent', d.agent_version), \
             'clockOffsetMillis', d.clock_offset_ms, \
             'capturedAt', ",
        db::utc_micros!("d.captured_at"),
        ")::text, \
             c.storage_key, c.digest, c.size_bytes, to_char(d.retain_until, 'YYYY-MM-DD') \
         FROM datasets d LEFT JOIN dataset_chunks c ON c.tenant_id = d.tenant_id \
             AND c.dataset_id = d.id AND c.seq = 0 AND c.chunk_format = 'vmstate/1' \
         WHERE d.tenant_id = $1::uuid AND d.id = $2::uuid"
    ))
    .bind(tenant)
    .bind(dataset)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((mut metadata, key, digest, size, retain_until)) = row else {
        return Ok(Found::NoSuchDataset);
    };
    let (Some(storage_key), Some(digest), Some(size)) = (key, digest, size) else {
        return Ok(Found::NoValues(job));
    };
    let Ok(size) = u64::try_from(size) else {
        return Ok(Found::NoValues(job));
    };
    // A dataset without a date has no `retainUntil`; the other members stay when null.
    if let Some(date) = retain_until
        && metadata.ends_with('}')
    {
        metadata.pop();
        metadata.push_str(&format!(
            ",\"retainUntil\":{}}}",
            serde_json::Value::from(date)
        ));
    }
    Ok(Found::Dataset {
        job,
        metadata,
        values: FinishedObject {
            storage_key,
            size,
            digest,
            verdict: None,
        },
    })
}

/// `GET /api/v1/datasets/{datasetId}`: 200 with the `Dataset`, its `values` the job's result as
/// uploaded.
pub async fn read(
    State(results): State<JobResults>,
    Extension(operator): Extension<SessionOperator>,
    dataset_id: Result<Path<String>, PathRejection>,
) -> Response {
    let dataset = match path_job_id(dataset_id) {
        Ok(dataset) => dataset,
        Err(problem) => return problem.into_response(),
    };
    match lookup(results.pool(), &operator, &dataset).await {
        Ok(Found::Dataset {
            job,
            mut metadata,
            values,
        }) => {
            if metadata.pop() != Some('}') {
                return results.damaged(&job, "the dataset's metadata is not an object", "");
            }
            metadata.push_str(",\"values\":");
            // The verdict `ok` was given to these very bytes (their length and SHA-256 are
            // checked), so they are spliced in as they are.
            match results
                .read_verified(&job, &values, metadata.into_bytes(), b"}")
                .await
            {
                Ok(bytes) => json_bytes_response(bytes),
                Err(Unread::Refused(refusal)) => refusal,
                // The retention pass may have removed the dataset and then its object since the
                // lookup (ADR-590): it is damage only if the dataset still names the object.
                Err(Unread::Gone(error)) => match lookup(results.pool(), &operator, &dataset).await
                {
                    Ok(Found::Dataset { values: now, .. })
                        if now.storage_key == values.storage_key =>
                    {
                        results.not_held(&job, &error)
                    }
                    found => unfound(&results, found),
                },
            }
        }
        found => unfound(&results, found),
    }
}

/// The answer for a lookup that gives no dataset to read.
fn unfound(results: &JobResults, found: Result<Found, sqlx::Error>) -> Response {
    match found {
        Ok(Found::NoSuchDataset | Found::Dataset { .. }) => no_such_job().into_response(),
        Ok(Found::NoValues(job)) => results.damaged(&job, "the dataset has no stored values", ""),
        Err(error) => database_failure(
            &error,
            "dataset read",
            ["Dataset unavailable", "The request failed"],
            results.database_gates(),
            Instant::now(),
            LOG_EVERY,
        )
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diag_ir::{Frame, Value};

    fn state(schema_version: u32) -> VmState {
        VmState {
            schema_version,
            pc: 3,
            stack: vec![Value::F64(1.5), Value::Bytes(vec![1, 2])],
            locals: vec![None, Some(Value::Bool(true))],
            globals: vec![Some(Value::I64(-7))],
            call_stack: vec![Frame {
                return_pc: 1,
                locals: vec![None],
            }],
            steps: 9,
            target: 0,
        }
    }

    /// A state of this build's version as text, with `member` as one more member at its front.
    fn with_member(member: &[u8]) -> Vec<u8> {
        let json = serde_json::to_vec(&state(IR_SCHEMA_VERSION)).unwrap();
        [&b"{"[..], member, &b","[..], &json[1..]].concat()
    }

    fn judged(bytes: &[u8]) -> DatasetVerdict {
        judge(bytes).0
    }

    #[test]
    fn a_state_of_this_version_as_the_agent_writes_it_is_ok() {
        let json = serde_json::to_vec(&state(IR_SCHEMA_VERSION)).unwrap();
        assert_eq!(judged(&json), DatasetVerdict::Ok);
    }

    #[test]
    fn the_version_is_judged_before_the_rest_of_the_state() {
        let other = IR_SCHEMA_VERSION + 1;
        let json = serde_json::to_vec(&state(other)).unwrap();
        assert_eq!(judged(&json), DatasetVerdict::UnknownSchemaVersion);
        let reshaped = format!(r#"{{"schema_version":{other},"registers":{{}}}}"#);
        assert_eq!(
            judged(reshaped.as_bytes()),
            DatasetVerdict::UnknownSchemaVersion
        );
    }

    #[test]
    fn any_other_integer_is_another_version_and_anything_else_is_no_version() {
        for version in [
            "-1",
            "-9223372036854775809",
            "4294967296",
            "18446744073709551615",
            "18446744073709551616",
        ] {
            let json = format!(r#"{{"schema_version":{version}}}"#);
            assert_eq!(
                judged(json.as_bytes()),
                DatasetVerdict::UnknownSchemaVersion,
                "{version}"
            );
        }
        for version in ["1.5", "-0.5", "\"1\"", "null", "true", "[1]"] {
            let json = format!(r#"{{"schema_version":{version}}}"#);
            assert_eq!(
                judged(json.as_bytes()),
                DatasetVerdict::Malformed,
                "{version}"
            );
        }
    }

    #[test]
    fn anything_that_is_not_a_state_is_malformed_and_its_cause_quotes_no_content() {
        let missing = format!(r#"{{"schema_version":{IR_SCHEMA_VERSION},"pc":"secret"}}"#);
        let as_array = serde_json::to_vec(&serde_json::json!([
            IR_SCHEMA_VERSION,
            0,
            [],
            [],
            [],
            [],
            0,
            0
        ]))
        .unwrap();
        let mut trailing = serde_json::to_vec(&state(IR_SCHEMA_VERSION)).unwrap();
        trailing.extend_from_slice(b" x");
        // A member the state does not have is skipped by the parser, its text unread.
        assert_eq!(judged(&with_member(b"\"x\":\"y\"")), DatasetVerdict::Ok);
        let not_utf8 = with_member(b"\"x\":\"\xff\"");
        for bytes in [
            &b""[..],
            b"\xff\xfe",
            b"not JSON",
            b"{}",
            br#"{"schema_version":"secret"}"#,
            br#"{"variant":"secret"}"#,
            missing.as_bytes(),
            &as_array,
            &trailing,
            &not_utf8,
        ] {
            let (verdict, cause) = judge(bytes);
            assert_eq!(
                verdict,
                DatasetVerdict::Malformed,
                "{}",
                String::from_utf8_lossy(bytes)
            );
            let cause = cause.expect("a cause");
            assert!(!cause.contains("secret"), "{cause}");
        }
    }
}
