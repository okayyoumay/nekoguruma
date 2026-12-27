//! `GET /api/v1/jobs/{jobId}` over real TCP against a throwaway PostgreSQL (design 6.8, 12,
//! ADR-469), and the `Location` of a creation.

use ngr_server_harness::http::{Reply, exchange, post_job};
use serde_json::{Value, json};

use crate::comm_log_uploads::{Who, alice, raw_get, who};
use crate::jobs::hold_named;
use crate::redeem::json;
use crate::session::Up;

/// A digest `hold_named` stores for the tenant.
const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) const OTHER_TENANT: &str = "00000000-0000-4000-8000-000000000002";

pub(crate) async fn exec(u: &Up, sql: String) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&u.w.pool)
        .await
        .unwrap();
}

pub(crate) fn path(job: &str) -> String {
    format!("/api/v1/jobs/{job}")
}

async fn get(u: &Up, target: &str, cookie: Option<&str>) -> Reply {
    exchange(u.s.addr, &raw_get(u.s.addr, target, cookie)).await
}

/// Creates an acquisition job for the agent as `creator`, after storing what it names; the
/// answer.
pub(crate) async fn create(u: &Up, creator: &Who) -> Reply {
    hold_named(&u.w.pool, &u.id).await;
    post(u, creator).await
}

/// Sends the creation request, which a second time replays it; the accepted answer.
async fn post(u: &Up, creator: &Who) -> Reply {
    let r = send(u, creator).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    r
}

/// Sends the creation request; whatever the answer is.
async fn send(u: &Up, creator: &Who) -> Reply {
    let body = json!({
        "kind": "acquire",
        "agentId": u.id,
        "vciId": "vci-1",
        "irDigests": [DIGEST],
    })
    .to_string();
    post_job(u.s.addr, &creator.cookie, "key-1", &body).await
}

/// The header lines of an answer, without the one that differs from answer to answer.
pub(crate) fn headers(r: &Reply) -> Vec<String> {
    let mut lines: Vec<String> = r
        .head
        .lines()
        .skip(1)
        .map(str::to_ascii_lowercase)
        .filter(|line| !line.starts_with("date:"))
        .collect();
    lines.sort();
    lines
}

pub(crate) fn created_id(r: &Reply) -> String {
    json(r)["jobId"].as_str().expect("a job ID").to_owned()
}

/// Puts `operator` on the allow-list of the agent.
pub(crate) async fn allow(u: &Up, operator: &Who) {
    exec(
        u,
        format!(
            "INSERT INTO agent_allowed_operators (tenant_id, agent_id, operator_id) \
             SELECT tenant_id, id, '{}' FROM agents WHERE id = '{}'",
            operator.id, u.id
        ),
    )
    .await;
}

/// The document `who` reads.
pub(crate) async fn read(u: &Up, who: &Who, job: &str) -> Value {
    let r = get(u, &path(job), Some(&who.cookie)).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    json(&r)
}

/// Asserts the one 404 of the route for `job` as `who`, the same as an ID no job has.
async fn assert_not_found(u: &Up, who: &Who, job: &str, what: &str) {
    let r = get(u, &path(job), Some(&who.cookie)).await;
    assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/problem+json"),
        "{what}"
    );
    assert_eq!(r.header("cache-control"), Some("no-store"), "{what}");
    assert_eq!(
        json(&r),
        json!({ "type": "about:blank", "title": "No such job", "status": 404 }),
        "{what}"
    );
    let unknown = path("00000000-0000-7000-8000-000000000000");
    let unknown = get(u, &unknown, Some(&who.cookie)).await;
    assert_eq!(headers(&r), headers(&unknown), "{what}");
}

pub(crate) async fn other_tenant(u: &Up) {
    exec(
        u,
        format!("INSERT INTO tenants (id, name) VALUES ('{OTHER_TENANT}', 'other')"),
    )
    .await;
}

