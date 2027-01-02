//! The download URL route: `POST /api/v1/agent/downloads` (design 5.2, 13.3). An agent names what
//! it fetches for, either a job and the job's ownership generation or an offline kit (design
//! 5.7.2), then what it wants (`document`, `artifact` or `plan`; ADR-600) and the SHA-256 of it,
//! and gets a presigned URL to GET the object from, valid for [`GET_URL_EXPIRY`].
//!
//! A request is judged in this order, and the first step that applies answers: the request guard
//! (before routing), the method (405), the body (at most [`MAX_BODY`] bytes, 413; within 5 seconds,
//! 408; broken, 400), the shape (400; then, when the request carries `Ngr-Nonce`, the nonce and the
//! request target, 400), the bearer token (401 with `WWW-Authenticate: Bearer`), the
//! agent's row (401 and the agent's tokens dropped when it is revoked or missing, 503, 500), the
//! job or kit (404), the job's generation (404), what the job or kit names (404), the digest's row
//! (404), the stored key (500) and the object store (503, 500). All the 404 answers are one body,
//! so a caller learns nothing of which step refused it.
//!
//! What a job names is its stored instruction, decoded as the upload routes decode it for the
//! generation: a document is named when its digest is among the instruction's document hashes, an
//! artifact when it is the instruction's artifact hash. For an instruction of the kind
//! identification that carries a plan hash, the plan of that hash is named as a `plan`, and the
//! documents recorded for the tenant's stored plan (`identification_plan_documents`) are named as
//! documents. The objects the agent uploads (`job_objects`) are not downloads. The job's state
//! plays no part: only the generation must be the one the agent declares.
//!
//! A kit is one `offline_kits` holds for the caller's tenant and agent and that has not expired by
//! the database's clock. It names the documents it lists, its plan as a `plan` and the documents
//! recorded for that plan as documents (ADR-615); it names no artifact.
//!
//! The route only reads. A digest has a row in `ir_documents` or `artifacts` only for an object the
//! store read back, and the row holds the store's key. The route does no object-store I/O: the
//! store signs the URL, so an object the server holds no more still gets its URL and the GET fails
//! at the object server. A caller revoked after the agent's row was read keeps a URL that lives at
//! most [`GET_URL_EXPIRY`].
//!
//! Never logged: a token, a body, a digest, an object key or a URL (the SQLSTATE of a database
//! error only).

use std::fmt;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::json;
use shared_crypto::answer::body_digest;
use shared_proto::{JobInstruction, JobKind, is_canonical_uuid};
use sqlx::PgPool;

use crate::agent_caller::{self, Caller, Refusal};
use crate::answer_proof::Asked;
use crate::control::unauthorized;
use crate::db;
use crate::problem::Problem;
use crate::register::{bounded_body_within, is_json};
use crate::storage::{GET_URL_EXPIRY, ObjectKey, StoreError};
use crate::uploads::{
    DownloadWarning, MAX_BODY, Number, StoredInstruction, Uploads, is_digest, json_answer,
    parse_sha256, stored_instruction,
};

/// The route's path.
pub const PATH: &str = "/api/v1/agent/downloads";

/// The route shares the state of the upload routes: the pool, the session table and the object
/// store. Its warnings have gates of their own, one per reason (`Uploads::warn_download`).
type Downloads = Uploads;

// ---------------------------------------------------------------------------------------------
// Answers

fn problem(status: StatusCode, title: &'static str) -> Response {
    Problem::new(status, title).into_response()
}

/// The one 404: whatever step refused, the body is the same.
fn not_found() -> Response {
    problem(StatusCode::NOT_FOUND, "No such object")
}

fn internal() -> Response {
    problem(StatusCode::INTERNAL_SERVER_ERROR, "The request failed")
}

fn no_store() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "The object store is unavailable",
    )
}

