//! `POST /api/v1/jobs/{jobId}/on-site-approval-token` over real TCP against a throwaway PostgreSQL
//! (design 6.3, 6.8, ADR-559, ADR-562). The token's layout and its checks are unit tests in
//! `shared-proto`; the audit row of the reported decision is in `agent_events.rs`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, host_header};
use shared_crypto::instruction::Envelope;
use shared_crypto::{approval, instruction};
use shared_proto::{AgentId, ApprovalToken, JobId, OnSiteDecision};

use crate::agent_events::own_job;
use crate::comm_log_uploads::{Who, alice, set, who};
use crate::control::second_agent;
use crate::redeem::json;
use crate::session::Up;

async fn waiting_job(u: &Up) -> String {
    let job = own_job(u, &u.id, true).await;
    set(u, &job, "confirmation_level = 'onSiteApproval'").await;
    job
}

const APPROVE: &str = r#"{"decision":"approve"}"#;

async fn post(u: &Up, who: Option<&Who>, job: &str) -> Reply {
    post_body(u, who, job, Some("application/json"), APPROVE).await
}

async fn post_body(
    u: &Up,
    who: Option<&Who>,
    job: &str,
    content_type: Option<&str>,
    body: &str,
) -> Reply {
    let addr = u.s.addr;
    let cookie = who.map_or_else(String::new, |who| format!("Cookie: {}\r\n", who.cookie));
    let content_type =
        content_type.map_or_else(String::new, |value| format!("Content-Type: {value}\r\n"));
    let raw = format!(
        "POST /api/v1/jobs/{job}/on-site-approval-token HTTP/1.1\r\n{}\r\nOrigin: {}\r\n{cookie}\
         {content_type}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        host_header(addr),
        pinned_origin(addr.port()),
        body.len(),
    );
    exchange(addr, &raw).await
}

/// A request whose head is `framing` after the session's headers, followed by `rest` and nothing
/// else, so that a body may be left unfinished.
async fn post_raw(u: &Up, who: &Who, job: &str, framing: &str, rest: &str) -> Reply {
    let addr = u.s.addr;
    let raw = format!(
        "POST /api/v1/jobs/{job}/on-site-approval-token HTTP/1.1\r\n{}\r\nOrigin: {}\r\n\
         Cookie: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{framing}\r\n\
         \r\n{rest}",
        host_header(addr),
        pinned_origin(addr.port()),
        who.cookie,
    );
    exchange(addr, &raw).await
}

fn assert_refused(r: &Reply, status: u16, code: Option<&str>, what: &str) {
    assert_eq!(r.status, status, "{what}: {} {}", r.head, r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/problem+json"),
        "{what}"
    );
    assert_eq!(json(r)["code"].as_str(), code, "{what}: {}", r.body);
    assert_eq!(json(r)["token"].as_str(), None, "{what}");
}

async fn now(u: &Up) -> u64 {
    u.w.sql("SELECT floor(extract(epoch FROM now()))::bigint::text")
        .await
        .parse()
        .unwrap()
}