async fn audit_rows(u: &Up) -> String {
    u.w.sql("SELECT count(*) FROM audit_log").await
}

#[tokio::test]
async fn a_creation_names_the_location_that_an_allowed_operator_reads_it_at() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let created = create(&u, &creator).await;
    let id = created_id(&created);
    let location = created.header("location").expect("a Location").to_owned();
    assert_eq!(location, path(&id));
    // A replay names it too.
    assert_eq!(
        post(&u, &creator).await.header("location"),
        Some(location.as_str())
    );
    let audits = audit_rows(&u).await;

    // Not the creator, and no role that could create a job.
    let viewer = who(&u, "viola", &["viewer"]).await;
    allow(&u, &viewer).await;
    let r = get(&u, &location, Some(&viewer.cookie)).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(json(&r), json(&created));
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    // Nor does an operator with no role at all need one.
    let bare = who(&u, "nora", &[]).await;
    allow(&u, &bare).await;
    assert_eq!(read(&u, &bare, &id).await, json(&created));
    assert_eq!(audit_rows(&u).await, audits, "a read is not audited");
    u.finish().await;
}

#[tokio::test]
async fn a_replay_by_a_creator_taken_off_the_list_is_the_creations_403() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let created = create(&u, &creator).await;
    let id = created_id(&created);
    exec(
        &u,
        format!(
            "DELETE FROM agent_allowed_operators WHERE operator_id = '{}'",
            creator.id
        ),
    )
    .await;
    let r = send(&u, &creator).await;
    assert_eq!(r.status, 403, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(r.header("location"), None);
    assert_eq!(
        json(&r),
        json!({
            "type": "about:blank",
            "title": "Not permitted to create this job",
            "status": 403,
        })
    );
    // Back on the list, the same request is the replay again.
    allow(&u, &creator).await;
    let again = post(&u, &creator).await;
    assert_eq!(created_id(&again), id);
    assert_eq!(again.header("location"), created.header("location"));
    u.finish().await;
}

#[tokio::test]
async fn a_failed_job_is_read_with_its_codes_and_without_the_detail() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    exec(
        &u,
        format!(
            "UPDATE jobs SET state = 'failed', failure_code = 'procedure', \
             procedure_code = 'P-7', failure_detail = 'coolant 93' WHERE id = '{id}'"
        ),
    )
    .await;
    let job = read(&u, &creator, &id).await;
    assert_eq!(job["state"], "failed");
    assert_eq!(
        job["failure"],
        json!({ "code": "procedure", "procedureCode": "P-7" })
    );
    assert!(!job.to_string().contains("coolant"), "{job}");
    u.finish().await;
}

#[tokio::test]
async fn a_job_is_not_found_by_an_operator_its_agent_does_not_list() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    let bob = who(&u, "bob", &["worker", "admin"]).await;
    assert_not_found(&u, &bob, &id, "never listed").await;
    // Having created the job does not make up for leaving the list.
    exec(
        &u,
        format!(
            "DELETE FROM agent_allowed_operators WHERE operator_id = '{}'",
            creator.id
        ),
    )
    .await;
    assert_not_found(&u, &creator, &id, "the creator, taken off the list").await;
    u.finish().await;
}

#[tokio::test]
async fn an_unknown_and_a_malformed_id_are_not_found() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    for job in [
        "00000000-0000-7000-8000-000000000000".to_owned(),
        "not-a-job".to_owned(),
        // Not UTF-8 once decoded.
        "%FF".to_owned(),
        id.to_uppercase(),
        format!("{{{id}}}"),
        id.replace('-', ""),
    ] {
        assert_not_found(&u, &creator, &job, &job).await;
    }
    u.finish().await;
}