fn db_failure(d: &Downloads, error: &sqlx::Error) -> Response {
    match db::failure(error) {
        db::Failure::Unavailable(why) => {
            d.warn_download(
                DownloadWarning::Unavailable,
                "the database is unavailable",
                &why,
            );
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database is unavailable",
            )
        }
        db::Failure::Internal(why) => {
            d.warn_download(DownloadWarning::Internal, "a statement failed", &why);
            internal()
        }
    }
}

fn store_failure(d: &Downloads, error: &StoreError) -> Response {
    // The store's messages are fixed text: no key or URL.
    d.warn_download(
        DownloadWarning::Store,
        "the object store failed",
        &error.to_string(),
    );
    match error {
        StoreError::Random(_) => internal(),
        _ => no_store(),
    }
}

// ---------------------------------------------------------------------------------------------
// The shape

/// The properties of the body, typed; nothing is judged yet.
#[derive(Default)]
struct Raw {
    job_id: Option<String>,
    generation: Option<Number>,
    kit_id: Option<String>,
    kind: Option<String>,
    sha256: Option<String>,
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Raw, D::Error> {
        struct RawVisitor;

        impl<'de> Visitor<'de> for RawVisitor {
            type Value = Raw;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a download request")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Raw, A::Error> {
                fn put<T, E: de::Error>(slot: &mut Option<T>, value: T) -> Result<(), E> {
                    match slot.replace(value) {
                        None => Ok(()),
                        Some(_) => Err(E::custom("duplicate property")),
                    }
                }
                let mut raw = Raw::default();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "jobId" => put(&mut raw.job_id, map.next_value()?)?,
                        "generation" => put(&mut raw.generation, map.next_value()?)?,
                        "kitId" => put(&mut raw.kit_id, map.next_value()?)?,
                        "kind" => put(&mut raw.kind, map.next_value()?)?,
                        "sha256" => put(&mut raw.sha256, map.next_value()?)?,
                        _ => return Err(de::Error::custom("unknown property")),
                    }
                }
                Ok(raw)
            }
        }

        deserializer.deserialize_map(RawVisitor)
    }
}

/// What an agent can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Document,
    Artifact,
    /// The identification plan of an identification job or of an offline kit.
    Plan,
}

impl Kind {
    /// The read of the store key of a tenant's digest (`$1`, `$2`) of this kind.
    fn key_sql(self) -> &'static str {
        match self {
            Kind::Document => {
                "SELECT storage_key FROM ir_documents \
                 WHERE tenant_id = $1::uuid AND digest = $2 AND kind = 'ecuDocument'"
            }
            Kind::Plan => {
                "SELECT storage_key FROM ir_documents \
                 WHERE tenant_id = $1::uuid AND digest = $2 AND kind = 'identificationPlan'"
            }
            Kind::Artifact => {
                "SELECT storage_key FROM artifacts WHERE tenant_id = $1::uuid AND digest = $2"
            }
        }
    }
}

/// What the object is fetched for.
#[derive(Debug, PartialEq, Eq)]
enum Of {
    /// A job, at the ownership generation the agent holds it for.
    Job { job_id: String, generation: u64 },
    /// An offline kit the server issued to the agent.
    Kit { kit_id: String },
}

/// What the body asks for, judged for its shape.
#[derive(Debug, PartialEq, Eq)]
struct Wanted {
    of: Of,
    kind: Kind,
    digest: String,
}