#[tokio::test]
async fn an_allowed_operator_gets_a_signed_token_for_the_job_that_expires_in_five_minutes() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    // Not the job's creator alone and no role: the allow-list decides.
    let bob = who(&u, "bob", &[]).await;
    sqlx::query(
        "INSERT INTO agent_allowed_operators (tenant_id, agent_id, operator_id) \
         SELECT tenant_id, id, $2::uuid FROM agents WHERE id = $1::uuid",
    )
    .bind(&u.id)
    .bind(&bob.id)
    .execute(&u.w.pool)
    .await
    .unwrap();
    let tenant =
        u.w.sql(&format!(
            "SELECT tenant_id::text FROM jobs WHERE id = '{job}'"
        ))
        .await;
    for (state, decision, named) in [
        ("received", "approve", OnSiteDecision::Approve),
        ("precheck", "refuse", OnSiteDecision::Refuse),
        ("ready", "approve", OnSiteDecision::Approve),
    ] {
        set(&u, &job, &format!("state = '{state}'")).await;
        let before = now(&u).await;
        let request = format!(r#"{{"decision":"{decision}"}}"#);
        let r = post_body(&u, Some(&bob), &job, Some("application/json"), &request).await;
        let after = now(&u).await;
        assert_eq!(r.status, 200, "{state}: {} {}", r.head, r.body);
        assert_eq!(r.header("cache-control"), Some("no-store"));
        let body = json(&r);

        let blob = STANDARD.decode(body["token"].as_str().unwrap()).unwrap();
        let envelope = Envelope::split(&blob).unwrap();
        let key = u.w.key.public_key();
        assert_eq!(envelope.fingerprint(), &key.fingerprint());
        let signature = envelope.signature().unwrap();
        approval::verify(&key, envelope.payload(), &signature).unwrap();
        assert!(instruction::verify(&key, envelope.payload(), &signature).is_err());
        let token = ApprovalToken::decode(envelope.payload()).unwrap();
        assert_eq!(token.tenant_id, tenant);
        assert_eq!(token.operator_id, bob.id);
        assert_eq!(token.agent_id, AgentId(u.id.clone()));
        assert_eq!(token.job_id, JobId(job.clone()));
        assert_eq!(token.version, 2);
        assert_eq!(token.decision, named, "{state}");
        assert!((before..=after).contains(&token.issued_at), "{token:?}");
        assert_eq!(token.expires_at, token.issued_at + 300);
        let expires_at =
            u.w.sql(&format!(
                "SELECT to_char(to_timestamp({}) AT TIME ZONE 'UTC', \
                 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
                token.expires_at
            ))
            .await;
        assert_eq!(body["expiresAt"].as_str(), Some(expires_at.as_str()));
        // The agent registered no port.
        assert_eq!(body["approvalPort"], 8099);
    }
    sqlx::query("UPDATE agents SET approval_port = 8100 WHERE id = $1::uuid")
        .bind(&u.id)
        .execute(&u.w.pool)
        .await
        .unwrap();
    let r = post(&u, Some(&bob), &job).await;
    assert_eq!(json(&r)["approvalPort"], 8100, "{}", r.body);
    // Issuing is not recorded (ADR-562).
    assert_eq!(u.w.sql("SELECT count(*) FROM audit_log").await, "0");
    u.finish().await;
}

#[tokio::test]
async fn a_request_that_does_not_name_one_decision_is_400() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    let json_type = Some("application/json");
    const SHAPE: &str = "The body is not the expected JSON object";
    const VALUE: &str = "The decision must be approve or refuse";
    const TYPE: &str = "Content-Type must be application/json";
    for (content_type, body, title) in [
        (json_type, "", SHAPE),
        (json_type, "{}", SHAPE),
        (json_type, "approve", SHAPE),
        (json_type, r#""approve""#, SHAPE),
        (json_type, r#"["approve"]"#, SHAPE),
        (json_type, r#"{"decision":"maybe"}"#, VALUE),
        (json_type, r#"{"decision":"Approve"}"#, VALUE),
        (json_type, r#"{"decision":true}"#, SHAPE),
        (json_type, r#"{"decision":null}"#, SHAPE),
        (json_type, r#"{"decision":"approve","x":1}"#, SHAPE),
        (
            json_type,
            r#"{"decision":"refuse","decision":"approve"}"#,
            SHAPE,
        ),
        (json_type, r#"{"decision":"approve"} {}"#, SHAPE),
        (None, APPROVE, TYPE),
        (Some("text/plain"), APPROVE, TYPE),
    ] {
        let r = post_body(&u, Some(&caller), &job, content_type, body).await;
        let what = format!("{content_type:?} {body}");
        assert_refused(&r, 400, None, &what);
        assert_eq!(json(&r)["title"].as_str(), Some(title), "{what}");
    }
    // The body is judged before the job is looked up.
    let unknown = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f";
    let r = post_body(&u, Some(&caller), unknown, json_type, "{}").await;
    assert_refused(&r, 400, None, "an unknown job");
    u.finish().await;
}

#[tokio::test]
async fn a_json_content_type_with_a_charset_is_accepted() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    let content_type = Some("application/json; charset=utf-8");
    let r = post_body(&u, Some(&caller), &job, content_type, APPROVE).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    u.finish().await;
}

#[tokio::test]
async fn a_body_over_the_limit_is_413_and_one_that_does_not_arrive_is_408() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    // Declared over the limit and never sent: answered from the head alone.
    let declared = post_raw(&u, &caller, &job, "Content-Length: 4097", "").await;
    assert_refused(&declared, 413, None, "declared");
    // No declared length: one chunk just over the limit, with no terminating chunk.
    let chunk = format!("1001\r\n{}", "x".repeat(4097));
    let grown = post_raw(&u, &caller, &job, "Transfer-Encoding: chunked", &chunk).await;
    assert_refused(&grown, 413, None, "grown");
    // The head promises ten bytes and none follow.
    let started = std::time::Instant::now();
    let late = post_raw(&u, &caller, &job, "Content-Length: 10", "").await;
    assert_refused(&late, 408, None, "late");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    u.finish().await;
}

#[tokio::test]
async fn an_unknown_job_a_malformed_id_and_another_tenants_job_are_the_same_404() {
    let u = Up::with_queue(2, None).await;
    let caller = alice(&u).await;
    let (other, _) = second_agent(&u).await;
    let theirs = own_job(&u, &other, true).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO tenants (id, name) VALUES ('0194f0a2-0000-7000-8000-000000000001', 'other'); \
         UPDATE jobs SET tenant_id = '0194f0a2-0000-7000-8000-000000000001', \
             confirmation_level = 'onSiteApproval' WHERE id = '{theirs}'"
    )))
    .execute(&u.w.pool)
    .await
    .unwrap();
    for job in [
        theirs.as_str(),
        "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f",
        "not-a-job",
        // Not UTF-8 once decoded.
        "%FF",
    ] {
        let r = post(&u, Some(&caller), job).await;
        assert_refused(&r, 404, None, job);
        assert_eq!(json(&r)["title"].as_str(), Some("No such job"));
    }
    u.finish().await;
}

#[tokio::test]
async fn an_operator_not_allowed_on_the_agent_and_a_revoked_agent_are_403() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let mallory = who(&u, "mallory", &["worker", "actuatorTester"]).await;
    assert_refused(&post(&u, Some(&mallory), &job).await, 403, None, "mallory");
    // Permission is judged before the job's state.
    set(&u, &job, "state = 'running'").await;
    assert_refused(&post(&u, Some(&mallory), &job).await, 403, None, "running");
    set(&u, &job, "state = 'received'").await;
    let caller = alice(&u).await;
    assert_eq!(post(&u, Some(&caller), &job).await.status, 200);
    sqlx::query("UPDATE agents SET revoked_at = now() WHERE id = $1::uuid")
        .bind(&u.id)
        .execute(&u.w.pool)
        .await
        .unwrap();
    assert_refused(&post(&u, Some(&caller), &job).await, 403, None, "revoked");
    u.finish().await;
}

#[tokio::test]
async fn a_job_of_another_level_or_one_that_has_started_or_ended_is_409() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    for level in ["notifyOnly", "gracePeriod", "twoPerson"] {
        set(&u, &job, &format!("confirmation_level = '{level}'")).await;
        let r = post(&u, Some(&caller), &job).await;
        assert_refused(&r, 409, Some("NOT_AWAITING_APPROVAL"), level);
    }
    set(&u, &job, "confirmation_level = 'onSiteApproval'").await;
    for state in [
        "running",
        "verifying",
        "awaitingHmi",
        "cancelRequested",
        "completed",
        "failed",
        "cancelled",
        "expired",
        "preconditionFailed",
        "needsOnSiteRecovery",
    ] {
        set(&u, &job, &format!("state = '{state}'")).await;
        let r = post(&u, Some(&caller), &job).await;
        assert_refused(&r, 409, Some("NOT_AWAITING_APPROVAL"), state);
    }
    u.finish().await;
}

