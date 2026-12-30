//! The retention setting per tenant and record kind (design 4.3, ADR-587) over real TCP against a
//! throwaway PostgreSQL: the three routes, the date that every end of a job writes, the
//! recomputation on a change and the order of a change and an end. Operators are made by SQL and
//! given a session in the server's table; jobs are rows the test inserts, ended through the
//! server's own paths.

use std::net::SocketAddr;
use std::time::Duration;

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, exchange_bytes, host_header};
use serde_json::{Value, json};
use server::retention_settings::MAX_BODY;
use sqlx::{Postgres, Transaction};

use crate::agent_events::{frame_of, own_job, read_ack, say, send};
use crate::comm_log_uploads::{alice, raw_get};
use crate::control::{Client, open, token};
use crate::documents::{Operator, operator_at};
use crate::job_cancel::post_cancel;
use crate::job_queue::{LONG, ack, add_job, add_job_with, command, reject, settings, until_row};
use crate::job_read::{OTHER_TENANT, exec, other_tenant};
use crate::jobs::{wait_for_lock, wait_for_locks};
use crate::redeem::json;
use crate::session::Up;

const PATH: &str = "/api/v1/retention-settings";
const KIND_PATH: &str = "/api/v1/retention-settings/jobResult";
/// The statement an end waits on, and the one a change does.
const SHARED_LOCK: &str = "SELECT pg_advisory_xact_lock_shared(";
const EXCLUSIVE_LOCK: &str = "SELECT pg_advisory_xact_lock(";
/// The statement that locks a job's row for an agent's report.
const END_LOCK: &str = "SELECT state, finished_at IS NOT NULL";
/// The statement of a refused command's end.
const REJECTION: &str = "WITH ended AS ( UPDATE jobs SET state = ";
/// The six states that end a job.
const END_STATES: [&str; 6] = [
    "completed",
    "failed",
    "cancelled",
    "expired",
    "preconditionFailed",
    "needsOnSiteRecovery",
];

struct Lab {
    u: Up,
    admin: Operator,
    tenant: String,
}

impl Lab {
    /// A server whose delivery queue runs, with a registered agent and an unscoped administrator.
    async fn new() -> Lab {
        Lab::of(Up::with_queue(2, Some(settings(LONG))).await).await
    }

    async fn of(u: Up) -> Lab {
        let tenant =
            u.w.sql(&format!(
                "SELECT tenant_id::text FROM agents WHERE id = '{}'",
                u.id
            ))
            .await;
        let admin = admin_of(&u, &tenant, "ada").await;
        Lab { u, admin, tenant }
    }

    /// The administrator sets the period.
    async fn set(&self, months: u32) {
        set_months(&self.u, &self.admin, months).await;
    }

    async fn remove(&self) {
        let r = delete_setting(&self.u, &self.admin).await;
        assert_eq!(r.status, 204, "{} {}", r.head, r.body);
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(r.body, "");
    }

    async fn put(&self, who: Option<&Operator>, path: &str, body: &str) -> Reply {
        let origin = pinned_origin(self.u.s.addr.port());
        let raw = request(
            self.u.s.addr,
            "PUT",
            path,
            who,
            Some(&origin),
            Some("application/json"),
            body,
        );
        exchange(self.u.s.addr, &raw).await
    }

    async fn delete(&self, who: Option<&Operator>, path: &str) -> Reply {
        let origin = pinned_origin(self.u.s.addr.port());
        let raw = request(self.u.s.addr, "DELETE", path, who, Some(&origin), None, "");
        exchange(self.u.s.addr, &raw).await
    }

    async fn list(&self, who: Option<&Operator>) -> Reply {
        let addr = self.u.s.addr;
        exchange(
            addr,
            &raw_get(addr, PATH, who.map(|who| who.cookie.as_str())),
        )
        .await
    }

    async fn listed(&self, who: &Operator) -> Value {
        let r = self.list(Some(who)).await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        assert_eq!(r.header("cache-control"), Some("no-store"));
        json(&r)
    }

    async fn sql(&self, query: &str) -> String {
        self.u.w.sql(query).await
    }

    /// The job's `retain_until`, `-` for none.
    async fn date(&self, job: &str) -> String {
        self.sql(&format!(
            "SELECT coalesce(retain_until::text, '-') FROM jobs WHERE id = '{job}'"
        ))
        .await
    }

    /// The job has ended and is kept until `months` after the UTC date of its end.
    async fn assert_dated(&self, job: &str, months: u32, what: &str) {
        let right = self
            .sql(&format!(
                "SELECT (retain_until = ((finished_at AT TIME ZONE 'UTC')::date \
                     + make_interval(months => {months}))::date)::text FROM jobs \
                 WHERE id = '{job}'"
            ))
            .await;
        assert_eq!(right, "true", "{what}: {}", self.date(job).await);
        self.assert_invariant().await;
    }

    /// The job is open and has no date.
    async fn assert_open(&self, job: &str, what: &str) {
        let row = self
            .sql(&format!(
                "SELECT concat_ws('|', (finished_at IS NULL)::text, \
                     (retain_until IS NULL)::text) FROM jobs WHERE id = '{job}'"
            ))
            .await;
        assert_eq!(row, "true|true", "{what}");
        self.assert_invariant().await;
    }