fn shape(headers: &HeaderMap, body: &[u8]) -> Option<Wanted> {
    if !is_json(headers) {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let raw = Raw::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    let of = match (raw.job_id, raw.generation, raw.kit_id) {
        (Some(job_id), Some(Number::Int(generation)), None)
            if is_canonical_uuid(&job_id) && i64::try_from(generation).is_ok() =>
        {
            Of::Job { job_id, generation }
        }
        (None, None, Some(kit_id)) if is_canonical_uuid(&kit_id) => Of::Kit { kit_id },
        _ => return None,
    };
    let kind = match raw.kind?.as_str() {
        "document" => Kind::Document,
        "artifact" => Kind::Artifact,
        "plan" => Kind::Plan,
        _ => return None,
    };
    let digest = raw.sha256.filter(|d| is_digest(d))?;
    Some(Wanted { of, kind, digest })
}

// ---------------------------------------------------------------------------------------------
// The database

enum Lookup {
    /// No job of that ID belongs to the agent.
    NoJob,
    /// No unexpired kit of that ID was issued to the agent.
    NoKit,
    /// The stored instruction does not decode.
    Undecodable,
    /// The job's generation is not the one declared.
    OtherGeneration,
    /// The instruction or the kit does not name the digest as that kind.
    NotNamed,
    /// The digest is named but the tenant has no row for it.
    NoRow,
    /// The key the object store issued for the object.
    Key(String),
}

/// What names the digest (the job's instruction or the kit), then the digest's row, in one
/// transaction.
async fn lookup(
    pool: &PgPool,
    tenant: &str,
    agent: &str,
    wanted: &Wanted,
    hash: [u8; 32],
) -> Result<Lookup, sqlx::Error> {
    let mut tx = pool.begin().await?;
    db::statement_timeouts(&mut tx).await?;
    let named = match &wanted.of {
        Of::Job { job_id, generation } => {
            let job = (job_id.as_str(), *generation);
            job_names(&mut tx, tenant, agent, job, wanted, hash).await?
        }
        Of::Kit { kit_id } => kit_names(&mut tx, tenant, agent, kit_id, wanted).await?,
    };
    if let Err(refused) = named {
        return Ok(refused);
    }
    let key: Option<(String,)> = sqlx::query_as(wanted.kind.key_sql())
        .bind(tenant)
        .bind(&wanted.digest)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(key.map_or(Lookup::NoRow, |(key,)| Lookup::Key(key)))
}

/// Whether the agent's job, at the generation, names the wanted object; the `Err` says why not.
async fn job_names(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    agent: &str,
    (job_id, generation): (&str, u64),
    wanted: &Wanted,
    hash: [u8; 32],
) -> Result<Result<(), Lookup>, sqlx::Error> {
    let instruction = match stored_instruction(tx, tenant, job_id, agent).await? {
        StoredInstruction::NoJob | StoredInstruction::Redacted => return Ok(Err(Lookup::NoJob)),
        StoredInstruction::Undecodable => return Ok(Err(Lookup::Undecodable)),
        StoredInstruction::Instruction(instruction) => instruction,
    };
    if instruction.ownership_generation != generation {
        return Ok(Err(Lookup::OtherGeneration));
    }
    if names(&instruction, wanted.kind, &hash) {
        return Ok(Ok(()));
    }
    if wanted.kind == Kind::Document
        && let Some(plan) = identification_plan(&instruction)
        && plan_names(tx, tenant, &diag_ir::plan::hex(plan), &wanted.digest).await?
    {
        return Ok(Ok(()));
    }
    Ok(Err(Lookup::NotNamed))
}

/// Whether the kit, issued to the agent and not expired, names the wanted object; the `Err` says
/// why not.
async fn kit_names(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    agent: &str,
    kit_id: &str,
    wanted: &Wanted,
) -> Result<Result<(), Lookup>, sqlx::Error> {
    let kit: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT plan_digest, COALESCE($4 = ANY (document_digests), false) FROM offline_kits \
         WHERE tenant_id = $1::uuid AND agent_id = $2::uuid AND id = $3::uuid \
         AND expires_at > now()",
    )
    .bind(tenant)
    .bind(agent)
    .bind(kit_id)
    .bind(&wanted.digest)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((plan, listed)) = kit else {
        return Ok(Err(Lookup::NoKit));
    };
    let named = match (wanted.kind, plan) {
        (Kind::Document, _) if listed => true,
        (Kind::Document, Some(plan)) => plan_names(tx, tenant, &plan, &wanted.digest).await?,
        (Kind::Plan, Some(plan)) => plan == wanted.digest,
        (Kind::Document | Kind::Plan, None) | (Kind::Artifact, _) => false,
    };
    Ok(if named { Ok(()) } else { Err(Lookup::NotNamed) })
}

