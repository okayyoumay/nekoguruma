//! The grace period the server puts before the delivery of a `gracePeriod` job, over real TCP
//! against a throwaway PostgreSQL (design 6.3; ADR-603): jobs are created through the Web API and
//! a fake agent is a WebSocket client of a server whose delivery queue runs.
//!
//! No test sleeps through the product's period. A test that needs its end moves the job's
//! `deliver_after` into the past, or shortens the period in `confirmation_defaults`. That a held
//! job is not delivered is judged by a job created after it arriving first and by passes counted
//! after that.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, post_job};
use serde_json::{Value, json};
use server::Server;
use server::config::Http;
use server::job_queue::Settings;

use crate::comm_log_uploads::{Who, alice};
use crate::control::{Client, open, quiet_for, token};
use crate::job_cancel::post_cancel;
use crate::job_queue::{LONG, ack, command, ended_line, job_ends, row, settings, until_row};
use crate::job_read::{created_id, exec, read};
use crate::jobs::{DIGEST_A, hold_named};
use crate::redeem::json;
use crate::serving::Running;
use crate::session::Up;

const VIN: &str = "1HGCM82633A004352";

/// A server with its delivery queue on, the pass count and alice.
struct Rig {
    u: Up,
    passes: Arc<AtomicU64>,
    alice: Who,
}

fn counted(passes: &Arc<AtomicU64>) -> Settings {
    Settings {
        passes: Some(Arc::clone(passes)),
        ..settings(LONG)
    }
}

impl Rig {
    async fn new() -> Rig {
        let passes = Arc::new(AtomicU64::new(0));
        let u = Up::with_queue(2, Some(counted(&passes))).await;
        hold_named(&u.w.pool, &u.id).await;
        let alice = alice(&u).await;
        Rig { u, passes, alice }
    }

    async fn connect(&self) -> Client {
        open(self.u.s.addr, &token(&self.u).await).await
    }

    /// Sends a creation of a job of `kind` under `key`, with `extra` added to the body.
    async fn post(&self, kind: &str, key: &str, extra: Value) -> Reply {
        let mut body = json!({
            "kind": kind,
            "agentId": self.u.id,
            "vciId": "vci-1",
            "irDigests": [DIGEST_A],
        });
        for (name, value) in extra.as_object().expect("an object") {
            body[name] = value.clone();
        }
        post_job(self.u.s.addr, &self.alice.cookie, key, &body.to_string()).await
    }

    /// The ID of a new job of `kind`.
    async fn create(&self, kind: &str, key: &str) -> String {
        let r = self.post(kind, key, json!({})).await;
        assert_eq!(r.status, 202, "{} {}", r.head, r.body);
        created_id(&r)
    }

    /// The time `secs` seconds from now on the database's clock, in whole seconds, rounded down.
    async fn deadline(&self, secs: u32) -> String {
        self.u
            .w
            .sql(&format!(
                "SELECT to_char((now() + interval '{secs} seconds') AT TIME ZONE 'UTC', \
                     'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
            ))
            .await
    }

