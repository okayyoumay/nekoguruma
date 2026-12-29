//! `POST /api/v1/jobs/{jobId}/cancel` and the delivery of its `cancelCommand` over real TCP against
//! a throwaway PostgreSQL (design 5.3, 5.6, 6.8; ADR-568): jobs are created through the Web API,
//! and fake agents are WebSocket clients of a server whose delivery queue and cancel task run.
//!
//! The tests run on the current-thread runtime and wait in real time. A negative (a frame that
//! must not come) is asserted only after something positive that comes later in the same order has
//! been seen, or, for a command that nothing would follow, after a quiet period in which the passes
//! have been counted.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, host_header};
use serde_json::json;
use server::cancel_requests::{DUE_SQL, Settings};
use shared_proto::ServerMessage;

use crate::agent_events::{frame_of, read_ack, send};
use crate::comm_log_uploads::{Who, alice, raw_get, who};
use crate::control::{Client, open, quiet_for, revoke_row, second_agent, text, token};
use crate::job_queue::{
    LONG, PERIOD, ack, add_job, command, ended_line, job_ends, refuse_marks, settings,
    until_logged, until_row,
};
use crate::job_read::{OTHER_TENANT, allow, create, created_id, exec, headers, other_tenant, path};
use crate::redeem::{capture, json};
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
        Rig::with(period, lease, Settings::default().batch).await
    }

    /// [`Rig::new`] with a cancel task that sends at most `batch` jobs a pass.
    async fn with(period: Duration, lease: Duration, batch: i64) -> Rig {
        let passes = Arc::new(AtomicU64::new(0));
        let cancels = Settings {
            period,
            lease,
            batch,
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

    /// Waits until a pass that started after this call has finished: the first pass counted
    /// after the call may have started before it.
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
    let ends = [ended_line("cancelled", None, true)];
    assert_eq!(job_ends(&u.w, &job).await, ends);
    // The request's row comes before the end's.
    assert_eq!(
        u.w.sql(&format!(
            "SELECT string_agg(action, ',' ORDER BY id) FROM audit_log WHERE job_id = '{job}'"
        ))
        .await,
        "jobCreated,jobCancelRequested,jobEnded"
    );
    // The job ended as the request asked: a repeat is accepted and writes nothing.
    assert_eq!(cancelled(u, &creator, &job).await, "cancelled");
    assert_eq!(job_ends(&u.w, &job).await, ends);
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
    assert_eq!(cancelled(u, &creator, &job).await, "cancelled");
    assert_eq!(cancel_audits(u).await, line);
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
    // It did not end as the request asked: the repeat is told that the job has ended.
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
    // A command of a pass that read the job before its end was committed may still be queued.
    // Every pass that could have has finished, and the next job's frame goes behind anything
    // queued before it, so the stale commands all come before that frame.
    rig.two_passes().await;
    add_job(&u.w, &u.id, 7200, b"next").await;
    loop {
        match ServerMessage::decode(&text(&mut client).await).unwrap() {
            ServerMessage::CancelCommand { .. } => {}
            ServerMessage::JobCommand { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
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
async fn a_job_sent_and_not_acknowledged_is_ended_by_the_reconcile_that_does_not_name_it() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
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
    command(&mut client).await;
    // The connection drops with the delivery unanswered: the queue releases its mark.
    drop(client);
    until_row(&u.w, &job, "received|1|false|false|||false").await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");

    let mut client = rig.connect().await;
    assert_eq!(cancel_command(&mut client).await, job);
    // It is not put on the connection again: the next job is what comes.
    add_job(&u.w, &u.id, 7200, b"next").await;
    assert_eq!(command(&mut client).await.1, b"next");
    // Queueing that frame sent the cancel again behind it.
    assert_eq!(cancel_command(&mut client).await, job);

    send(&mut client, r#"{"type":"reconcile","heldJobs":[]}"#).await;
    until_row(&u.w, &job, "cancelled|1|false|false|||true").await;
    assert_eq!(
        u.w.sql("SELECT count(*)::text FROM vehicle_locks").await,
        "0"
    );
    assert_eq!(cancelled(u, &creator, &job).await, "cancelled");
    // Nothing more is said of it: the job added now is the next frame.
    add_job(&u.w, &u.id, 7300, b"after").await;
    assert_eq!(command(&mut client).await.1, b"after");
    rig.u.finish().await;
}

/// A job put on a connection by a mark with no frame on this side: its row as the delivery queue
/// leaves it, the mark at `marked_at` (an SQL expression).
async fn marked_job(u: &Up, order: i64, marked_at: &str) -> String {
    let job = add_job(&u.w, &u.id, order, b"sent").await;
    exec(
        u,
        format!(
            "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now(), \
                 delivery_marked_at = {marked_at} WHERE id = '{job}'"
        ),
    )
    .await;
    job
}

async fn ask_to_cancel(u: &Up, job: &str) {
    exec(
        u,
        format!(
            "UPDATE jobs SET cancel_requested_at = now(), cancel_requested_by = operator_id \
             WHERE id = '{job}'"
        ),
    )
    .await;
}

// ADR-569: a `reconcile` ends a sent and unacknowledged job only when an operator asked to cancel
// it, the agent does not name it and every mark of it came before the connection.
#[tokio::test]
async fn a_reconcile_ends_only_a_cancelled_job_that_an_earlier_connection_was_sent() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let ended = marked_job(u, 1, "now()").await;
    let listed = marked_job(u, 2, "now()").await;
    let not_cancelled = marked_job(u, 3, "now()").await;
    let unmarked = marked_job(u, 4, "NULL").await;
    // A mark after the connection began, as one made on this connection is.
    let later = marked_job(u, 5, "now() + interval '1 hour'").await;
    let delivered = marked_job(u, 6, "now()").await;
    let reported = marked_job(u, 7, "now()").await;
    exec(
        u,
        format!("UPDATE jobs SET delivered_at = now() WHERE id = '{delivered}'"),
    )
    .await;
    for job in [&ended, &listed, &unmarked, &later, &delivered, &reported] {
        ask_to_cancel(u, job).await;
    }

    let mut client = rig.connect().await;
    // The agent's own end of a job comes before its reconcile, and stays.
    report_among_cancels(&mut client, 1, &reported, "completed").await;
    send(
        &mut client,
        &format!(r#"{{"type":"reconcile","heldJobs":["{listed}"]}}"#),
    )
    .await;
    // The one statement ends every job it ends, so the ended row shows that all were judged.
    until_row(&u.w, &ended, "cancelled|1|true|false|||true").await;
    until_row(
        &u.w,
        &delivered,
        "needsOnSiteRecovery|1|true|true|notHeldByAgent||true",
    )
    .await;
    assert_eq!(shown_row(u, &reported).await, "completed|true");
    for job in [&listed, &not_cancelled, &unmarked, &later] {
        assert_eq!(shown_row(u, job).await, "received|false", "{job}");
    }
    rig.u.finish().await;
}

async fn shown_row(u: &Up, job: &str) -> String {
    u.w.sql(&format!(
        "SELECT concat_ws('|', state, (finished_at IS NOT NULL)::text) FROM jobs WHERE id = '{job}'"
    ))
    .await
}

/// [`report`] where cancel commands may come before the acknowledgement.
async fn report_among_cancels(client: &mut Client, seq: u64, job: &str, state: &str) {
    send(client, &frame_of(seq, job, state, "")).await;
    loop {
        match ServerMessage::decode(&text(client).await).unwrap() {
            ServerMessage::CancelCommand { .. } => {}
            ServerMessage::EventAck { seq: acked } => break assert_eq!(acked, seq),
            other => panic!("unexpected: {other:?}"),
        }
    }
}

// ADR-569: a mark with no frame on the connection (a commit of unknown outcome, or a lost one) is
// not proof that the job was never sent, so the cancel is recorded and the job still expires.
#[tokio::test]
async fn a_marked_job_is_not_ended_by_a_cancel_and_still_expires() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    exec(
        u,
        format!(
            "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now() WHERE id = '{job}'"
        ),
    )
    .await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    exec(
        u,
        format!("UPDATE jobs SET start_deadline = now() - interval '1 second' WHERE id = '{job}'"),
    )
    .await;
    server::job_expiry::expire(&u.w.pool).await.unwrap();
    assert_eq!(shown(u, &creator, &job).await, "expired");
    rig.u.finish().await;
}

// ADR-569: the pass whose commit fails has queued nothing, so the cancel ends the job.
#[tokio::test]
async fn a_cancel_ends_a_job_whose_delivery_pass_could_not_commit() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    refuse_marks(&u.w).await;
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
    let (log, _guard) = capture();
    let mut client = rig.connect().await;
    until_logged(&log, "could not mark deliveries").await;
    quiet_for(&mut client, 200).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelled");
    until_row(&u.w, &job, "cancelled|0|false|false|||true").await;
    assert_eq!(
        cancel_audits(u).await,
        audit_line(u, &creator, &job, VIN, true).await
    );
    assert_eq!(
        u.w.sql("SELECT count(*)::text FROM vehicle_locks").await,
        "0"
    );
    u.w.pg
        .execute("DROP TRIGGER test_marks_refused ON jobs")
        .await;
    // The next job is what comes, not the ended one.
    add_job(&u.w, &u.id, 7200, b"next").await;
    assert_eq!(command(&mut client).await.1, b"next");
    rig.u.finish().await;
}

// ADR-569: queueing a job's frame sends the agent's cancel requests again, behind it.
#[tokio::test]
async fn a_queued_job_frame_sends_the_agents_cancels_again_behind_it() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(cancel_command(&mut client).await, job);
    add_job(&u.w, &u.id, 7200, b"next").await;
    assert_eq!(command(&mut client).await.1, b"next");
    assert_eq!(cancel_command(&mut client).await, job);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_reopened_job_loses_its_cancel_request_and_can_be_cancelled_anew() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let mut client = rig.connect().await;
    let job = rig.delivered(&creator, &mut client).await;
    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(cancel_command(&mut client).await, job);
    report(&mut client, 1, &job, "needsOnSiteRecovery").await;

    report(&mut client, 2, &job, "running").await;
    assert_eq!(job_row(u, &job).await, "running|false|");
    assert_eq!(shown(u, &creator, &job).await, "running");
    // The recovery run is not cancelled: an applied reconcile sends nothing of it.
    send(
        &mut client,
        &format!(r#"{{"type":"reconcile","heldJobs":["{job}"]}}"#),
    )
    .await;
    add_job(&u.w, &u.id, 7200, b"next").await;
    assert_eq!(command(&mut client).await.1, b"next");

    assert_eq!(cancelled(u, &creator, &job).await, "cancelRequested");
    assert_eq!(
        u.w.sql("SELECT count(*)::text FROM audit_log WHERE action = 'jobCancelRequested'")
            .await,
        "2"
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_worker_cancels_an_actuator_test_and_a_revoked_agents_job() {
    let rig = Rig::new(PERIOD, LONG).await;
    let u = &rig.u;
    let creator = alice(u).await;
    let test = created_id(&create(u, &creator).await);
    exec(
        u,
        format!("UPDATE jobs SET kind = 'actuatorTest' WHERE id = '{test}'"),
    )
    .await;

    let mut client = rig.connect().await;
    let (test_command, _) = command(&mut client).await;
    ack(&mut client, &test_command).await;
    let delivered = add_job(&u.w, &u.id, 1, b"delivered").await;
    let (command_id, _) = command(&mut client).await;
    ack(&mut client, &command_id).await;
    rig.until_sql(
        &format!("SELECT (delivered_at IS NOT NULL)::text FROM jobs WHERE id = '{delivered}'"),
        "true",
    )
    .await;
    revoke_row(u, &u.id).await;
    let unsent = add_job(&u.w, &u.id, 7200, b"unsent").await;
    let worker = who(u, "carol", &["worker"]).await;
    allow(u, &worker).await;

    // A revoked agent's job that was never sent ends at once.
    assert_eq!(cancelled(u, &worker, &unsent).await, "cancelled");
    // One it may hold is recorded, and nothing is sent to the revoked agent; an actuator test
    // needs no `actuatorTester` to be cancelled.
    assert_eq!(cancelled(u, &worker, &delivered).await, "cancelRequested");
    assert_eq!(cancelled(u, &worker, &test).await, "cancelRequested");
    rig.two_passes().await;
    quiet_for(&mut client, 200).await;
    rig.u.finish().await;
}

#[tokio::test]
async fn two_requests_at_once_record_one_cancel() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let creator = alice(u).await;
    let job = created_id(&create(u, &creator).await);
    let colleague = who(u, "carol", &["worker"]).await;
    allow(u, &colleague).await;
    let mut held = u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE id = $1::uuid FOR UPDATE")
        .bind(&job)
        .execute(&mut *held)
        .await
        .unwrap();
    let release = async {
        rig.until_sql(
            "SELECT count(*)::text FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND datname = current_database()",
            "2",
        )
        .await;
        held.commit().await.unwrap();
    };
    let (first, second, ()) = tokio::join!(
        cancelled(u, &creator, &job),
        cancelled(u, &colleague, &job),
        release
    );
    assert_eq!(
        (first.as_str(), second.as_str()),
        ("cancelled", "cancelled")
    );
    assert_eq!(
        u.w.sql("SELECT count(*)::text FROM audit_log WHERE action = 'jobCancelRequested'")
            .await,
        "1"
    );
    rig.u.finish().await;
}

// What one pass of the cancel task reads: each agent's oldest requests, and the oldest of every
// agent before any agent's second.
#[tokio::test]
async fn a_pass_reads_each_agents_oldest_requests_the_first_of_every_agent_first() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let (other, _) = second_agent(u).await;
    let mut jobs = Vec::new();
    for (agent, age) in [(&u.id, 40), (&u.id, 30), (&u.id, 20), (&other, 10)] {
        let job = add_job(&u.w, agent, 1, b"a").await;
        ask_to_cancel(u, &job).await;
        exec(
            u,
            format!(
                "UPDATE jobs SET cancel_requested_at = now() - interval '{age} seconds' \
                 WHERE id = '{job}'"
            ),
        )
        .await;
        jobs.push(job);
    }
    let due = |per_agent: i64, in_all: i64, sent: &[(usize, i64)]| {
        let (sent, sent_in): (Vec<String>, Vec<i64>) = sent
            .iter()
            .map(|(n, pass)| (jobs[*n].clone(), *pass))
            .unzip();
        sqlx::query_as::<_, (String, String)>(DUE_SQL)
            .bind(vec![u.id.clone(), other.clone()])
            .bind(Vec::<String>::new())
            .bind(per_agent)
            .bind(in_all)
            .bind(sent)
            .bind(sent_in)
    };
    let ids =
        |rows: Vec<(String, String)>| rows.into_iter().map(|(job, _)| job).collect::<Vec<_>>();
    let read = ids(due(2, 10, &[]).fetch_all(&u.w.pool).await.unwrap());
    assert_eq!(read, [&jobs[0], &jobs[3], &jobs[1]].map(Clone::clone));
    let read = ids(due(3, 2, &[]).fetch_all(&u.w.pool).await.unwrap());
    assert_eq!(read, [&jobs[0], &jobs[3]].map(Clone::clone));
    // A job never sent goes before any that was, among an agent's own jobs too, and of those
    // sent the longest-unsent goes first.
    let sent = [(0, 2), (1, 1), (3, 1)];
    let read = ids(due(1, 10, &sent).fetch_all(&u.w.pool).await.unwrap());
    assert_eq!(read, [&jobs[2], &jobs[3]].map(Clone::clone));
    let read = ids(due(3, 10, &sent).fetch_all(&u.w.pool).await.unwrap());
    assert_eq!(read, [2, 3, 1, 0].map(|n: usize| jobs[n].clone()));
    rig.u.finish().await;
}

// ADR-568 item 3: with more open cancels than a pass sends, and every sent one due again at the
// next pass, the ones not yet sent still go, and then every one goes again.
#[tokio::test]
async fn more_open_cancels_than_one_pass_sends_are_all_sent_and_sent_again() {
    let rig = Rig::with(PERIOD, Duration::ZERO, 2).await;
    let u = &rig.u;
    let mut jobs = HashSet::new();
    for order in 1..=5 {
        let job = marked_job(u, order, "now()").await;
        ask_to_cancel(u, &job).await;
        jobs.insert(job);
    }
    let mut client = rig.connect().await;
    // Five jobs, two a pass: the first three passes send every job, and so do the next three.
    for round in ["first", "again"] {
        let mut got = HashSet::new();
        for _ in 0..6 {
            got.insert(cancel_command(&mut client).await);
        }
        assert_eq!(got, jobs, "{round}");
    }
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancel_request_has_both_a_time_and_an_operator() {
    let rig = Rig::woken_only().await;
    let u = &rig.u;
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    for half in [
        "cancel_requested_at = now()",
        "cancel_requested_by = operator_id",
    ] {
        let refused = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET {half} WHERE id = '{job}'"
        )))
        .execute(&u.w.pool)
        .await
        .expect_err(half);
        assert_eq!(
            refused.as_database_error().and_then(|e| e.constraint()),
            Some("jobs_cancel_request_check"),
            "{half}: {refused}"
        );
    }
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
        let body = r#"{"decision":"approve"}"#;
        let raw = format!(
            "POST {}/on-site-approval-token HTTP/1.1\r\n{}\r\nOrigin: {}\r\nCookie: {}\r\n\
             Content-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n\
             {body}",
            path(&job),
            host_header(u.s.addr),
            pinned_origin(u.s.addr.port()),
            creator.cookie,
            body.len(),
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