/// Whether the instruction names `hash` as an object of `kind`.
fn names(instruction: &JobInstruction, kind: Kind, hash: &[u8; 32]) -> bool {
    match kind {
        Kind::Document => instruction.document_hashes.contains(hash),
        Kind::Artifact => instruction.artifact_hash.as_ref() == Some(hash),
        Kind::Plan => identification_plan(instruction) == Some(hash),
    }
}

/// The plan hash of an identification instruction.
fn identification_plan(instruction: &JobInstruction) -> Option<&[u8; 32]> {
    instruction
        .plan_hash
        .as_ref()
        .filter(|_| instruction.kind == JobKind::Identify)
}

/// Whether the plan `plan` is stored for the tenant and names the document `digest` (ADR-600).
async fn plan_names(
    tx: &mut sqlx::PgConnection,
    tenant: &str,
    plan: &str,
    digest: &str,
) -> Result<bool, sqlx::Error> {
    let (named,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM identification_plan_documents \
         WHERE tenant_id = $1::uuid AND plan_digest = $2 AND document_digest = $3)",
    )
    .bind(tenant)
    .bind(plan)
    .bind(digest)
    .fetch_one(tx)
    .await?;
    Ok(named)
}

// ---------------------------------------------------------------------------------------------
// The route

/// `POST /api/v1/agent/downloads`.
pub async fn url(State(d): State<Downloads>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = match bounded_body_within(body, MAX_BODY).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    // A shape that passed has a digest that parses.
    let Some((wanted, hash)) = shape(&parts.headers, &bytes)
        .and_then(|wanted| parse_sha256(&wanted.digest).map(|hash| (wanted, hash)))
    else {
        return problem(
            StatusCode::BAD_REQUEST,
            "The body is not the expected JSON object",
        );
    };
    let asked = match Asked::from_header(&parts) {
        Ok(asked) => asked,
        Err(error) => return error.into_response(),
    };
    let caller = match agent_caller::authenticate(d.pool(), d.sessions(), &parts.headers).await {
        Ok(caller) => caller,
        Err(Refusal::Unauthorized) => return unauthorized(),
        Err(Refusal::Database(error)) => return db_failure(&d, &error),
    };
    let answer = url_answer(&d, &caller, &wanted, hash).await;
    d.prover()
        .prove(asked.as_ref(), &caller.agent, body_digest(&bytes), answer)
        .await
}