    /// No job is without a date while it has ended and its tenant has a setting, and no other job
    /// has one.
    async fn assert_invariant(&self) {
        let wrong = self
            .sql(
                "SELECT count(*) FROM jobs j WHERE (j.retain_until IS NULL) <> \
                     (j.finished_at IS NULL OR NOT EXISTS (SELECT 1 FROM retention_settings s \
                      WHERE s.tenant_id = j.tenant_id AND s.kind = 'jobResult'))",
            )
            .await;
        assert_eq!(wrong, "0", "a date is missing or left over");
    }

    /// The details of the audit rows of the changes, oldest first.
    async fn audits(&self) -> Vec<Value> {
        let text = self
            .sql(
                "SELECT coalesce(json_agg(detail ORDER BY id), '[]')::text FROM audit_log \
                 WHERE action = 'retentionSettingChanged'",
            )
            .await;
        serde_json::from_str(&text).unwrap()
    }

    /// An ended job of the lab's agent, ended at `finished` (a `timestamptz` literal).
    async fn ended_at(&self, finished: &str) -> String {
        let job = add_job_with(&self.u.w, &self.u.id, 0, b"x", &self.u.w.key.key_id(), 3600).await;
        exec(
            &self.u,
            format!(
                "UPDATE jobs SET state = 'completed', finished_at = '{finished}' \
                 WHERE id = '{job}'"
            ),
        )
        .await;
        job
    }

    /// A job of the lab's agent the queue leaves alone: it was delivered.
    async fn delivered(&self) -> String {
        own_job(&self.u, &self.u.id, true).await
    }

    async fn connect(&self) -> Client {
        open(self.u.s.addr, &token(&self.u).await).await
    }

    /// Takes the setting's lock as a change does and keeps it until the transaction ends.
    async fn hold_exclusive(&self) -> Transaction<'static, Postgres> {
        let mut tx = self.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('retentionSetting/' || $1, 0))")
            .bind(&self.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx
    }

    /// Holds the job's row.
    async fn hold_job(&self, job: &str) -> Transaction<'static, Postgres> {
        let mut tx = self.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM jobs WHERE id = $1::uuid FOR UPDATE")
            .bind(job)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx
    }

    async fn finish(self) {
        self.u.finish().await;
    }
}

pub(crate) async fn admin_of(u: &Up, tenant: &str, name: &str) -> Operator {
    person(u, tenant, name, &[("admin", "{}")]).await
}

async fn person(u: &Up, tenant: &str, name: &str, roles: &[(&str, &str)]) -> Operator {
    operator_at(&u.w.pool, &u.operator_sessions, tenant, name, roles).await
}