#[tokio::test]
async fn a_job_of_another_tenant_is_not_found_although_its_agent_lists_the_caller() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    other_tenant(&u).await;
    // The job, its agent and the allow row belong to the other tenant; the caller does not.
    exec(
        &u,
        format!(
            "DELETE FROM audit_log WHERE job_id = '{id}'; \
             UPDATE jobs SET tenant_id = '{OTHER_TENANT}' WHERE id = '{id}'; \
             UPDATE agents SET tenant_id = '{OTHER_TENANT}' WHERE id = '{}'; \
             UPDATE agent_allowed_operators SET tenant_id = '{OTHER_TENANT}' \
             WHERE agent_id = '{}'",
            u.id, u.id
        ),
    )
    .await;
    assert_not_found(&u, &creator, &id, "another tenant's job").await;
    u.finish().await;
}

#[tokio::test]
async fn a_job_whose_agent_is_of_another_tenant_is_not_found() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    other_tenant(&u).await;
    exec(
        &u,
        format!(
            "UPDATE agents SET tenant_id = '{OTHER_TENANT}' WHERE id = '{}'; \
             UPDATE agent_allowed_operators SET tenant_id = '{OTHER_TENANT}' \
             WHERE agent_id = '{}'",
            u.id, u.id
        ),
    )
    .await;
    assert_not_found(&u, &creator, &id, "the agent's tenant").await;
    u.finish().await;
}

#[tokio::test]
async fn an_allow_row_of_another_tenant_does_not_let_the_job_be_read() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    read(&u, &creator, &id).await;
    other_tenant(&u).await;
    exec(
        &u,
        format!(
            "UPDATE agent_allowed_operators SET tenant_id = '{OTHER_TENANT}' \
             WHERE agent_id = '{}'",
            u.id
        ),
    )
    .await;
    assert_not_found(&u, &creator, &id, "the allow row's tenant").await;
    u.finish().await;
}

#[tokio::test]
async fn the_jobs_of_a_revoked_agent_stay_readable() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    exec(
        &u,
        format!("UPDATE agents SET revoked_at = now() WHERE id = '{}'", u.id),
    )
    .await;
    assert_eq!(read(&u, &creator, &id).await["jobId"], id.as_str());
    u.finish().await;
}

#[tokio::test]
async fn a_read_without_a_live_session_is_refused_as_for_the_whoami_route() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    let unknown = format!("ngr_session={}", "A".repeat(43));
    for (what, cookie) in [
        ("no cookie", None),
        ("an unknown session", Some(unknown.as_str())),
    ] {
        let r = get(&u, &path(&id), cookie).await;
        let me = get(&u, "/api/v1/me", cookie).await;
        assert_eq!(r.status, 401, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.body, me.body, "{what}");
        for header in ["www-authenticate", "set-cookie"] {
            assert_eq!(r.header(header), me.header(header), "{what}: {header}");
        }
    }
    u.finish().await;
}

#[tokio::test]
async fn head_answers_as_get_without_a_body_and_another_method_is_405() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    let request = raw_get(u.s.addr, &path(&id), Some(&creator.cookie));
    let r = exchange(u.s.addr, &request.replacen("GET", "HEAD", 1)).await;
    assert_eq!(r.status, 200, "{}", r.head);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.body, "");
    let r = exchange(u.s.addr, &request.replacen("GET", "PATCH", 1)).await;
    assert_eq!(r.status, 405, "{} {}", r.head, r.body);
    assert_eq!(r.header("allow"), Some("GET,HEAD"));
    u.finish().await;
}

#[tokio::test]
async fn a_failed_read_is_503_and_names_no_cause() {
    let u = Up::new().await;
    let creator = alice(&u).await;
    let id = created_id(&create(&u, &creator).await);
    // The session check does not read this table; the job's read does.
    exec(
        &u,
        "ALTER TABLE agent_allowed_operators RENAME TO gone".to_owned(),
    )
    .await;
    let r = get(&u, &path(&id), Some(&creator.cookie)).await;
    assert_eq!(r.status, 503, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(json(&r)["title"], "Job unavailable", "{}", r.body);
    assert!(!r.body.contains("gone"), "{}", r.body);
    u.finish().await;
}