#[tokio::test]
async fn a_job_past_its_start_deadline_is_409() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    set(&u, &job, "start_deadline = now() - interval '1 second'").await;
    let r = post(&u, Some(&caller), &job).await;
    assert_refused(&r, 409, Some("NOT_AWAITING_APPROVAL"), "past deadline");
    u.finish().await;
}

#[tokio::test]
async fn a_job_whose_approval_is_recorded_is_409() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    set(&u, &job, "on_site_approved_at = now()").await;
    let r = post(&u, Some(&caller), &job).await;
    assert_refused(&r, 409, Some("NOT_AWAITING_APPROVAL"), "approved");
    u.finish().await;
}

#[tokio::test]
async fn a_request_without_a_session_is_401() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    assert_refused(&post(&u, None, &job).await, 401, None, "no cookie");
    // The session is judged before the job ID is read.
    let undecodable = post(&u, None, "%FF").await;
    assert_refused(&undecodable, 401, None, "no cookie, an undecodable ID");
    u.finish().await;
}

#[tokio::test]
async fn no_token_is_signed_with_a_key_that_is_no_longer_active() {
    let u = Up::with_queue(2, None).await;
    let job = waiting_job(&u).await;
    let caller = alice(&u).await;
    sqlx::query("UPDATE instruction_keys SET retired_at = now() WHERE key_id = $1")
        .bind(u.w.key.key_id())
        .execute(&u.w.pool)
        .await
        .unwrap();
    let r = post(&u, Some(&caller), &job).await;
    assert_refused(&r, 503, None, "retired key");
    // A job that does not wait is told so whatever the key.
    set(&u, &job, "state = 'running'").await;
    let r = post(&u, Some(&caller), &job).await;
    assert_refused(
        &r,
        409,
        Some("NOT_AWAITING_APPROVAL"),
        "retired key, running",
    );
    u.finish().await;
}