/// A request of the routes with the headers given.
pub(crate) fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    who: Option<&Operator>,
    origin: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> String {
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\n{}\r\nConnection: close\r\nContent-Length: {}\r\n",
        host_header(addr),
        body.len()
    );
    if let Some(origin) = origin {
        raw.push_str(&format!("Origin: {origin}\r\n"));
    }
    if let Some(content_type) = content_type {
        raw.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if let Some(who) = who {
        raw.push_str(&format!("Cookie: {}\r\n", who.cookie));
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    raw
}

/// `who` removes the setting; the answer.
pub(crate) async fn delete_setting(u: &Up, who: &Operator) -> Reply {
    let addr = u.s.addr;
    let origin = pinned_origin(addr.port());
    let raw = request(
        addr,
        "DELETE",
        KIND_PATH,
        Some(who),
        Some(&origin),
        None,
        "",
    );
    exchange(addr, &raw).await
}

/// `who` sets the period to `months`.
pub(crate) async fn set_months(u: &Up, who: &Operator, months: u32) {
    let addr = u.s.addr;
    let origin = pinned_origin(addr.port());
    let body = json!({ "months": months }).to_string();
    let raw = request(
        addr,
        "PUT",
        KIND_PATH,
        Some(who),
        Some(&origin),
        Some("application/json"),
        &body,
    );
    let r = exchange(addr, &raw).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(json(&r), json!({ "kind": "jobResult", "months": months }));
}

fn problem(r: &Reply, status: u16, code: Option<&str>, what: &str) {
    assert_eq!(r.status, status, "{what}: {} {}", r.head, r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/problem+json"),
        "{what}"
    );
    assert_eq!(json(r)["code"].as_str(), code, "{what}");
}

fn change(previous: Option<u32>, months: Option<u32>, jobs: u32, datasets: u32) -> Value {
    json!({
        "kind": "jobResult",
        "previousMonths": previous,
        "months": months,
        "jobs": jobs,
        "datasets": datasets,
    })
}

#[tokio::test]
async fn a_setting_is_made_changed_and_removed_and_every_ended_job_follows() {
    let lab = Lab::of(Up::new().await).await;
    let mut ended = Vec::new();
    for state in END_STATES {
        let job = lab.ended_at("2000-01-15T12:00:00Z").await;
        exec(
            &lab.u,
            format!("UPDATE jobs SET state = '{state}' WHERE id = '{job}'"),
        )
        .await;
        ended.push(job);
    }
    let open_job = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
    // Nothing has a date before the first setting.
    assert_eq!(lab.listed(&lab.admin).await, json!({ "settings": [] }));
    assert_eq!(lab.date(&ended[0]).await, "-");

    lab.set(1200).await;
    for job in &ended {
        // A date in the past is stored as it is.
        assert_eq!(lab.date(job).await, "2100-01-15");
    }
    lab.assert_open(&open_job, "an open job").await;
    assert_eq!(
        lab.listed(&lab.admin).await,
        json!({ "settings": [{ "kind": "jobResult", "months": 1200 }] })
    );

    lab.set(1).await;
    assert_eq!(lab.date(&ended[5]).await, "2000-02-15");
    // The stored value again writes nothing.
    let stamp = "SELECT updated_at::text || '|' || xmin::text FROM retention_settings";
    let before = lab.sql(stamp).await;
    let jobs_before = lab
        .sql("SELECT string_agg(xmin::text, ',' ORDER BY id) FROM jobs")
        .await;
    lab.set(1).await;
    assert_eq!(lab.sql(stamp).await, before);
    assert_eq!(
        lab.sql("SELECT string_agg(xmin::text, ',' ORDER BY id) FROM jobs")
            .await,
        jobs_before
    );

    // The removal, then a second one with nothing to remove.
    lab.remove().await;
    for job in &ended {
        assert_eq!(lab.date(job).await, "-");
    }
    assert_eq!(lab.listed(&lab.admin).await, json!({ "settings": [] }));
    lab.remove().await;
    assert_eq!(
        lab.audits().await,
        vec![
            change(None, Some(1200), 6, 0),
            change(Some(1200), Some(1), 6, 0),
            change(Some(1), None, 6, 0),
        ]
    );
    let actor = lab
        .sql(&format!(
            "SELECT count(*) FROM audit_log WHERE action = 'retentionSettingChanged' \
             AND operator_id = '{}' AND tenant_id = '{}' AND job_id IS NULL AND vin IS NULL",
            lab.admin.id(),
            lab.tenant
        ))
        .await;
    assert_eq!(actor, "3");
    lab.finish().await;
}

#[tokio::test]
async fn a_refused_request_writes_and_lists_nothing() {
    let lab = Lab::of(Up::new().await).await;
    let worker = person(&lab.u, &lab.tenant, "wanda", &[("worker", "{}")]).await;
    let scoped = person(&lab.u, &lab.tenant, "sam", &[("admin", r#"{"oem":["X"]}"#)]).await;
    let admin = Some(&lab.admin);
    let good = r#"{"months":12}"#;

    for body in [
        r#"{"months":0}"#,
        r#"{"months":1201}"#,
        r#"{"months":-1}"#,
        r#"{"months":9223372036854775807}"#,
    ] {
        let r = lab.put(admin, KIND_PATH, body).await;
        problem(&r, 422, Some("RETENTION_MONTHS_OUT_OF_BOUNDS"), body);
    }
    for body in [
        r#"{"months":12.0}"#,
        r#"{"months":1e1}"#,
        r#"{"months":"12"}"#,
        r#"{"months":null}"#,
        r#"{"months":true}"#,
        r#"{"months":18446744073709551616}"#,
        r#"{"months":9223372036854775808}"#,
        "{}",
        r#"{"months":12,"days":1}"#,
        r#"{"months":12,"months":12}"#,
        "[12]",
        "12",
        "",
        "{",
    ] {
        problem(&lab.put(admin, KIND_PATH, body).await, 400, None, body);
    }
    let addr = lab.u.s.addr;
    let origin = pinned_origin(addr.port());
    for content_type in [None, Some("text/plain")] {
        let raw = request(
            addr,
            "PUT",
            KIND_PATH,
            admin,
            Some(&origin),
            content_type,
            good,
        );
        problem(&exchange(addr, &raw).await, 400, None, "the Content-Type");
    }
    let over = format!("{good}{}", " ".repeat(MAX_BODY + 1 - good.len()));
    problem(&lab.put(admin, KIND_PATH, &over).await, 413, None, "1025");

    for kind in ["dataset", "jobresult", "JobResult", "jobResult%20", "%FF"] {
        let path = format!("{PATH}/{kind}");
        // The kind is judged before the body, which here is none this route takes.
        problem(&lab.put(admin, &path, "nonsense").await, 404, None, kind);
        problem(&lab.delete(admin, &path).await, 404, None, kind);
    }

    for (who, status, what) in [
        (Some(&worker), 403, "a worker"),
        (Some(&scoped), 403, "a scoped admin"),
        (None, 401, "no session"),
    ] {
        problem(&lab.put(who, KIND_PATH, good).await, status, None, what);
        problem(&lab.delete(who, KIND_PATH).await, status, None, what);
        problem(&lab.list(who).await, status, None, what);
    }
    // The role is judged before the kind and before a body that is announced and never sent.
    let other = format!("{PATH}/dataset");
    problem(
        &lab.put(Some(&scoped), &other, good).await,
        403,
        None,
        "kind",
    );
    let head = format!(
        "PUT {KIND_PATH} HTTP/1.1\r\n{}\r\nConnection: close\r\nOrigin: {origin}\r\n\
         Cookie: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        host_header(addr),
        scoped.cookie,
        MAX_BODY + 1
    );
    let r = exchange_bytes(addr, &head, b"", false).await;
    problem(&r, 403, None, "an unsent body");
    assert_eq!(r.header("connection"), Some("close"));

    for (method, path) in [("PUT", KIND_PATH), ("DELETE", KIND_PATH), ("GET", PATH)] {
        let raw = request(
            addr,
            method,
            path,
            admin,
            Some("http://attacker.example"),
            Some("application/json"),
            good,
        );
        problem(&exchange(addr, &raw).await, 403, None, method);
    }
    assert_eq!(
        lab.sql("SELECT count(*) FROM retention_settings").await,
        "0"
    );
    assert_eq!(lab.audits().await, Vec::<Value>::new());

    // The bounds themselves, and a body of exactly the limit.
    lab.set(1).await;
    lab.set(1200).await;
    let full = format!("{good}{}", " ".repeat(MAX_BODY - good.len()));
    assert_eq!(lab.put(admin, KIND_PATH, &full).await.status, 200);
    lab.finish().await;
}

// The role goes between the check before the body and the write.
#[tokio::test]
async fn a_role_removed_before_the_write_refuses_it() {
    let lab = Lab::of(Up::new().await).await;
    let held = lab.hold_exclusive().await;
    let (r, ()) = tokio::join!(
        lab.put(Some(&lab.admin), KIND_PATH, r#"{"months":12}"#),
        async {
            wait_for_lock(&lab.u.w, EXCLUSIVE_LOCK).await;
            exec(
                &lab.u,
                format!(
                    "DELETE FROM operator_roles WHERE operator_id = '{}'",
                    lab.admin.id()
                ),
            )
            .await;
            held.commit().await.unwrap();
        }
    );
    problem(&r, 403, None, "the role is gone");
    assert_eq!(
        lab.sql("SELECT count(*) FROM retention_settings").await,
        "0"
    );
    assert_eq!(lab.audits().await, Vec::<Value>::new());
    lab.finish().await;
}

/// A tenant beside the lab's with an agent, an operator and one job.
async fn other_tenants_job(lab: &Lab) -> String {
    other_tenant(&lab.u).await;
    let agent = "00000000-0000-4000-8000-00000000000b";
    exec(
        &lab.u,
        format!(
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
             VALUES ('{agent}', '{OTHER_TENANT}', 'b', 'user', 'b'::bytea); \
             INSERT INTO operators (id, tenant_id, subject, display_name) \
             VALUES (gen_random_uuid(), '{OTHER_TENANT}', 'bob', 'bob')"
        ),
    )
    .await;
    add_job(&lab.u.w, agent, 1, b"x").await
}

#[tokio::test]
async fn a_tenants_setting_and_lock_touch_no_other_tenant() {
    let lab = Lab::of(Up::new().await).await;
    let theirs = other_tenants_job(&lab).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO retention_settings (tenant_id, kind, months) \
             VALUES ('{OTHER_TENANT}', 'jobResult', 24); \
             UPDATE jobs SET state = 'completed', finished_at = '2030-01-01T00:00:00Z', \
                 retain_until = '2032-01-01' WHERE id = '{theirs}'"
        ),
    )
    .await;
    let mine = lab.ended_at("2030-01-01T00:00:00Z").await;

    assert_eq!(lab.listed(&lab.admin).await, json!({ "settings": [] }));
    lab.set(12).await;
    assert_eq!(lab.date(&mine).await, "2031-01-01");
    lab.remove().await;
    assert_eq!(lab.date(&theirs).await, "2032-01-01");
    assert_eq!(
        lab.sql("SELECT string_agg(months::text, ',') FROM retention_settings")
            .await,
        "24"
    );
    assert_eq!(
        lab.sql("SELECT count(DISTINCT tenant_id)::text || '|' || count(*)::text FROM audit_log")
            .await,
        "1|2"
    );

    // Their job's end does not wait for this tenant's lock.
    let held = lab.hold_exclusive().await;
    exec(
        &lab.u,
        format!(
            "UPDATE jobs SET state = 'received', finished_at = NULL, retain_until = NULL, \
                 start_deadline = now() - interval '1 second' WHERE id = '{theirs}'"
        ),
    )
    .await;
    assert_eq!(server::job_expiry::expire(&lab.u.w.pool).await.unwrap(), 1);
    held.commit().await.unwrap();
    lab.assert_dated(&theirs, 24, "their job").await;
    lab.finish().await;
}

// The date is of the UTC day of the end, whatever the session's time zone.
#[tokio::test]
async fn the_date_counts_from_the_utc_day_in_any_session_time_zone() {
    let lab = Lab::of(Up::new().await).await;
    let last = lab.ended_at("2027-01-31T23:59:59.999999Z").await;
    let first = lab.ended_at("2027-02-01T00:00:00Z").await;
    // The server's connections ask for UTC, so the change's own transaction is moved to another
    // zone as it stores the setting, and says which zone it ran in when it writes its audit row.
    exec(
        &lab.u,
        "CREATE TABLE seen (zone text); \
         CREATE FUNCTION in_tokyo() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM set_config('TimeZone', 'Asia/Tokyo', true); RETURN NEW; END $$; \
         CREATE FUNCTION note_zone() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN INSERT INTO seen VALUES (current_setting('TimeZone')); RETURN NEW; END $$; \
         CREATE TRIGGER in_tokyo BEFORE INSERT ON retention_settings \
             FOR EACH ROW EXECUTE FUNCTION in_tokyo(); \
         CREATE TRIGGER note_zone BEFORE INSERT ON audit_log_default \
             FOR EACH ROW EXECUTE FUNCTION note_zone()"
            .to_owned(),
    )
    .await;
    lab.set(1).await;
    assert_eq!(lab.date(&last).await, "2027-02-28");
    assert_eq!(lab.date(&first).await, "2027-03-01");
    assert_eq!(lab.sql("SELECT zone FROM seen").await, "Asia/Tokyo");

    lab.finish().await;
}

// A month end is clamped, and the date is always computed from the end.
#[tokio::test]
async fn months_are_added_to_the_end_with_the_month_end_clamped() {
    let lab = Lab::of(Up::new().await).await;
    for (end, months, until) in [
        ("2028-01-31", 1, "2028-02-29"),
        ("2028-02-29", 12, "2029-02-28"),
        ("2028-02-29", 48, "2032-02-29"),
        ("2026-08-31", 6, "2027-02-28"),
        ("2026-12-27", 1200, "2126-12-27"),
    ] {
        let job = lab.ended_at(&format!("{end}T12:00:00Z")).await;
        lab.set(months).await;
        assert_eq!(lab.date(&job).await, until, "{end} + {months}");
    }
    let job = lab.ended_at("2027-01-31T12:00:00Z").await;
    lab.set(1).await;
    assert_eq!(lab.date(&job).await, "2027-02-28");
    lab.set(2).await;
    assert_eq!(lab.date(&job).await, "2027-03-31");
    lab.finish().await;
}

// Every end an agent reports is dated, from the time it is stored.
#[tokio::test]
async fn an_agents_report_that_ends_a_job_dates_it_when_there_is_a_setting() {
    let lab = Lab::new().await;
    let mut client = lab.connect().await;
    let undated = lab.delivered().await;
    say(&mut client, 1, &undated, "completed", "").await;
    assert_eq!(lab.date(&undated).await, "-");
    lab.assert_invariant().await;

    lab.set(12).await;
    let mut seq = 1;
    for state in END_STATES {
        let job = lab.delivered().await;
        seq += 1;
        // The device's own time of the end plays no part.
        let extra = r#","occurredAtAgent":"2001-01-01T00:00:00Z""#;
        say(&mut client, seq, &job, state, extra).await;
        lab.assert_dated(&job, 12, state).await;
        assert_eq!(
            lab.sql(&format!(
                "SELECT (finished_at > now() - interval '1 minute')::text FROM jobs \
                 WHERE id = '{job}'"
            ))
            .await,
            "true"
        );
    }
    lab.finish().await;
}

/// Moves the job's end and date into the past, so that a rewrite shows.
async fn age(lab: &Lab, job: &str) {
    exec(
        &lab.u,
        format!(
            "UPDATE jobs SET finished_at = '2001-01-01T00:00:00Z', retain_until = '2002-01-01' \
             WHERE id = '{job}'"
        ),
    )
    .await;
}

/// Ends the job at its deadline by one pass of the expiry.
async fn expire_at_deadline(lab: &Lab, job: &str) {
    exec(
        &lab.u,
        format!("UPDATE jobs SET start_deadline = now() - interval '1 second' WHERE id = '{job}'"),
    )
    .await;
    assert_eq!(server::job_expiry::expire(&lab.u.w.pool).await.unwrap(), 1);
}

// A later report that replaces an end dates the new one; one that reopens the job clears
// the date; one that is ignored changes nothing.
#[tokio::test]
async fn a_replaced_end_is_dated_anew_and_a_reopened_job_has_no_date() {
    let lab = Lab::new().await;
    lab.set(12).await;
    let mut client = lab.connect().await;

    let recovery = lab.delivered().await;
    say(&mut client, 1, &recovery, "needsOnSiteRecovery", "").await;
    lab.assert_dated(&recovery, 12, "needs recovery").await;
    age(&lab, &recovery).await;
    say(&mut client, 2, &recovery, "completed", "").await;
    lab.assert_dated(&recovery, 12, "replaced").await;
    assert_ne!(lab.date(&recovery).await, "2002-01-01");

    let expired = lab.delivered().await;
    expire_at_deadline(&lab, &expired).await;
    lab.assert_dated(&expired, 12, "expired").await;
    age(&lab, &expired).await;
    say(&mut client, 3, &expired, "failed", "").await;
    lab.assert_dated(&expired, 12, "the agent's own end").await;
    assert_ne!(lab.date(&expired).await, "2002-01-01");

    // MOVE_SQL: an agent's recovery end is reopened. REOPEN_SQL: a deadline end is.
    let moved = lab.delivered().await;
    say(&mut client, 4, &moved, "needsOnSiteRecovery", "").await;
    say(&mut client, 5, &moved, "running", "").await;
    lab.assert_open(&moved, "reopened recovery").await;
    let reopened = lab.delivered().await;
    expire_at_deadline(&lab, &reopened).await;
    age(&lab, &reopened).await;
    // Ignored: the end and its date stay.
    say(&mut client, 6, &reopened, "received", "").await;
    assert_eq!(lab.date(&reopened).await, "2002-01-01");
    say(&mut client, 7, &reopened, "running", "").await;
    lab.assert_open(&reopened, "reopened deadline end").await;
    // A report time and a delivery stamp write no date.
    say(&mut client, 8, &reopened, "running", "").await;
    say(&mut client, 9, &reopened, "received", "").await;
    lab.assert_open(&reopened, "touched").await;
    lab.finish().await;
}

// One statement ends jobs of two tenants, each with its own tenant's date.
#[tokio::test]
async fn an_expiry_pass_dates_each_tenants_jobs_with_its_own_setting() {
    let lab = Lab::of(Up::new().await).await;
    let theirs = other_tenants_job(&lab).await;
    let mine = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
    lab.set(12).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO retention_settings (tenant_id, kind, months) \
             VALUES ('{OTHER_TENANT}', 'jobResult', 36); \
             UPDATE jobs SET start_deadline = now() - interval '1 second'"
        ),
    )
    .await;
    assert_eq!(server::job_expiry::expire(&lab.u.w.pool).await.unwrap(), 2);
    lab.assert_dated(&mine, 12, "mine").await;
    lab.assert_dated(&theirs, 36, "theirs").await;
    lab.finish().await;
}

/// Waits until the job has ended.
async fn until_ended(lab: &Lab, job: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while lab
        .sql(&format!(
            "SELECT (finished_at IS NOT NULL)::text FROM jobs WHERE id = '{job}'"
        ))
        .await
        != "true"
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the job never ended: {}",
            lab.sql(&format!(
                "SELECT row_to_json(j)::text FROM jobs j WHERE id = '{job}'"
            ))
            .await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// The delivery queue's ends.
#[tokio::test]
async fn the_delivery_queues_ends_are_dated() {
    let lab = Lab::new().await;
    lab.set(12).await;
    // No connection is needed for the sweep.
    let retired = add_job_with(&lab.u.w, &lab.u.id, 1, b"r", &"a".repeat(64), 3600).await;
    until_ended(&lab, &retired).await;
    lab.assert_dated(&retired, 12, "retired key").await;

    let big = add_job(&lab.u.w, &lab.u.id, 2, &vec![0u8; 200_000]).await;
    let refused = add_job(&lab.u.w, &lab.u.id, 3, b"refused").await;
    let mut client = lab.connect().await;
    let (command_id, bytes) = command(&mut client).await;
    assert_eq!(bytes, b"refused");
    until_ended(&lab, &big).await;
    lab.assert_dated(&big, 12, "too large").await;
    reject(&mut client, &command_id, "malformed").await;
    until_row(
        &lab.u.w,
        &refused,
        "failed|1|true|false|instructionRejected|malformed|true",
    )
    .await;
    lab.assert_dated(&refused, 12, "refused").await;
    lab.finish().await;
}

// An operator cancels a job that was never sent.
#[tokio::test]
async fn a_cancel_that_ends_the_job_dates_it() {
    let lab = Lab::of(Up::new().await).await;
    lab.set(12).await;
    let worker = alice(&lab.u).await;
    // No agent is connected, so the job is never sent and the cancel ends it.
    let job = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
    let origin = pinned_origin(lab.u.s.addr.port());
    let r = post_cancel(lab.u.s.addr, &job, Some(&worker.cookie), Some(&origin)).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    // The job's document shows the date the job was given.
    assert_eq!(json(&r)["state"], "cancelled");
    lab.assert_dated(&job, 12, "cancelled").await;
    let date = lab
        .u
        .w
        .sql(&format!(
            "SELECT retain_until::text FROM jobs WHERE id = '{job}'"
        ))
        .await;
    assert_eq!(json(&r)["retainUntil"], date.as_str(), "{}", r.body);
    lab.finish().await;
}

// The reconcile ends a job the agent no longer holds.
#[tokio::test]
async fn a_job_ended_by_a_reconcile_is_dated() {
    let lab = Lab::new().await;
    lab.set(12).await;
    let job = lab.delivered().await;
    let mut client = lab.connect().await;
    send(&mut client, r#"{"type":"reconcile","heldJobs":[]}"#).await;
    until_ended(&lab, &job).await;
    lab.assert_dated(&job, 12, "not held").await;
    lab.finish().await;
}

/// What ends the job in [`an_end_that_meets_a_change_reads_the_setting_it_committed`].
#[derive(Debug, Clone, Copy)]
enum Ending {
    Report,
    Cancel,
    Reconcile,
    Expiry,
    RetiredKey,
    Refused,
    TooLarge,
}

// An end that starts while a change holds the lock waits with no job's row locked, so that the
// change's recomputation cannot wait for it, and reads what the change committed.
#[tokio::test]
async fn an_end_that_meets_a_change_reads_the_setting_it_committed() {
    for ending in [
        Ending::Report,
        Ending::Cancel,
        Ending::Reconcile,
        Ending::Expiry,
        Ending::RetiredKey,
        Ending::Refused,
        Ending::TooLarge,
    ] {
        for then in [Some(24), None] {
            let lab = Lab::new().await;
            lab.set(12).await;
            let worker = alice(&lab.u).await;
            let mut held = lab.hold_exclusive().await;
            let changed = match then {
                Some(months) => format!("UPDATE retention_settings SET months = {months}"),
                None => "DELETE FROM retention_settings".to_owned(),
            };
            sqlx::raw_sql(sqlx::AssertSqlSafe(changed))
                .execute(&mut *held)
                .await
                .unwrap();
            let waits = async |job: &str| {
                wait_for_lock(&lab.u.w, SHARED_LOCK).await;
                sqlx::query("SELECT 1 FROM jobs WHERE id = $1::uuid FOR UPDATE NOWAIT")
                    .bind(job)
                    .fetch_one(&lab.u.w.pool)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{ending:?} holds the row while it waits: {error}")
                    });
            };
            let job = match ending {
                Ending::Report => {
                    let job = lab.delivered().await;
                    let mut client = lab.connect().await;
                    send(&mut client, &frame_of(1, &job, "completed", "")).await;
                    waits(&job).await;
                    held.commit().await.unwrap();
                    assert_eq!(read_ack(&mut client).await, 1);
                    job
                }
                Ending::Cancel => {
                    let job = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
                    let origin = pinned_origin(lab.u.s.addr.port());
                    let (r, ()) = tokio::join!(
                        post_cancel(lab.u.s.addr, &job, Some(&worker.cookie), Some(&origin)),
                        async {
                            waits(&job).await;
                            held.commit().await.unwrap();
                        }
                    );
                    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
                    job
                }
                Ending::Reconcile => {
                    let job = lab.delivered().await;
                    let mut client = lab.connect().await;
                    send(&mut client, r#"{"type":"reconcile","heldJobs":[]}"#).await;
                    waits(&job).await;
                    held.commit().await.unwrap();
                    job
                }
                Ending::Expiry => {
                    let job = lab.delivered().await;
                    tokio::join!(expire_at_deadline(&lab, &job), async {
                        waits(&job).await;
                        held.commit().await.unwrap();
                    });
                    job
                }
                Ending::RetiredKey => {
                    let job =
                        add_job_with(&lab.u.w, &lab.u.id, 1, b"r", &"a".repeat(64), 3600).await;
                    waits(&job).await;
                    held.commit().await.unwrap();
                    job
                }
                Ending::Refused => {
                    let job = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
                    let mut client = lab.connect().await;
                    let (command_id, _) = command(&mut client).await;
                    reject(&mut client, &command_id, "malformed").await;
                    waits(&job).await;
                    held.commit().await.unwrap();
                    job
                }
                Ending::TooLarge => {
                    let job = add_job(&lab.u.w, &lab.u.id, 1, &vec![0u8; 200_000]).await;
                    let _client = lab.connect().await;
                    waits(&job).await;
                    held.commit().await.unwrap();
                    until_ended(&lab, &job).await;
                    job
                }
            };
            until_ended(&lab, &job).await;
            match then {
                Some(months) => {
                    lab.assert_dated(&job, months, &format!("{ending:?}")).await;
                }
                None => {
                    assert_eq!(lab.date(&job).await, "-", "{ending:?}");
                    lab.assert_invariant().await;
                }
            }
            lab.finish().await;
        }
    }
}

// A change waits for an end that has read the old setting, and then recomputes it. The
// report holds the setting's lock before it locks the job's row, so the two do not deadlock.
#[tokio::test]
async fn a_change_waits_for_a_running_end_and_recomputes_it() {
    let lab = Lab::new().await;
    lab.set(12).await;
    let job = lab.delivered().await;
    let mut client = lab.connect().await;
    let held = lab.hold_job(&job).await;
    send(&mut client, &frame_of(1, &job, "completed", "")).await;
    wait_for_lock(&lab.u.w, END_LOCK).await;
    tokio::join!(lab.set(24), async {
        wait_for_lock(&lab.u.w, EXCLUSIVE_LOCK).await;
        held.commit().await.unwrap();
    });
    assert_eq!(read_ack(&mut client).await, 1);
    lab.assert_dated(&job, 24, "recomputed").await;
    assert_eq!(lab.audits().await[1], change(Some(12), Some(24), 1, 0));
    lab.finish().await;
}

// A report that replaces an end, a cancel and a pass that meet a running change wait for
// it, holding no row it needs.
#[tokio::test]
async fn ends_that_meet_a_running_change_wait_for_it_without_a_deadlock() {
    let lab = Lab::new().await;
    lab.set(12).await;
    let worker = alice(&lab.u).await;
    let mut client = lab.connect().await;
    let recovery = lab.delivered().await;
    say(&mut client, 1, &recovery, "needsOnSiteRecovery", "").await;
    let expiring = lab.delivered().await;

    // The change stops at this ended job's row, with the setting's lock taken.
    let held = lab.hold_job(&recovery).await;
    let origin = pinned_origin(lab.u.s.addr.port());
    let recompute = wait_for_lock(&lab.u.w, "UPDATE jobs SET retain_until");
    tokio::join!(lab.set(24), async {
        recompute.await;
        send(&mut client, &frame_of(2, &recovery, "completed", "")).await;
        let (cancelled, (), ()) = tokio::join!(
            post_cancel(lab.u.s.addr, &recovery, Some(&worker.cookie), Some(&origin)),
            expire_at_deadline(&lab, &expiring),
            async {
                wait_for_locks(&lab.u.w, SHARED_LOCK, 3).await;
                held.commit().await.unwrap();
            }
        );
        // Which of the report and the cancel goes first is not fixed: the cancel finds the job
        // ended either way.
        assert_eq!(cancelled.status, 409, "{}", cancelled.body);
    });
    assert_eq!(read_ack(&mut client).await, 2);
    lab.assert_dated(&recovery, 24, "replaced").await;
    lab.assert_dated(&expiring, 24, "expired").await;
    lab.finish().await;
}

// A refused command's write and a change that runs beside it do not deadlock when another
// transaction ends one of the refused jobs while the write waits for it: the write takes the
// setting's lock before it locks a row, so the change waits for the whole write.
#[tokio::test]
async fn a_rejection_that_meets_another_end_does_not_deadlock_with_a_change() {
    let lab = Lab::new().await;
    lab.set(12).await;
    let mut jobs = Vec::new();
    for order in 1..=3 {
        jobs.push(add_job(&lab.u.w, &lab.u.id, order, b"x").await);
    }
    let [first, second, third] = [&jobs[0], &jobs[1], &jobs[2]];
    // Counts the writes that ended `second`, the rolled back ones too.
    exec(
        &lab.u,
        format!(
            "CREATE SEQUENCE ends; \
             CREATE FUNCTION count_end() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN PERFORM nextval('ends'); RETURN NEW; END $$; \
             CREATE TRIGGER count_end BEFORE UPDATE ON jobs FOR EACH ROW \
                 WHEN (OLD.id = '{second}' AND OLD.finished_at IS NULL \
                       AND NEW.failure_code = 'instructionRejected') \
                 EXECUTE FUNCTION count_end()"
        ),
    )
    .await;
    let mut client = lab.connect().await;
    let mut commands = Vec::new();
    for _ in &jobs {
        commands.push(command(&mut client).await.0);
    }

    // The write of the first refusal waits, so that the other two arrive meanwhile and are
    // written together.
    let held = lab.hold_job(first).await;
    reject(&mut client, &commands[0], "malformed").await;
    wait_for_lock(&lab.u.w, REJECTION).await;
    // Another end of the third job, not committed yet, as a transaction that ends jobs makes it.
    let mut other = lab.u.w.pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('retentionSetting/' || $1, 0))",
    )
    .bind(&lab.tenant)
    .execute(&mut *other)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE jobs SET state = 'expired', finished_at = now(), expired_at_deadline = true, \
             retain_until = ((now() AT TIME ZONE 'UTC')::date + interval '12 months')::date \
         WHERE id = $1::uuid",
    )
    .bind(third)
    .execute(&mut *other)
    .await
    .unwrap();
    reject(&mut client, &commands[1], "malformed").await;
    reject(&mut client, &commands[2], "malformed").await;
    // Nothing shows that the server has read them.
    tokio::time::sleep(Duration::from_millis(500)).await;
    held.commit().await.unwrap();
    until_ended(&lab, first).await;
    wait_for_lock(&lab.u.w, REJECTION).await;

    // `lab.set` asserts the 200.
    tokio::join!(lab.set(24), async {
        wait_for_lock(&lab.u.w, EXCLUSIVE_LOCK).await;
        other.commit().await.unwrap();
    });
    until_ended(&lab, second).await;
    for job in &jobs {
        lab.assert_dated(job, 24, "recomputed").await;
    }
    assert_eq!(
        lab.sql("SELECT last_value::text FROM ends").await,
        "1",
        "the write of the refusals was rolled back"
    );
    lab.finish().await;
}

