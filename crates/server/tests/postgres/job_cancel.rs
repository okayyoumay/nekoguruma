//! `POST /api/v1/jobs/{jobId}/cancel` and the delivery of its `cancelCommand` over real TCP against
//! a throwaway PostgreSQL (design 5.3, 5.6, 6.8; ADR-568): jobs are created through the Web API,
//! and fake agents are WebSocket clients of a server whose delivery queue and cancel task run.
//!
//! The tests run on the current-thread runtime and wait in real time. A negative (a frame that
//! must not come) is asserted only after something positive that comes later in the same order has
//! been seen, or, for a command that nothing would follow, after a quiet period in which the passes
//! have been counted.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, host_header};
use serde_json::json;
use server::cancel_requests::Settings;
use shared_proto::ServerMessage;

use crate::agent_events::{frame_of, read_ack, send};
use crate::comm_log_uploads::{Who, alice, raw_get, who};
use crate::control::{Client, open, quiet_for, text, token};
use crate::job_queue::{LONG, PERIOD, ack, command, settings, until_row};
use crate::job_read::{OTHER_TENANT, allow, create, created_id, exec, headers, other_tenant, path};
use crate::redeem::json;
use crate::session::Up;

const VIN: &str = "1HGCM82633A004352";
/// A lease the tests that resend wait for.
const SHORT_MILLIS: u64 = 300;
const SHORT: Duration = Duration::from_millis(SHORT_MILLIS);

struct Rig {
    u: Up,
    passes: Arc<AtomicU64>,
}

impl Rig {
    /// A server whose cancel task passes every `period` and leaves a sent command for `lease`.
    async fn new(period: Duration, lease: Duration) -> Rig {
        let passes = Arc::new(AtomicU64::new(0));
        let cancels = Settings {
            period,
            lease,
            passes: Some(Arc::clone(&passes)),
        };
        Rig {
            u: Up::with_cancels(settings(LONG), cancels).await,
            passes,
        }
    }

    /// Passes only when woken, so that a command that comes was sent by a wake.
    async fn woken_only() -> Rig {
        Rig::new(LONG, LONG).await
    }

    async fn connect(&self) -> Client {
        open(self.u.s.addr, &token(&self.u).await).await
    }