/// What the route answers for an authenticated caller and a request that passed its shape.
async fn url_answer(d: &Downloads, caller: &Caller, wanted: &Wanted, hash: [u8; 32]) -> Response {
    let key = match lookup(d.pool(), &caller.tenant, &caller.agent.0, wanted, hash).await {
        Err(error) => return db_failure(d, &error),
        Ok(Lookup::NoJob | Lookup::NoKit | Lookup::OtherGeneration | Lookup::NotNamed) => {
            return not_found();
        }
        Ok(Lookup::Undecodable) => {
            d.warn_download(
                DownloadWarning::Undecodable,
                "a stored job instruction does not decode",
                "",
            );
            return internal();
        }
        Ok(Lookup::NoRow) => {
            // The instruction or kit names an object the server does not hold: its row is missing.
            d.warn_download(DownloadWarning::NoRow, "a named object has no row", "");
            return not_found();
        }
        Ok(Lookup::Key(key)) => key,
    };
    let Ok(key) = ObjectKey::parse(&key) else {
        d.warn_download(
            DownloadWarning::BadKey,
            "a stored object key does not parse",
            "",
        );
        return internal();
    };
    let Some(store) = d.store() else {
        return no_store();
    };
    match store.presign_get(&key) {
        Ok(url) => json_answer(
            StatusCode::OK,
            &json!({
                "url": url.expose(),
                "certificatePin": url.pin().to_string(),
                "expiresInSecs": GET_URL_EXPIRY.as_secs(),
            }),
        ),
        Err(error) => store_failure(d, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, header};

    fn headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        h
    }

    const JOB: &str = "0192f3a4-5b6c-7d8e-8f90-123456789abc";

    fn digest() -> String {
        "ab".repeat(32)
    }

    fn shaped(body: &str) -> Option<Wanted> {
        shape(&headers(), body.as_bytes())
    }

    fn body(job: &str, generation: &str, kind: &str, sha: &str) -> String {
        format!(r#"{{"jobId":{job},"generation":{generation},"kind":{kind},"sha256":{sha}}}"#)
    }

    fn good() -> String {
        body(
            &format!("\"{JOB}\""),
            "3",
            "\"document\"",
            &format!("\"{}\"", digest()),
        )
    }

    fn generation(wanted: Wanted) -> u64 {
        match wanted.of {
            Of::Job { generation, .. } => generation,
            Of::Kit { kit_id } => panic!("a kit request for {kit_id}"),
        }
    }

    #[test]
    fn a_kit_is_named_in_place_of_a_job_and_its_generation() {
        let sha = digest();
        let kit = format!(r#"{{"kitId":"{JOB}","kind":"plan","sha256":"{sha}"}}"#);
        let want = Wanted {
            of: Of::Kit {
                kit_id: JOB.to_owned(),
            },
            kind: Kind::Plan,
            digest: sha,
        };
        assert_eq!(shaped(&kit), Some(want));
        for bad in [
            kit.replace('}', &format!(r#","jobId":"{JOB}"}}"#)),
            kit.replace('}', r#","generation":1}"#),
            kit.replace(&format!("\"{JOB}\""), "null"),
            kit.replace(JOB, &JOB.to_uppercase()),
            good().replace('}', &format!(r#","kitId":"{JOB}"}}"#)),
        ] {
            assert_eq!(shaped(&bad), None, "{bad}");
        }
    }

    #[test]
    fn a_complete_body_is_the_request() {
        let want = Wanted {
            of: Of::Job {
                job_id: JOB.to_owned(),
                generation: 3,
            },
            kind: Kind::Document,
            digest: digest(),
        };
        assert_eq!(shaped(&good()), Some(want));
        let artifact = good().replace("document", "artifact");
        assert_eq!(shaped(&artifact).unwrap().kind, Kind::Artifact);
    }

    #[test]
    fn the_generation_is_an_integer_from_0_to_the_largest_i64() {
        let with =
            |g: &str| shaped(&good().replace("\"generation\":3", &format!("\"generation\":{g}")));
        assert_eq!(with("0").map(generation), Some(0));
        assert_eq!(
            with("9223372036854775807").map(generation),
            Some(i64::MAX as u64)
        );
        for bad in [
            "9223372036854775808",
            "18446744073709551616",
            "1e30",
            "-1",
            "1.5",
            "1.0",
            "1e3",
            "\"3\"",
            "null",
            "true",
            "[3]",
        ] {
            assert_eq!(with(bad), None, "{bad}");
        }
    }

    #[test]
    fn anything_but_the_four_exact_members_is_refused() {
        let job = format!("\"{JOB}\"");
        let sha = format!("\"{}\"", digest());
        let doc = "\"document\"";
        // Unknown, duplicate, missing and null members.
        assert_eq!(shaped(&good().replace('}', ",\"extra\":1}")), None);
        assert_eq!(
            shaped(&good().replace('}', ",\"kind\":\"document\"}")),
            None
        );
        assert_eq!(
            shaped(&format!(r#"{{"jobId":{job},"generation":3,"kind":{doc}}}"#)),
            None
        );
        assert_eq!(shaped(&body("null", "3", doc, &sha)), None);
        assert_eq!(shaped(&body(&job, "null", doc, &sha)), None);
        assert_eq!(shaped(&body(&job, "3", "null", &sha)), None);
        assert_eq!(shaped(&body(&job, "3", doc, "null")), None);
        assert_eq!(shaped("{}"), None);
        assert_eq!(shaped("[]"), None);
        assert_eq!(shaped(&format!("{} ", good())).map(generation), Some(3));
        assert_eq!(shaped(&format!("{}x", good())), None);
        // The wrong content type.
        assert!(shape(&HeaderMap::new(), good().as_bytes()).is_none());
    }

    #[test]
    fn the_job_the_kind_and_the_digest_are_exact() {
        let job = format!("\"{JOB}\"");
        let sha = format!("\"{}\"", digest());
        let doc = "\"document\"";
        assert!(shaped(&body(&job, "3", doc, &sha)).is_some());
        for bad_job in [
            "\"0192F3A4-5B6C-7D8E-8F90-123456789ABC\"",
            "\"0192f3a45b6c7d8e8f90123456789abc\"",
            "\"{0192f3a4-5b6c-7d8e-8f90-123456789abc}\"",
            "\"\"",
            "7",
        ] {
            assert_eq!(shaped(&body(bad_job, "3", doc, &sha)), None, "{bad_job}");
        }
        for bad_kind in ["\"Document\"", "\"result\"", "\"commLog\"", "\"\"", "1"] {
            assert_eq!(shaped(&body(&job, "3", bad_kind, &sha)), None, "{bad_kind}");
        }
        let upper = format!("\"{}\"", "AB".repeat(32));
        let short = format!("\"{}\"", "ab".repeat(31));
        let long = format!("\"{}\"", "ab".repeat(33));
        let prefixed = format!("\"sha256:{}\"", digest());
        for bad_sha in [upper, short, long, prefixed, "\"\"".to_owned()] {
            assert_eq!(shaped(&body(&job, "3", doc, &bad_sha)), None, "{bad_sha}");
        }
    }

    #[test]
    fn a_plan_is_named_by_an_identification_instructions_plan_hash_alone() {
        let mut i = instruction();
        assert!(!names(&i, Kind::Plan, &[4; 32]));
        i.kind = JobKind::Identify;
        assert!(names(&i, Kind::Plan, &[4; 32]));
        assert!(!names(&i, Kind::Plan, &[1; 32]));
        assert!(!names(&i, Kind::Document, &[4; 32]));
        i.plan_hash = None;
        assert!(!names(&i, Kind::Plan, &[4; 32]));
    }

    fn instruction() -> JobInstruction {
        JobInstruction {
            version: shared_proto::INSTRUCTION_VERSION,
            job_id: shared_proto::JobId(JOB.to_owned()),
            ownership_generation: 3,
            agent_id: shared_proto::AgentId(JOB.to_owned()),
            operator_id: "op".to_owned(),
            kind: JobKind::Acquire,
            confirmation_level: shared_proto::ConfirmationLevel::GracePeriod,
            vci: shared_proto::VciId("v".to_owned()),
            vin: None,
            document_hashes: vec![[1; 32], [2; 32]],
            artifact_hash: Some([3; 32]),
            intended_software_version: Some(b"SW 1.0".to_vec()),
            plan_hash: Some([4; 32]),
            issued_at: 1,
            start_deadline: 2,
        }
    }

    #[test]
    fn an_instruction_names_a_document_or_the_artifact_and_nothing_else() {
        let mut i = instruction();
        assert!(names(&i, Kind::Document, &[1; 32]));
        assert!(names(&i, Kind::Document, &[2; 32]));
        assert!(!names(&i, Kind::Document, &[3; 32]));
        assert!(!names(&i, Kind::Document, &[4; 32]));
        assert!(names(&i, Kind::Artifact, &[3; 32]));
        assert!(!names(&i, Kind::Artifact, &[1; 32]));
        assert!(!names(&i, Kind::Artifact, &[4; 32]));
        i.artifact_hash = None;
        assert!(!names(&i, Kind::Artifact, &[3; 32]));
        assert!(!names(&i, Kind::Artifact, &[0; 32]));
    }
}