// The write of an acknowledgement ends nothing and takes no setting's lock, so a running change
// does not hold it up.
#[tokio::test]
async fn the_write_of_an_acknowledgement_does_not_wait_for_a_running_change() {
    let lab = Lab::new().await;
    let job = add_job(&lab.u.w, &lab.u.id, 1, b"x").await;
    let mut client = lab.connect().await;
    let id = command(&mut client).await.0;
    let held = lab.hold_exclusive().await;
    ack(&mut client, &id).await;
    let delivered = format!("SELECT (delivered_at IS NOT NULL)::text FROM jobs WHERE id = '{job}'");
    tokio::time::timeout(Duration::from_secs(10), async {
        while lab.sql(&delivered).await != "true" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the acknowledgement was written while the change held its lock");
    held.commit().await.unwrap();
    lab.finish().await;
}

// Two changes of one tenant take turns.
#[tokio::test]
async fn two_changes_of_one_tenant_take_turns() {
    let lab = Lab::of(Up::new().await).await;
    let held = lab.hold_exclusive().await;
    tokio::join!(lab.set(12), lab.set(24), async {
        wait_for_locks(&lab.u.w, EXCLUSIVE_LOCK, 2).await;
        held.commit().await.unwrap();
    });
    let audits = lab.audits().await;
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0]["previousMonths"], Value::Null);
    assert_eq!(audits[1]["previousMonths"], audits[0]["months"]);
    assert_eq!(
        audits[1]["months"],
        lab.sql("SELECT months::text FROM retention_settings")
            .await
            .parse::<u32>()
            .unwrap()
    );
    lab.finish().await;
}