    /// Waits for two passes that start after this call.
    async fn two_passes(&self) {
        let from = self.passes.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.passes.load(Ordering::Relaxed) < from + 2 {
            assert!(Instant::now() < deadline, "no pass ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A job of the agent, delivered to `client` and acknowledged.
    async fn delivered(&self, creator: &Who, client: &mut Client) -> String {
        let job = created_id(&create(&self.u, creator).await);
        let (command_id, _) = command(client).await;
        ack(client, &command_id).await;
        self.until_sql(
            &format!("SELECT (delivered_at IS NOT NULL)::text FROM jobs WHERE id = '{job}'"),
            "true",
        )
        .await;
        job
    }

    async fn until_sql(&self, query: &str, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let now = self.u.w.sql(query).await;
            if now == expected {
                return;
            }
            assert!(Instant::now() < deadline, "{query}: {now}, not {expected}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The cancel request of `job` to the server at `addr`, with the Origin and session given.
pub(crate) async fn post_cancel(
    addr: SocketAddr,
    job: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
) -> Reply {
    let mut raw = format!(
        "POST {}/cancel HTTP/1.1\r\n{}\r\nConnection: close\r\nContent-Length: 0\r\n",
        path(job),
        host_header(addr)
    );
    if let Some(origin) = origin {
        raw.push_str(&format!("Origin: {origin}\r\n"));
    }
    if let Some(cookie) = cookie {
        raw.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    raw.push_str("\r\n");
    exchange(addr, &raw).await
}

async fn cancel(u: &Up, who: &Who, job: &str) -> Reply {
    let origin = pinned_origin(u.s.addr.port());
    post_cancel(u.s.addr, job, Some(&who.cookie), Some(&origin)).await
}

/// Cancels `job`, which the server accepts, and answers the state shown.
async fn cancelled(u: &Up, who: &Who, job: &str) -> String {
    let r = cancel(u, who, job).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("location"), Some(path(job).as_str()));
    assert_eq!(json(&r)["jobId"], job);
    json(&r)["state"].as_str().expect("a state").to_owned()
}

async fn shown(u: &Up, who: &Who, job: &str) -> String {
    let r = exchange(u.s.addr, &raw_get(u.s.addr, &path(job), Some(&who.cookie))).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    json(&r)["state"].as_str().expect("a state").to_owned()
}

/// The job's state column, whether it has ended, and who asked for its cancel.
async fn job_row(u: &Up, job: &str) -> String {
    u.w.sql(&format!(
        "SELECT concat_ws('|', state, (finished_at IS NOT NULL)::text, \
             coalesce(cancel_requested_by::text, '')) FROM jobs WHERE id = '{job}'"
    ))
    .await
}

/// The cancel rows of `audit_log`, one line each.
async fn cancel_audits(u: &Up) -> String {
    u.w.sql(
        "SELECT coalesce(string_agg(concat_ws('|', tenant_id::text, operator_id::text, \
             agent_id::text, job_id::text, coalesce(vin, ''), action, confirmation_level, \
             detail::text), E'\\n' ORDER BY id), '') \
         FROM audit_log WHERE action = 'jobCancelRequested'",
    )
    .await
}

async fn audit_line(u: &Up, operator: &Who, job: &str, vin: &str, ended_by_server: bool) -> String {
    let tenant = u.w.sql("SELECT tenant_id::text FROM agents").await;
    format!(
        "{tenant}|{}|{}|{job}|{vin}|jobCancelRequested|notifyOnly|{{\"endedByServer\": {ended_by_server}}}",
        operator.id, u.id
    )
}

/// The job ID of the next frame, which is a `cancelCommand`.
async fn cancel_command(client: &mut Client) -> String {
    match ServerMessage::decode(&text(client).await).unwrap() {
        ServerMessage::CancelCommand { job_id } => job_id.0,
        other => panic!("a cancel command was due: {other:?}"),
    }
}

async fn report(client: &mut Client, seq: u64, job: &str, state: &str) {
    send(client, &frame_of(seq, job, state, "")).await;
    assert_eq!(read_ack(client).await, seq);
}

#[tokio::test]
async fn a_worker_on_the_agents_list_cancels_and_nobody_else_learns_of_the_job() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    let before = job_row(u, &job).await;
    let origin = pinned_origin(u.s.addr.port());

    let r = post_cancel(u.s.addr, &job, None, Some(&origin)).await;
    assert_eq!(r.status, 401, "{} {}", r.head, r.body);
    // The session layer's Origin rule covers the route.
    let r = post_cancel(
        u.s.addr,
        &job,
        Some(&creator.cookie),
        Some("http://evil.example"),
    )
    .await;
    assert_eq!(r.status, 403, "{} {}", r.head, r.body);

    // The 404 of a job the caller may not read: the same as for an ID no job has.
    let stranger = who(u, "bob", &["worker", "admin"]).await;
    let unknown = "00000000-0000-7000-8000-000000000000";
    for (who, id, what) in [
        (&stranger, job.as_str(), "not on the list"),
        (&creator, unknown, "unknown"),
        (&creator, "%FF", "not UTF-8"),
        (&creator, "not-a-job", "malformed"),
    ] {
        let r = cancel(u, who, id).await;
        assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.header("cache-control"), Some("no-store"), "{what}");
        assert_eq!(
            json(&r),
            json!({ "type": "about:blank", "title": "No such job", "status": 404 }),
            "{what}"
        );
        let other = cancel(u, who, unknown).await;
        assert_eq!(headers(&r), headers(&other), "{what}");
    }

    // Reading the job is not enough: the role is the creation's.
    let viewer = who(u, "viola", &["viewer"]).await;
    allow(u, &viewer).await;
    assert_eq!(shown(u, &viewer, &job).await, "received");
    let r = cancel(u, &viewer, &job).await;
    assert_eq!(r.status, 403, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(
        json(&r),
        json!({
            "type": "about:blank",
            "title": "Not permitted to cancel this job",
            "status": 403,
        })
    );
    // A role with a scope is not the unscoped role.
    exec(
        u,
        format!(
            "INSERT INTO operator_roles (tenant_id, operator_id, role, scope) \
             SELECT tenant_id, id, 'worker', '{{\"site\": 1}}' FROM operators WHERE id = '{}'",
            viewer.id
        ),
    )
    .await;
    assert_eq!(cancel(u, &viewer, &job).await.status, 403);
    assert_eq!(job_row(u, &job).await, before, "no refusal wrote");
    assert_eq!(cancel_audits(u).await, "");

    // Not the creator.
    let colleague = who(u, "carol", &["worker"]).await;
    allow(u, &colleague).await;
    assert_eq!(cancelled(u, &colleague, &job).await, "cancelled");
    assert_eq!(
        job_row(u, &job).await,
        format!("cancelled|true|{}", colleague.id)
    );
    assert_eq!(
        cancel_audits(u).await,
        audit_line(u, &colleague, &job, "", true).await
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_job_of_another_tenant_cannot_be_cancelled_by_an_operator_its_rows_name() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    other_tenant(u).await;
    exec(
        u,
        format!(
            "DELETE FROM audit_log WHERE job_id = '{job}'; \
             UPDATE jobs SET tenant_id = '{OTHER_TENANT}' WHERE id = '{job}'; \
             UPDATE agents SET tenant_id = '{OTHER_TENANT}' WHERE id = '{}'; \
             UPDATE agent_allowed_operators SET tenant_id = '{OTHER_TENANT}' \
             WHERE agent_id = '{}'",
            u.id, u.id
        ),
    )
    .await;
    let r = cancel(u, &creator, &job).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    assert_eq!(job_row(u, &job).await, "received|false|");
    rig.u.finish().await;
}

#[tokio::test]
async fn a_job_never_sent_is_ended_by_the_server_frees_its_vehicle_and_is_never_delivered() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    exec(
        u,
        format!(
            "UPDATE jobs SET vin = '{VIN}' WHERE id = '{job}'; \
             INSERT INTO vehicle_locks (tenant_id, vin, job_id, agent_id, expires_at) \
             SELECT tenant_id, vin, id, agent_id, now() + interval '1 hour' FROM jobs \
             WHERE id = '{job}'"
        ),
    )
    .await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelled");
    assert_eq!(
        u.w.sql("SELECT count(*)::text FROM vehicle_locks").await,
        "0"
    );
    assert_eq!(
        cancel_audits(u).await,
        audit_line(u, &creator, &job, VIN, true).await
    );
    // The job has ended: the next request is told so, and writes nothing.
    let r = cancel(u, &creator, &job).await;
    assert_eq!(r.status, 409, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(
        json(&r),
        json!({
            "type": "about:blank",
            "title": "The job has ended",
            "status": 409,
            "code": "JOB_FINISHED",
        })
    );
    assert_eq!(
        cancel_audits(u).await,
        audit_line(u, &creator, &job, VIN, true).await
    );

    // The connected agent is sent the next job and neither the cancelled one nor a cancel of it.
    let mut client = rig.connect().await;
    let next = crate::job_queue::add_job(&u.w, &u.id, 7200, b"next").await;
    let (_, bytes) = command(&mut client).await;
    assert_eq!(bytes, b"next");
    rig.two_passes().await;
    quiet_for(&mut client, 200).await;
    until_row(&u.w, &job, "cancelled|0|false|false|||true").await;
    assert_ne!(next, job);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancel_that_waits_for_a_delivery_pass_sees_that_the_job_was_sent() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    // What a delivery pass does under the row's lock: it marks the job it queued, then commits.
    let mut pass = u.w.pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now() WHERE id = $1::uuid",
    )
    .bind(&job)
    .execute(&mut *pass)
    .await
    .unwrap();
    let release = async {
        rig.until_sql(
            "SELECT (count(*) > 0)::text FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND datname = current_database()",
            "true",
        )
        .await;
        pass.commit().await.unwrap();
    };
    let (state, ()) = tokio::join!(cancelled(u, &creator, &job), release);
    assert_eq!(state, "cancelRequested");
    assert_eq!(
        job_row(u, &job).await,
        format!("received|false|{}", creator.id)
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_delivered_job_shows_cancel_requested_until_its_agents_report_ends_it() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;

    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(cancel_command(&mut client).await, job);
    assert_eq!(shown(u, &creator, &job).await, "cancelRequested");
    assert_eq!(
        job_row(u, &job).await,
        format!("received|false|{}", creator.id)
    );
    let line = audit_line(u, &creator, &job, "", false).await;
    assert_eq!(cancel_audits(u).await, line);

    // A repeat, by another operator too, is accepted and changes nothing.
    let colleague = who(u, "carol", &["worker"]).await;
    allow(u, &colleague).await;
    assert_eq!(cancelled(u, &colleague, &job).await, "cancelRequested");
    assert_eq!(cancel_audits(u).await, line);
    assert_eq!(
        job_row(u, &job).await,
        format!("received|false|{}", creator.id)
    );

    // A report of a state that is not an end is taken and does not take the request back.
    report(&mut client, 1, &job, "running").await;
    assert_eq!(
        job_row(u, &job).await,
        format!("running|false|{}", creator.id)
    );
    assert_eq!(shown(u, &creator, &job).await, "cancelRequested");

    report(&mut client, 2, &job, "cancelled").await;
    assert_eq!(shown(u, &creator, &job).await, "cancelled");
    assert_eq!(cancel(u, &creator, &job).await.status, 409);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_run_that_ends_as_it_would_anyway_keeps_its_own_end() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(cancel_command(&mut client).await, job);
    report(&mut client, 1, &job, "completed").await;
    assert_eq!(shown(u, &creator, &job).await, "completed");
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancel_is_sent_again_after_each_lease_until_the_job_ends() {
    let rig = Rig::new(PERIOD, SHORT).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    let first = Instant::now();
    for _ in 0..3 {
        assert_eq!(cancel_command(&mut client).await, job);
    }
    assert!(first.elapsed() >= SHORT, "not sent again before a lease");

    send(&mut client, &frame_of(1, &job, "cancelled", "")).await;
    // Commands already on their way come before the acknowledgement.
    loop {
        match ServerMessage::decode(&text(&mut client).await).unwrap() {
            ServerMessage::CancelCommand { .. } => {}
            ServerMessage::EventAck { seq } => break assert_eq!(seq, 1),
            other => panic!("unexpected: {other:?}"),
        }
    }
    rig.two_passes().await;
    // At most one command read its job before the end was committed.
    let _ = tokio::time::timeout(Duration::from_millis(50), text(&mut client)).await;
    // Two leases.
    quiet_for(&mut client, 2 * SHORT_MILLIS).await;
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancel_for_an_agent_that_is_away_is_sent_when_it_connects_and_on_each_new_connection() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !u.hub.connected().is_empty() {
        assert!(Instant::now() < deadline, "the server kept the connection");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");

    let mut client = rig.connect().await;
    assert_eq!(cancel_command(&mut client).await, job);
    // Once on a connection within the lease, and again on the next one.
    rig.two_passes().await;
    quiet_for(&mut client, 200).await;
    let mut successor = rig.connect().await;
    assert_eq!(cancel_command(&mut successor).await, job);
    rig.u.finish().await;
}

#[tokio::test]
async fn an_applied_reconcile_sends_the_cancel_again() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(cancel_command(&mut client).await, job);
    send(
        &mut client,
        &format!(r#"{{"type":"reconcile","heldJobs":["{job}"]}}"#),
    )
    .await;
    assert_eq!(cancel_command(&mut client).await, job);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_job_sent_and_not_acknowledged_is_not_sent_again_once_cancelled_and_still_expires() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = created_id(&create(u, &creator).await);
    command(&mut client).await;
    // The connection drops with the delivery unanswered: the queue releases its mark.
    drop(client);
    until_row(&u.w, &job, "received|1|false|false|||false").await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");

    let mut client = rig.connect().await;
    assert_eq!(cancel_command(&mut client).await, job);
    let _next = crate::job_queue::add_job(&u.w, &u.id, 7200, b"next").await;
    let (_, bytes) = command(&mut client).await;
    assert_eq!(bytes, b"next");

    exec(
        u,
        format!("UPDATE jobs SET start_deadline = now() - interval '1 second' WHERE id = '{job}'"),
    )
    .await;
    server::job_expiry::expire(&u.w.pool).await.unwrap();
    assert_eq!(shown(u, &creator, &job).await, "expired");
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancelled_job_is_given_no_on_site_approval_token() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    exec(
        u,
        format!("UPDATE jobs SET confirmation_level = 'onSiteApproval' WHERE id = '{job}'"),
    )
    .await;
    let token = || async {
        let raw = format!(
            "POST {}/on-site-approval-token HTTP/1.1\r\n{}\r\nOrigin: {}\r\nCookie: {}\r\n\
             Connection: close\r\nContent-Length: 0\r\n\r\n",
            path(&job),
            host_header(u.s.addr),
            pinned_origin(u.s.addr.port()),
            creator.cookie
        );
        exchange(u.s.addr, &raw).await
    };
    let before = token().await;
    assert_eq!(before.status, 200, "{} {}", before.head, before.body);
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    let after = token().await;
    assert_eq!(after.status, 409, "{} {}", after.head, after.body);
    assert_eq!(json(&after)["code"], "NOT_AWAITING_APPROVAL");
    rig.u.finish().await;
}