    async fn two_passes(&self) {
        let from = self.passes.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.passes.load(Ordering::Relaxed) < from + 2 {
            assert!(Instant::now() < deadline, "no pass ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The next job command, acknowledged; the ID of the job whose instruction it carries.
    async fn take(&self, client: &mut Client) -> String {
        let (command_id, bytes) = command(client).await;
        ack(client, &command_id).await;
        sqlx::query_scalar("SELECT id::text FROM jobs WHERE signed_job = $1")
            .bind(&bytes)
            .fetch_one(&self.u.w.pool)
            .await
            .expect("the frame carries a stored instruction")
    }

    /// Asserts that `held` was not put on a connection by passes that ran.
    async fn assert_held(&self, client: &mut Client, held: &str) {
        self.two_passes().await;
        quiet_for(client, 200).await;
        assert_eq!(row(&self.u.w, held).await, "received|0|false|false|||false");
    }
}

#[tokio::test]
async fn a_write_is_held_while_an_acquisition_created_after_it_goes_and_is_sent_after_the_period() {
    let rig = Rig::new().await;
    let held = rig.create("writeSettings", "write").await;
    let acquisition = rig.create("acquire", "acquire").await;
    // The period is 60 seconds from the creation, and an acquisition has none.
    assert_eq!(
        rig.u
            .w
            .sql(&format!(
                "SELECT (deliver_after >= created_at + interval '60 seconds' \
                     AND deliver_after < created_at + interval '70 seconds')::text \
                 FROM jobs WHERE id = '{held}'"
            ))
            .await,
        "true"
    );
    assert_eq!(
        rig.u
            .w
            .sql(&format!(
                "SELECT (deliver_after IS NULL)::text FROM jobs WHERE id = '{acquisition}'"
            ))
            .await,
        "true"
    );
    let shown = read(&rig.u, &rig.alice, &held).await;
    assert_eq!(shown["state"], "received");
    let ends = rig
        .u
        .w
        .sql(&format!(
            "SELECT to_char(deliver_after AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
             FROM jobs WHERE id = '{held}'"
        ))
        .await;
    assert_eq!(shown["graceEndsAt"], ends.as_str());
    let other = read(&rig.u, &rig.alice, &acquisition).await;
    assert!(other.get("graceEndsAt").is_none(), "{other}");

    let mut client = rig.connect().await;
    assert_eq!(rig.take(&mut client).await, acquisition);
    rig.assert_held(&mut client, &held).await;

    rig.u.w.pg.end_grace_period(&held).await;
    assert_eq!(rig.take(&mut client).await, held);
    until_row(&rig.u.w, &held, "received|1|true|true|||false").await;
    // The time stays on the job after it has passed.
    let shown = read(&rig.u, &rig.alice, &held).await;
    assert!(shown["graceEndsAt"].is_string(), "{shown}");
    rig.u.finish().await;
}

#[tokio::test]
async fn a_held_job_is_sent_once_its_period_has_passed_and_not_before() {
    let rig = Rig::new().await;
    exec(
        &rig.u,
        "UPDATE confirmation_defaults SET grace_seconds = 2 WHERE kind = 'writeSettings'".into(),
    )
    .await;
    let mut client = rig.connect().await;
    let held = rig.create("writeSettings", "write").await;
    assert_eq!(rig.take(&mut client).await, held);
    assert_eq!(
        rig.u
            .w
            .sql(&format!(
                "SELECT (delivery_marked_at >= deliver_after)::text FROM jobs WHERE id = '{held}'"
            ))
            .await,
        "true"
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_cancel_during_the_period_ends_the_job_undelivered() {
    let rig = Rig::new().await;
    let r = rig
        .post("writeSettings", "write", json!({ "vin": VIN }))
        .await;
    let held = created_id(&r);
    let mut client = rig.connect().await;

    let origin = pinned_origin(rig.u.s.addr.port());
    let cancel = post_cancel(rig.u.s.addr, &held, Some(&rig.alice.cookie), Some(&origin)).await;
    assert_eq!(cancel.status, 202, "{} {}", cancel.head, cancel.body);
    assert_eq!(json(&cancel)["state"], "cancelled");

    // Even past the period, a job created later is the next frame and the cancelled one is not.
    rig.u.w.pg.end_grace_period(&held).await;
    let next = rig.create("acquire", "acquire").await;
    assert_eq!(rig.take(&mut client).await, next);
    rig.two_passes().await;
    quiet_for(&mut client, 200).await;
    until_row(&rig.u.w, &held, "cancelled|0|false|false|||true").await;
    assert_eq!(
        rig.u
            .w
            .sql(&format!(
                "SELECT string_agg(action, ',' ORDER BY id) FROM audit_log WHERE job_id = '{held}'"
            ))
            .await,
        "jobCreated,jobCancelRequested,jobEnded"
    );
    assert_eq!(
        job_ends(&rig.u.w, &held).await,
        [ended_line("cancelled", None, true).replace("notifyOnly", "gracePeriod")]
    );
    assert_eq!(
        rig.u
            .w
            .sql("SELECT count(*)::text FROM vehicle_locks")
            .await,
        "0"
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_hold_is_kept_over_a_restart_of_the_server() {
    let mut rig = Rig::new().await;
    let held = rig.create("writeSettings", "write").await;
    let http = Http {
        port: 0,
        shutdown_grace_secs: 2,
    };
    let server = Server::bind_with_store(
        &http,
        rig.u.w.pg.pool_connected().await,
        Arc::clone(&rig.u.w.key),
        Default::default(),
    )
    .await
    .unwrap()
    .with_job_queue(counted(&rig.passes));
    let old = std::mem::replace(&mut rig.u.s, Running::spawn(server));
    old.finish().await;

    let mut client = rig.connect().await;
    let after = crate::job_queue::add_job(&rig.u.w, &rig.u.id, 7200, b"after").await;
    assert_eq!(rig.take(&mut client).await, after);
    rig.assert_held(&mut client, &held).await;
    rig.u.w.pg.end_grace_period(&held).await;
    assert_eq!(rig.take(&mut client).await, held);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_start_deadline_inside_the_period_is_refused_and_leaves_nothing() {
    let rig = Rig::new().await;
    // A long period, so that a deadline inside it is well within the deadline's own bounds.
    exec(
        &rig.u,
        "UPDATE confirmation_defaults SET grace_seconds = 600 WHERE kind = 'writeSettings'".into(),
    )
    .await;
    let inside = json!({ "vin": VIN, "startDeadline": rig.deadline(300).await });
    let r = rig.post("writeSettings", "write", inside).await;
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    assert_eq!(json(&r)["code"], "START_DEADLINE_WITHIN_GRACE");
    assert_eq!(
        rig.u
            .w
            .sql(
                "SELECT (SELECT count(*) FROM jobs) || '|' || \
                     (SELECT count(*) FROM audit_log WHERE action LIKE 'job%') || '|' || \
                     (SELECT count(*) FROM vehicle_locks)"
            )
            .await,
        "0|0|0"
    );
    // The key is still free: another request under it creates a job.
    let outside = json!({ "vin": VIN, "startDeadline": rig.deadline(900).await });
    let r = rig.post("writeSettings", "write", outside).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    // An acquisition has no period, so the same short deadline is accepted for it.
    let short = json!({ "startDeadline": rig.deadline(300).await });
    let r = rig.post("acquire", "acquire", short).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    assert_eq!(
        rig.u.w.sql("SELECT count(*)::text FROM jobs").await,
        "2",
        "only the two accepted requests are stored"
    );
    rig.u.finish().await;
}

#[tokio::test]
async fn a_start_deadline_needs_the_delivery_margin_after_the_period() {
    let rig = Rig::new().await;
    // The least deadline a request may name, 60 seconds, ends with the default period.
    let least = json!({ "startDeadline": rig.deadline(65).await });
    let r = rig.post("writeSettings", "least", least).await;
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    assert_eq!(json(&r)["code"], "START_DEADLINE_WITHIN_GRACE");

    exec(
        &rig.u,
        "UPDATE confirmation_defaults SET grace_seconds = 600 WHERE kind = 'writeSettings'".into(),
    )
    .await;
    // After the end of the period, but by less than the margin of 10 seconds.
    let under = json!({ "startDeadline": rig.deadline(609).await });
    let r = rig.post("writeSettings", "under", under).await;
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    assert_eq!(json(&r)["code"], "START_DEADLINE_WITHIN_GRACE");
    let over = json!({ "startDeadline": rig.deadline(620).await });
    let r = rig.post("writeSettings", "over", over).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_caller_without_permission_is_not_told_that_the_deadline_is_within_the_period() {
    let rig = Rig::new().await;
    let body = json!({ "startDeadline": rig.deadline(65).await });
    let r = rig.post("writeSettings", "write", body.clone()).await;
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    exec(&rig.u, "DELETE FROM agent_allowed_operators".into()).await;
    let r = rig.post("writeSettings", "write", body).await;
    assert_eq!(r.status, 403, "{} {}", r.head, r.body);
    rig.u.finish().await;
}

#[tokio::test]
async fn a_replayed_creation_shows_the_same_end_of_the_period() {
    let rig = Rig::new().await;
    let first = rig.post("writeSettings", "write", json!({})).await;
    assert_eq!(first.status, 202, "{} {}", first.head, first.body);
    let again = rig.post("writeSettings", "write", json!({})).await;
    assert_eq!(again.status, 202, "{} {}", again.head, again.body);
    assert!(json(&first)["graceEndsAt"].is_string(), "{}", first.body);
    assert_eq!(json(&again)["graceEndsAt"], json(&first)["graceEndsAt"]);
    rig.u.finish().await;
}