// A change that fails part way, or cannot take its lock in time, writes nothing; an end
// that cannot take it in time fails and is tried again.
#[tokio::test]
async fn a_change_or_an_end_that_fails_leaves_nothing_half_done() {
    let lab = Lab::of(Up::new().await).await;
    let job = lab.ended_at("2030-01-01T00:00:00Z").await;
    exec(
        &lab.u,
        "ALTER TABLE audit_log ADD CONSTRAINT refused \
         CHECK (action <> 'retentionSettingChanged') NOT VALID"
            .to_owned(),
    )
    .await;
    let r = lab
        .put(Some(&lab.admin), KIND_PATH, r#"{"months":12}"#)
        .await;
    problem(&r, 503, None, "the audit row is refused");
    assert_eq!(
        lab.sql("SELECT count(*) FROM retention_settings").await,
        "0"
    );
    assert_eq!(lab.date(&job).await, "-");
    exec(
        &lab.u,
        "ALTER TABLE audit_log DROP CONSTRAINT refused".to_owned(),
    )
    .await;

    let open_job = add_job_with(&lab.u.w, &lab.u.id, 1, b"x", &lab.u.w.key.key_id(), -1).await;
    let held = lab.hold_exclusive().await;
    let (r, ended) = tokio::join!(
        lab.put(Some(&lab.admin), KIND_PATH, r#"{"months":12}"#),
        server::job_expiry::expire(&lab.u.w.pool)
    );
    problem(&r, 503, None, "the lock is held");
    ended.unwrap_err();
    lab.assert_open(&open_job, "the pass rolled back").await;
    held.commit().await.unwrap();
    assert_eq!(server::job_expiry::expire(&lab.u.w.pool).await.unwrap(), 1);
    assert_eq!(lab.date(&job).await, "-");
    lab.finish().await;
}
