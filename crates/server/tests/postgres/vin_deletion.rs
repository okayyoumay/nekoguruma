//! VIN deletion requests (design 4.3, 15.2, ADR-604) over real TCP against a throwaway
//! PostgreSQL: the two routes, and the passes ([`server::vin_deletion::delete_requested`]) run by
//! hand at the moment a test chooses, or by the task.

use std::time::Duration;

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, post_job};
use serde_json::{Value, json};
use server::storage::{MultipartStore, ObjectKey, StoreError};
use server::uploads::PART_BYTES;
use server::vin_deletion::{Report, delete_requested, lock_for_creation, lock_for_request};
use shared_proto::ServerMessage;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::agent_events::{decision, frame_of, own_job, read_ack, say, send};
use crate::comm_log_uploads::{
    self, alice, digest_of, lock_watch, raw_get, scope, spawn_post, wait_for_lock,
};
use crate::control::{Client, open, text, token};
use crate::dataset_retention::{server_with, task, until_at_least};
use crate::datasets::good;
use crate::documents::{Operator, operator_at};
use crate::job_queue::{LONG, settings};
use crate::job_read::{OTHER_TENANT, created_id, exec, other_tenant, path};
use crate::job_result::{get as web_get, reader, upload};
use crate::jobs::{DIGEST_A, hold_named};
use crate::redeem::{capture, json};
use crate::retention_settings::{admin_of, request};
use crate::session::Up;
use crate::uploads::{Fx, With, decl, problem, sha_of};

const PATH: &str = "/api/v1/vin-deletions";
const VIN: &str = "1HGCM82633A004352";
const OTHER_VIN: &str = "2HGCM82633A004352";

const NOTHING: Report = Report {
    jobs: 0,
    completed: 0,
    failures: 0,
    swept: 0,
    sweep_failures: 0,
};

/// A `POST` of `body` by `who`.
async fn post(u: &Up, who: Option<&Operator>, body: &str) -> Reply {
    let origin = pinned_origin(u.s.addr.port());
    let raw = request(
        u.s.addr,
        "POST",
        PATH,
        who,
        Some(&origin),
        Some("application/json"),
        body,
    );
    exchange(u.s.addr, &raw).await
}

/// The document of the request that `who` makes for `vin`.
async fn ask(u: &Up, who: &Operator, vin: &str) -> Value {
    let r = post(u, Some(who), &json!({ "vin": vin }).to_string()).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(!r.body.contains(vin), "{}", r.body);
    json(&r)
}

async fn get(u: &Up, who: Option<&Operator>, id: &str) -> Reply {
    let cookie = who.map(|who| who.cookie.as_str());
    let raw = raw_get(u.s.addr, &format!("{PATH}/{id}"), cookie);
    exchange(u.s.addr, &raw).await
}

/// The document of the request `id`, which holds no VIN.
async fn status(u: &Up, who: &Operator, id: &str) -> Value {
    let r = get(u, Some(who), id).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(!r.body.contains(VIN), "{}", r.body);
    json(&r)
}

fn id_of(document: &Value) -> String {
    document["id"].as_str().expect("an ID").to_owned()
}

async fn tenant_of(u: &Up) -> String {
    u.w.sql(&format!(
        "SELECT tenant_id::text FROM agents WHERE id = '{}'",
        u.id
    ))
    .await
}

struct Lab {
    u: Up,
    admin: Operator,
    tenant: String,
}

impl Lab {
    async fn new() -> Lab {
        let u = Up::with_queue(2, Some(settings(LONG))).await;
        let tenant = tenant_of(&u).await;
        let admin = admin_of(&u, &tenant, "ada").await;
        Lab { u, admin, tenant }
    }

    async fn sql(&self, query: &str) -> String {
        self.u.w.sql(query).await
    }

    async fn exec(&self, query: String) {
        exec(&self.u, query).await;
    }

    /// An open job of the lab's agent that names `vin` and no delivery touches.
    async fn open_job(&self, vin: &str) -> String {
        let job = own_job(&self.u, &self.u.id, true).await;
        self.exec(format!(
            "UPDATE jobs SET vin = '{vin}', request_hash = sha256('x'), \
                 failure_detail = 'cable' WHERE id = '{job}'"
        ))
        .await;
        job
    }

    /// [`Lab::open_job`], failed.
    async fn ended_job(&self, vin: &str) -> String {
        let job = self.open_job(vin).await;
        self.end(&job).await;
        job
    }

    async fn end(&self, job: &str) {
        self.exec(format!(
            "UPDATE jobs SET state = 'failed', finished_at = now() WHERE id = '{job}'"
        ))
        .await;
    }

    async fn lock(&self, vin: &str, job: &str) {
        self.exec(format!(
            "INSERT INTO vehicle_locks (tenant_id, vin, job_id, agent_id, expires_at) \
             SELECT tenant_id, '{vin}', id, agent_id, now() + interval '1 day' FROM jobs \
             WHERE id = '{job}' \
             ON CONFLICT (tenant_id, vin) DO UPDATE SET job_id = EXCLUDED.job_id"
        ))
        .await;
    }

    /// The job whose lock `vin` has, or `-`.
    async fn holder(&self, vin: &str) -> String {
        self.sql(&format!(
            "SELECT coalesce((SELECT job_id::text FROM vehicle_locks WHERE vin = '{vin}'), '-')"
        ))
        .await
    }

    /// `vin|failure detail|redacted` of the job.
    async fn job_line(&self, job: &str) -> String {
        self.sql(&format!(
            "SELECT concat_ws('|', coalesce(vin, '-'), coalesce(failure_detail, '-'), \
                 (vin_redacted_at IS NOT NULL)::text) FROM jobs WHERE id = '{job}'"
        ))
        .await
    }

    async fn pass(&self) -> Report {
        delete_requested(&self.u.w.pool, None, 10).await.unwrap()
    }

    async fn state(&self, id: &str) -> String {
        status(&self.u, &self.admin, id).await["state"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn finish(self) {
        self.u.finish().await;
    }
}

const REDACTED: &str = "-|-|true";
const KEPT: &str = "1HGCM82633A004352|cable|false";
/// [`KEPT`] of a job an agent has reported on, which clears its failure columns.
const REPORTED: &str = "1HGCM82633A004352|-|false";

/// The keys of the job's stored objects.
async fn keys_of(fx: &Fx, job: &str) -> Vec<ObjectKey> {
    fx.sql(&format!(
        "SELECT coalesce(string_agg(storage_key, ','), '') FROM job_objects WHERE job_id = '{job}'"
    ))
    .await
    .split(',')
    .filter(|key| !key.is_empty())
    .map(|key| ObjectKey::parse(key).unwrap())
    .collect()
}

// Everything held of the vehicle's jobs goes and every copy of the VIN is redacted; the audit
// rows stay; another vehicle and another tenant are untouched; the agent's cursor does not move
// and a repeat of a deleted event is acknowledged with it.
#[tokio::test]
async fn a_deletion_removes_what_is_held_of_the_vehicle_and_redacts_the_vin() {
    let mut lab = crate::datasets::Lab::new().await;
    let tenant = tenant_of(&lab.fx.u).await;
    let admin = admin_of(&lab.fx.u, &tenant, "ada").await;
    let rita = reader(&lab.fx).await;
    let gone = lab.job().await;
    let other_vehicle = lab.job().await;
    for (job, vin) in [(&gone, VIN), (&other_vehicle, OTHER_VIN)] {
        lab.set(
            job,
            &format!("vin = '{vin}', request_hash = sha256('x'), failure_detail = 'cable'"),
        )
        .await;
        upload(&lab.fx, job, "result", &good()).await;
        lab.report(job, "completed").await;
        lab.fx
            .comm_log_request(job, 1, &lab.fx.u.id, "accepted")
            .await;
        upload(&lab.fx, job, "commLog", b"log").await;
    }
    let dataset = lab.dataset(&gone).await;
    other_tenant(&lab.fx.u).await;
    exec(
        &lab.fx.u,
        format!(
            "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             SELECT tenant_id, 't', 1, '{{}}', 'd', id FROM operators \
             WHERE tenant_id = '{tenant}' LIMIT 1; \
             INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                 template_version, created_by) \
             SELECT tenant_id, gen_random_uuid(), '{dataset}', id, version, created_by \
             FROM record_templates WHERE tenant_id = '{tenant}'; \
             INSERT INTO job_checkpoints (tenant_id, job_id, section, vin, interruptible) \
             VALUES ('{tenant}', '{gone}', 1, '{VIN}', 'yes'); \
             INSERT INTO vehicle_locks (tenant_id, vin, job_id, agent_id, expires_at) \
             VALUES ('{tenant}', '{VIN}', '{gone}', '{agent}', now() + interval '1 day'); \
             INSERT INTO audit_log (tenant_id, vin, action) \
             VALUES ('{tenant}', '{VIN}', 'jobless'), ('{OTHER_TENANT}', '{VIN}', 'jobless'); \
             INSERT INTO datasets (tenant_id, id, kind, vin, captured_at) \
             VALUES ('{tenant}', gen_random_uuid(), 'snapshot', '{VIN}', now()), \
                 ('{OTHER_TENANT}', gen_random_uuid(), 'snapshot', '{VIN}', now()); \
             INSERT INTO jobs SELECT n.* FROM jobs t, LATERAL jsonb_populate_record(NULL::jobs, \
                 to_jsonb(t) || jsonb_build_object('tenant_id', '{OTHER_TENANT}', \
                     'dataset_id', NULL)) n \
             WHERE t.id = '{gone}'",
            agent = lab.fx.u.id
        ),
    )
    .await;
    let others = format!(
        "SELECT concat_ws('#', \
             (SELECT string_agg(to_jsonb(j)::text, ',' ORDER BY j.tenant_id, j.id) FROM jobs j \
              WHERE j.id <> '{gone}' OR j.tenant_id <> '{tenant}'), \
             (SELECT string_agg(to_jsonb(d)::text, ',' ORDER BY d.id) FROM datasets d \
              WHERE d.tenant_id <> '{tenant}' OR d.job_id = '{other_vehicle}'), \
             (SELECT string_agg(a::text, ',' ORDER BY a.id) FROM audit_log a \
              WHERE a.tenant_id <> '{tenant}' OR a.job_id = '{other_vehicle}'))"
    );
    let before = lab.fx.sql(&others).await;
    let actions = format!(
        "SELECT string_agg(action, ',' ORDER BY id) FROM audit_log \
         WHERE tenant_id = '{tenant}' AND (job_id = '{gone}' OR action = 'jobless')"
    );
    let audit_before = lab.fx.sql(&actions).await;
    assert!(audit_before.contains("jobEnded"), "{audit_before}");
    let keys = keys_of(&lab.fx, &gone).await;
    let other_keys = keys_of(&lab.fx, &other_vehicle).await;
    assert_eq!((keys.len(), other_keys.len()), (2, 2));
    let cursor = "SELECT last_seq::text FROM agent_event_cursor";
    assert_eq!(lab.fx.sql(cursor).await, "2");

    let made = ask(&lab.fx.u, &admin, VIN).await;
    assert_eq!(made["state"], "pending");
    let id = id_of(&made);
    let done = delete_requested(&lab.fx.u.w.pool, Some(&*lab.fx.wrap), 10)
        .await
        .unwrap();
    assert_eq!(
        done,
        Report {
            jobs: 1,
            completed: 1,
            swept: 2,
            ..NOTHING
        }
    );

    for key in &keys {
        let got = lab.fx.wrap.get(key).await.map(|body| body.length);
        assert!(matches!(got, Err(StoreError::NotFound)), "{got:?}");
    }
    for key in &other_keys {
        lab.fx.wrap.get(key).await.map(|body| body.length).unwrap();
    }
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT concat_ws('|', \
                     (SELECT count(*) FROM agent_events WHERE job_id = '{gone}'), \
                     (SELECT count(*) FROM job_objects WHERE job_id = '{gone}'), \
                     (SELECT count(*) FROM comm_log_requests WHERE job_id = '{gone}'), \
                     (SELECT count(*) FROM datasets WHERE job_id = '{gone}' \
                         AND tenant_id = '{tenant}'), \
                     (SELECT count(*) FROM work_records), \
                     (SELECT count(*) FROM datasets WHERE job_id IS NULL \
                         AND tenant_id = '{tenant}'), \
                     (SELECT count(*) FROM vehicle_locks WHERE vin = '{VIN}'), \
                     (SELECT count(*) FROM job_checkpoints WHERE vin IS NOT NULL))"
            ))
            .await,
        "0|0|0|0|0|0|0|0"
    );
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT concat_ws('|', vin IS NULL, request_hash IS NULL, signed_job IS NULL, \
                     vin_redacted_at IS NOT NULL, failure_detail IS NULL, dataset_id IS NULL, \
                     dataset_removed_at IS NOT NULL, details_removed_at IS NOT NULL) \
                 FROM jobs WHERE id = '{gone}' AND tenant_id = '{tenant}'"
            ))
            .await,
        "t|t|t|t|t|t|t|t"
    );
    // The audit rows stay, without the VIN.
    assert_eq!(lab.fx.sql(&actions).await, audit_before);
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT count(*) FROM audit_log WHERE tenant_id = '{tenant}' AND vin = '{VIN}'"
            ))
            .await,
        "0"
    );
    assert_eq!(lab.fx.sql(&others).await, before);

    let document = status(&lab.fx.u, &admin, &id).await;
    assert_eq!(document["state"], "completed");
    assert!(document["completedAt"].is_string(), "{document}");
    let counts = &document["counts"];
    for (member, count) in [
        ("jobsRedacted", 1),
        ("eventsDeleted", 1),
        ("failureDetailsRemoved", 0),
        ("objectsRemoved", 2),
        ("commLogRequestsRemoved", 1),
        // The job's and the one without a job.
        ("datasetsRemoved", 2),
        ("workRecordsRemoved", 1),
        ("annotationsRemoved", 0),
        ("locksRemoved", 1),
        ("jobsWaiting", 0),
    ] {
        assert_eq!(counts[member], count, "{member}: {document}");
    }
    assert_eq!(
        lab.fx
            .sql("SELECT (vin IS NULL)::text FROM vin_deletion_requests")
            .await,
        "true"
    );
    // The two rows of the request itself: who, which request and counts, and nothing of the VIN.
    let rows = lab
        .fx
        .sql(&format!(
            "SELECT string_agg(concat_ws('|', action, operator_id, job_id IS NULL, vin IS NULL, \
                 detail->>'requestId'), ',' ORDER BY id) \
             FROM audit_log WHERE action LIKE 'vinDeletion%' AND tenant_id = '{tenant}'"
        ))
        .await;
    let row = |action: &str| format!("{action}|{}|t|t|{id}", admin.id);
    assert_eq!(
        rows,
        format!(
            "{},{}",
            row("vinDeletionRequested"),
            row("vinDeletionCompleted")
        )
    );
    let detail: Value = serde_json::from_str(
        &lab.fx
            .sql("SELECT detail::text FROM audit_log WHERE action = 'vinDeletionCompleted'")
            .await,
    )
    .unwrap();
    let mut members: Vec<&str> = detail
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    members.sort_unstable();
    assert_eq!(
        members,
        [
            "annotationsRemoved",
            "auditRowsRedacted",
            "commLogRequestsRemoved",
            "datasetsRemoved",
            "eventsDeleted",
            "failureDetailsRemoved",
            "jobsRedacted",
            "locksRemoved",
            "objectsRemoved",
            "requestId",
            "requestedAt",
            "workRecordsRemoved",
        ]
    );

    assert_eq!(lab.fx.sql(cursor).await, "2");
    assert_eq!(lab.resend(1, &gone, "completed").await, 2);
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT count(*) FROM agent_events WHERE job_id = '{gone}'"
            ))
            .await,
        "0"
    );

    // What was removed reads as absent, and the job reads on without its instruction.
    let cookie = Some(rita.cookie.as_str());
    let r = web_get(&lab.fx, &format!("{}/result", path(&gone)), cookie).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    assert!(r.body.contains("RESULT_NOT_AVAILABLE"), "{}", r.body);
    let r = web_get(&lab.fx, &path(&gone), cookie).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(
        delete_requested(&lab.fx.u.w.pool, Some(&*lab.fx.wrap), 10)
            .await
            .unwrap(),
        NOTHING
    );
    lab.finish().await;
}

// Only an administrator with no scope makes or reads a request, its own tenant's only; a body
// that is not one well-formed VIN is refused. Nothing is written by any refusal.
#[tokio::test]
async fn only_an_unscoped_administrator_of_the_tenant_makes_and_reads_a_request() {
    let lab = Lab::new().await;
    let body = json!({ "vin": VIN }).to_string();
    let person = async |name, roles| {
        let pool = &lab.u.w.pool;
        operator_at(pool, &lab.u.operator_sessions, &lab.tenant, name, roles).await
    };
    let worker = person("wes", &[("worker", "{}")]).await;
    let scoped = person("sam", &[("admin", r#"{"agent":"x"}"#)]).await;
    other_tenant(&lab.u).await;
    let stranger = admin_of(&lab.u, OTHER_TENANT, "olga").await;
    let job = lab.ended_job(VIN).await;

    for who in [&worker, &scoped] {
        let r = post(&lab.u, Some(who), &body).await;
        assert_eq!(r.status, 403, "{} {}", r.head, r.body);
    }
    assert_eq!(post(&lab.u, None, &body).await.status, 401);
    for bad in [
        r#"{}"#.to_owned(),
        r#"{"vin":1}"#.to_owned(),
        format!(r#"{{"vin":"{VIN}","jobs":[]}}"#),
        format!(r#""{VIN}""#),
        r#"{"vin":"1HGCM82633A00435"}"#.to_owned(),
        r#"{"vin":"IHGCM82633A004352"}"#.to_owned(),
        format!(r#"{{"vin":"{}"}}"#, VIN.to_lowercase()),
    ] {
        let r = post(&lab.u, Some(&lab.admin), &bad).await;
        assert_eq!(r.status, 400, "{bad}: {} {}", r.head, r.body);
    }
    assert_eq!(
        lab.sql("SELECT count(*) FROM vin_deletion_requests").await,
        "0"
    );

    // Another tenant's administrator asks for the same VIN: it targets nothing of this one.
    let theirs = id_of(&ask(&lab.u, &stranger, VIN).await);
    let mine = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    assert_ne!(mine, theirs);
    assert_eq!(
        lab.sql(&format!(
            "SELECT concat_ws('|', request_id, job_id) FROM vin_deletion_jobs \
             WHERE job_id = '{job}'"
        ))
        .await,
        format!("{mine}|{job}")
    );
    for who in [&worker, &scoped] {
        assert_eq!(get(&lab.u, Some(who), &mine).await.status, 403);
    }
    assert_eq!(get(&lab.u, None, &mine).await.status, 401);
    for id in [theirs.as_str(), "not-an-id"] {
        let r = get(&lab.u, Some(&lab.admin), id).await;
        assert_eq!(r.status, 404, "{id}: {} {}", r.head, r.body);
    }
    assert_eq!(get(&lab.u, Some(&stranger), &mine).await.status, 404);
    lab.finish().await;
}

// While a request is in progress a second one for its VIN answers it; another VIN gets its own,
// and so does the same VIN once the first has completed.
#[tokio::test]
async fn a_repeat_for_a_vin_in_progress_answers_the_same_request() {
    let lab = Lab::new().await;
    lab.ended_job(VIN).await;
    let first = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    assert_eq!(id_of(&ask(&lab.u, &lab.admin, VIN).await), first);
    assert_ne!(id_of(&ask(&lab.u, &lab.admin, OTHER_VIN).await), first);
    assert_eq!(
        lab.sql("SELECT count(*) FROM audit_log WHERE action = 'vinDeletionRequested'")
            .await,
        "2"
    );
    let done = lab.pass().await;
    assert_eq!((done.jobs, done.completed), (1, 2));
    assert_eq!(lab.state(&first).await, "completed");
    assert_ne!(id_of(&ask(&lab.u, &lab.admin, VIN).await), first);
    lab.finish().await;
}

// A targeted job that has not ended is left whole and the request waits; it is redacted once the
// agent reports its end. A job made after the request keeps its VIN, events and lock.
#[tokio::test]
async fn a_job_that_has_not_ended_is_waited_for_and_a_later_job_is_not_targeted() {
    let lab = Lab::new().await;
    let mut client = open(lab.u.s.addr, &token(&lab.u).await).await;
    let running = lab.open_job(VIN).await;
    let ended = lab.ended_job(VIN).await;
    lab.lock(VIN, &running).await;
    say(&mut client, 1, &running, "running", "").await;
    let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    let later = lab.open_job(VIN).await;
    say(&mut client, 2, &later, "running", "").await;

    let done = lab.pass().await;
    assert_eq!((done.jobs, done.completed), (1, 0));
    assert_eq!(lab.job_line(&ended).await, REDACTED);
    assert_eq!(lab.job_line(&running).await, REPORTED);
    let document = status(&lab.u, &lab.admin, &id).await;
    assert_eq!(document["state"], "waiting");
    assert_eq!(document["counts"]["jobsWaiting"], 1);
    assert!(document.get("completedAt").is_none(), "{document}");
    assert_eq!(lab.holder(VIN).await, running);

    // The vehicle's lock is now the later job's.
    say(&mut client, 3, &running, "completed", "").await;
    lab.lock(VIN, &later).await;
    let done = lab.pass().await;
    assert_eq!((done.jobs, done.completed), (1, 1));
    assert_eq!(lab.state(&id).await, "completed");
    assert_eq!(lab.job_line(&running).await, REDACTED);
    assert_eq!(lab.job_line(&later).await, REPORTED);
    assert_eq!(lab.holder(VIN).await, later);
    assert_eq!(
        lab.sql(&format!(
            "SELECT concat_ws('|', \
                 (SELECT count(*) FROM agent_events WHERE job_id = '{running}'), \
                 (SELECT count(*) FROM agent_events WHERE job_id = '{later}'))"
        ))
        .await,
        "0|1"
    );
    lab.finish().await;
}

// A job-less audit row or dataset recorded after the request is not of what was asked for.
#[tokio::test]
async fn what_has_no_job_and_is_newer_than_the_request_keeps_its_vin() {
    let lab = Lab::new().await;
    let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    lab.exec(format!(
        "INSERT INTO audit_log (tenant_id, vin, action) VALUES ('{t}', '{VIN}', 'jobless'); \
         INSERT INTO datasets (tenant_id, id, kind, vin, captured_at) \
         VALUES ('{t}', gen_random_uuid(), 'snapshot', '{VIN}', now())",
        t = lab.tenant
    ))
    .await;
    assert_eq!(lab.pass().await.completed, 1);
    assert_eq!(lab.state(&id).await, "completed");
    assert_eq!(
        lab.sql(&format!(
            "SELECT concat_ws('|', \
                 (SELECT count(*) FROM audit_log WHERE vin = '{VIN}'), \
                 (SELECT count(*) FROM datasets WHERE vin = '{VIN}'))"
        ))
        .await,
        "1|1"
    );
    lab.finish().await;
}

// A pass cut short after some of the jobs is finished by the task of a server started afterwards,
// from the rows alone.
#[tokio::test]
async fn an_interrupted_deletion_is_finished_by_a_later_server() {
    let lab = Lab::new().await;
    let mut jobs = Vec::new();
    for _ in 0..3 {
        jobs.push(lab.ended_job(VIN).await);
    }
    jobs.sort();
    lab.exec(format!(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE UPDATE ON jobs FOR EACH ROW \
             WHEN (OLD.id = '{}') EXECUTE FUNCTION refuse()",
        jobs[1]
    ))
    .await;
    let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);

    // Pages of one job, so that the pass goes past the one that fails.
    let done = delete_requested(&lab.u.w.pool, None, 1).await.unwrap();
    assert_eq!(
        done,
        Report {
            jobs: 2,
            failures: 1,
            ..NOTHING
        }
    );
    // The failed job's transaction is undone whole.
    assert_eq!(lab.job_line(&jobs[1]).await, KEPT);
    assert_eq!(lab.state(&id).await, "pending");

    lab.exec("DROP TRIGGER refuse ON jobs".to_owned()).await;
    let (passes, failures) = Default::default();
    let tuned = task(Duration::from_secs(3600), &passes, &failures);
    let server = server_with(&lab.u.w, |server| server.with_vin_deletion(tuned)).await;
    until_at_least(&passes, 1, "no pass at the start").await;
    server.finish().await;
    assert_eq!(lab.job_line(&jobs[1]).await, REDACTED);
    let document = status(&lab.u, &lab.admin, &id).await;
    assert_eq!(document["state"], "completed");
    assert_eq!(document["counts"]["jobsRedacted"], 3);
    lab.finish().await;
}

// The lock of a job that is not targeted and has not ended stays; a lock left by one that has
// ended goes.
#[tokio::test]
async fn a_lock_goes_unless_a_later_job_that_has_not_ended_holds_it() {
    for ended in [false, true] {
        let lab = Lab::new().await;
        let target = lab.ended_job(VIN).await;
        lab.lock(VIN, &target).await;
        let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);
        let later = lab.open_job(VIN).await;
        if ended {
            lab.end(&later).await;
        }
        lab.lock(VIN, &later).await;
        assert_eq!(lab.pass().await.completed, 1);
        let holder = if ended { "-".to_owned() } else { later };
        assert_eq!(lab.holder(VIN).await, holder);
        let locks = status(&lab.u, &lab.admin, &id).await["counts"]["locksRemoved"].clone();
        assert_eq!(locks, u8::from(ended));
        lab.finish().await;
    }
}

// An upload that may still finish holds its job back, so that no object arrives after the job is
// redacted; a stored object that cannot be deleted yet keeps the request from completing.
#[tokio::test]
async fn an_unfinished_upload_or_an_undeleted_object_keeps_the_request_in_progress() {
    let fx = Fx::new(With::Fake).await;
    let tenant = tenant_of(&fx.u).await;
    let admin = admin_of(&fx.u, &tenant, "ada").await;
    let job = fx.job().await;
    exec(
        &fx.u,
        format!(
            "UPDATE jobs SET vin = '{VIN}', state = 'failed', finished_at = now() \
             WHERE id = '{job}'"
        ),
    )
    .await;
    let upload = fx
        .row(&job, 1, "result", 10, "completing", PART_BYTES)
        .await;
    let id = id_of(&ask(&fx.u, &admin, VIN).await);
    let pass = async |store: Option<&dyn MultipartStore>| {
        delete_requested(&fx.u.w.pool, store, 10).await.unwrap()
    };

    assert_eq!(pass(Some(&*fx.wrap)).await, NOTHING);
    assert_eq!(status(&fx.u, &admin, &id).await["state"], "pending");

    exec(
        &fx.u,
        format!(
            "UPDATE job_objects SET state = 'finished', finished_at = now() \
             WHERE id = '{upload}'"
        ),
    )
    .await;
    // Without a store the object stays.
    let done = pass(None).await;
    assert_eq!((done.jobs, done.completed), (1, 0));
    assert_eq!(status(&fx.u, &admin, &id).await["state"], "pending");

    let done = pass(Some(&*fx.wrap)).await;
    assert_eq!((done.swept, done.completed), (1, 1));
    assert_eq!(status(&fx.u, &admin, &id).await["state"], "completed");
    fx.finish().await;
}

// After the deletion the request that made a job replays it for nobody, no log can be requested
// of it, and a report that clears its mark lets no upload in again.
#[tokio::test]
async fn a_redacted_job_is_not_replayed_and_takes_no_log_or_upload() {
    let fx = Fx::new(With::Fake).await;
    let tenant = tenant_of(&fx.u).await;
    let admin = admin_of(&fx.u, &tenant, "ada").await;
    let creator = alice(&fx.u).await;
    hold_named(&fx.u.w.pool, &fx.u.id).await;
    let body = json!({
        "kind": "acquire",
        "agentId": fx.u.id,
        "vciId": "vci-1",
        "vin": VIN,
        "irDigests": [DIGEST_A],
    })
    .to_string();
    let r = post_job(fx.u.s.addr, &creator.cookie, "key-1", &body).await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    let job = created_id(&r);
    exec(
        &fx.u,
        format!(
            "UPDATE jobs SET state = 'failed', finished_at = now(), delivered_at = now() \
             WHERE id = '{job}'"
        ),
    )
    .await;
    ask(&fx.u, &admin, VIN).await;
    let done = delete_requested(&fx.u.w.pool, Some(&*fx.wrap), 10)
        .await
        .unwrap();
    assert_eq!((done.jobs, done.completed), (1, 1));

    let r = post_job(fx.u.s.addr, &creator.cookie, "key-1", &body).await;
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    assert_eq!(
        json(&r)["title"],
        "The idempotency key belongs to another request"
    );
    exec(
        &fx.u,
        format!("UPDATE jobs SET details_removed_at = NULL WHERE id = '{job}'"),
    )
    .await;
    let target = format!("/api/v1/comm-log-uploads/scope?jobId={job}");
    let r = exchange(
        fx.u.s.addr,
        &raw_get(fx.u.s.addr, &target, Some(&creator.cookie)),
    )
    .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    let scope = json(&r);
    assert_eq!(scope["jobs"][0]["requestable"], false, "{scope}");
    assert_eq!(scope["jobs"][0]["vin"], Value::Null, "{scope}");
    let r = fx.begin(&decl(&job, 1, "result", 3, &sha_of(b"abc"))).await;
    problem(&r, 404, "redacted");
    assert_eq!(fx.wrap.calls()[0], 0, "the store was not called");
    fx.finish().await;
}

/// The body of a creation of an acquisition job that names [`VIN`].
fn creation_body(agent: &str) -> String {
    json!({
        "kind": "acquire",
        "agentId": agent,
        "vciId": "vci-1",
        "vin": VIN,
        "irDigests": [DIGEST_A],
    })
    .to_string()
}

// A redacted job has no VIN to lock its vehicle by, so no report opens it again: one that would
// have reopened a job expired at its deadline changes nothing, is recorded and is answered with a
// cancel while the agent still has the job. The vehicle is free for a new job.
#[tokio::test]
async fn a_report_on_a_redacted_job_leaves_it_ended_and_cancels_it() {
    let lab = Lab::new().await;
    let mut client = open(lab.u.s.addr, &token(&lab.u).await).await;
    let creator = alice(&lab.u).await;
    hold_named(&lab.u.w.pool, &lab.u.id).await;
    let job = lab.open_job(VIN).await;
    lab.exec(format!(
        "UPDATE jobs SET state = 'expired', finished_at = now(), expired_at_deadline = true, \
             failure_detail = NULL \
         WHERE id = '{job}'"
    ))
    .await;
    ask(&lab.u, &lab.admin, VIN).await;
    assert_eq!(lab.pass().await.completed, 1);
    let row = format!("SELECT to_jsonb(j)::text FROM jobs j WHERE id = '{job}'");
    let before = lab.sql(&row).await;
    let recorded = format!(
        "SELECT coalesce(string_agg(concat_ws('|', detail::text, agent_id, vin IS NULL), ';' \
             ORDER BY id), '') \
         FROM audit_log WHERE action = 'jobReportAfterVinDeletion' AND job_id = '{job}'"
    );
    let entry = |state: &str| format!(r#"{{"state": "{state}"}}|{}|t"#, lab.u.id);
    // Sends a report whose answer is its acknowledgement and a cancel, in either order.
    let held = async |client: &mut Client, seq, state| {
        send(client, &frame_of(seq, &job, state, "")).await;
        let (mut acked, mut cancelled) = (false, false);
        while !(acked && cancelled) {
            match ServerMessage::decode(&text(client).await).unwrap() {
                ServerMessage::EventAck { seq: got } if got == seq && !acked => acked = true,
                ServerMessage::CancelCommand { job_id } if job_id.0 == job && !cancelled => {
                    cancelled = true;
                }
                other => panic!("{state}: an acknowledgement and one cancel were due: {other:?}"),
            }
        }
    };

    held(&mut client, 1, "running").await;
    // An end is recorded and needs no cancel: one sent for it would be read in place of a later
    // frame.
    say(&mut client, 2, &job, "completed", "").await;
    held(&mut client, 3, "verifying").await;
    say(&mut client, 4, &job, "failed", "").await;
    assert_eq!(lab.sql(&row).await, before);
    assert_eq!(lab.holder(VIN).await, "-");
    assert_eq!(
        lab.sql(&recorded).await,
        ["running", "completed", "verifying", "failed"]
            .map(entry)
            .join(";")
    );

    let r = post_job(
        lab.u.s.addr,
        &creator.cookie,
        "key-1",
        &creation_body(&lab.u.id),
    )
    .await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    assert_eq!(lab.holder(VIN).await, created_id(&r));
    lab.finish().await;
}

// A recovery run is never cancelled (ADR-569): a report that the agent still runs a redacted
// needsOnSiteRecovery job is recorded and answered with its acknowledgement alone. A cancel
// queued for it would be read here in place of the next acknowledgement.
#[tokio::test]
async fn a_recovery_run_on_a_redacted_job_is_recorded_and_not_cancelled() {
    let lab = Lab::new().await;
    let mut client = open(lab.u.s.addr, &token(&lab.u).await).await;
    hold_named(&lab.u.w.pool, &lab.u.id).await;
    let job = lab.open_job(VIN).await;
    lab.exec(format!(
        "UPDATE jobs SET state = 'needsOnSiteRecovery', finished_at = now(), \
             failure_detail = NULL \
         WHERE id = '{job}'"
    ))
    .await;
    ask(&lab.u, &lab.admin, VIN).await;
    assert_eq!(lab.pass().await.completed, 1);
    let row = format!("SELECT to_jsonb(j)::text FROM jobs j WHERE id = '{job}'");
    let before = lab.sql(&row).await;

    say(&mut client, 1, &job, "running", "").await;
    say(&mut client, 2, &job, "verifying", "").await;
    say(&mut client, 3, &job, "completed", "").await;
    assert_eq!(lab.sql(&row).await, before);
    assert_eq!(lab.holder(VIN).await, "-");
    assert_eq!(
        lab.sql(&format!(
            "SELECT count(*) FROM audit_log \
             WHERE action = 'jobReportAfterVinDeletion' AND job_id = '{job}'"
        ))
        .await,
        "3"
    );
    lab.finish().await;
}

// Audit rows of a redacted job that still hold the VIN, and what has no job, are all gone when
// the request completes, in batches no larger than the pass's limit.
#[tokio::test]
async fn the_completion_redacts_stragglers_and_removes_what_has_no_job_in_batches() {
    let lab = Lab::new().await;
    let first = lab.ended_job(VIN).await;
    let second = lab.open_job(VIN).await;
    for _ in 0..3 {
        lab.exec(format!(
            "INSERT INTO audit_log (tenant_id, vin, action) VALUES ('{t}', '{VIN}', 'jobless'); \
             INSERT INTO datasets (tenant_id, id, kind, vin, captured_at) \
             VALUES ('{t}', gen_random_uuid(), 'snapshot', '{VIN}', now())",
            t = lab.tenant
        ))
        .await;
    }
    let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    assert_eq!(lab.pass().await.jobs, 1);
    // A writer that ran beside the first job's redaction copied its VIN.
    lab.exec(format!(
        "INSERT INTO audit_log (tenant_id, job_id, vin, action) \
         VALUES ('{}', '{first}', '{VIN}', 'late')",
        lab.tenant
    ))
    .await;
    lab.end(&second).await;
    lab.exec(
        "CREATE FUNCTION one_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             IF (SELECT count(*) FROM changed) > 1 THEN RAISE EXCEPTION 'too many rows'; END IF; \
             RETURN NULL; END $$; \
         CREATE TRIGGER one_audit AFTER UPDATE ON audit_log REFERENCING NEW TABLE AS changed \
             FOR EACH STATEMENT EXECUTE FUNCTION one_row(); \
         CREATE TRIGGER one_dataset AFTER DELETE ON datasets REFERENCING OLD TABLE AS changed \
             FOR EACH STATEMENT EXECUTE FUNCTION one_row()"
            .to_owned(),
    )
    .await;

    let done = delete_requested(&lab.u.w.pool, None, 1).await.unwrap();
    assert_eq!(
        done,
        Report {
            jobs: 1,
            completed: 1,
            ..NOTHING
        }
    );
    assert_eq!(
        lab.sql(&format!(
            "SELECT concat_ws('|', \
                 (SELECT count(*) FROM audit_log WHERE vin = '{VIN}'), \
                 (SELECT count(*) FROM datasets WHERE vin = '{VIN}'))"
        ))
        .await,
        "0|0"
    );
    let counts = status(&lab.u, &lab.admin, &id).await["counts"].clone();
    assert_eq!(counts["auditRowsRedacted"], 4, "{counts}");
    assert_eq!(counts["datasetsRemoved"], 3, "{counts}");
    assert_eq!(counts["failureDetailsRemoved"], 2, "{counts}");
    lab.finish().await;
}

/// Makes the insert of an audit row of `action` wait for the advisory lock that the answered
/// transaction holds, so that the writer's transaction stays open with its row uncommitted.
async fn hold_audit_insert<'a>(u: &'a Up, action: &str) -> Transaction<'a, Postgres> {
    exec(
        u,
        format!(
            "CREATE FUNCTION wait_here() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 IF NEW.action = '{action}' THEN PERFORM pg_advisory_xact_lock(4242); END IF; \
                 RETURN NULL; END $$; \
             CREATE TRIGGER wait_here AFTER INSERT ON audit_log \
                 FOR EACH ROW EXECUTE FUNCTION wait_here()"
        ),
    )
    .await;
    let mut held = u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(4242)")
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

// The row of an on-site decision copies the job's VIN. While the transaction that stores it is
// open, the deletion leaves the job; once it has committed, the row loses the VIN with the job's.
#[tokio::test]
async fn a_deletion_waits_for_an_on_site_decision_being_recorded() {
    let lab = Lab::new().await;
    let mut client = open(lab.u.s.addr, &token(&lab.u).await).await;
    let job = lab.ended_job(VIN).await;
    let held = hold_audit_insert(&lab.u, "onSiteRefused").await;
    send(&mut client, &decision(1, &job, &lab.admin.id, false)).await;
    let watch = lock_watch(&lab.u).await;
    wait_for_lock(&watch, "INSERT INTO audit_log", None).await;

    let id = id_of(&ask(&lab.u, &lab.admin, VIN).await);
    assert_eq!(lab.pass().await, NOTHING);
    assert_eq!(lab.job_line(&job).await, KEPT);

    held.commit().await.unwrap();
    assert_eq!(read_ack(&mut client).await, 1);
    assert_eq!(lab.pass().await.completed, 1);
    assert_eq!(lab.state(&id).await, "completed");
    assert_eq!(
        lab.sql(&format!(
            "SELECT count(*) || '|' || count(vin) FROM audit_log \
             WHERE job_id = '{job}' AND action = 'onSiteRefused'"
        ))
        .await,
        "1|0"
    );
    lab.finish().await;
}

// The same for a write about a dataset of the job, whose row copies the VIN through the dataset.
#[tokio::test]
async fn a_deletion_waits_for_an_annotation_being_added() {
    let lab = crate::work_records::Lab::new().await;
    let tenant = tenant_of(&lab.u).await;
    let admin = admin_of(&lab.u, &tenant, "ada").await;
    let dataset = lab.dataset().await;
    exec(
        &lab.u,
        format!(
            "UPDATE jobs SET vin = '{VIN}', state = 'completed', finished_at = now() \
                 WHERE id = (SELECT job_id FROM datasets WHERE id = '{dataset}'); \
             UPDATE datasets SET vin = '{VIN}' WHERE id = '{dataset}'"
        ),
    )
    .await;
    let held = hold_audit_insert(&lab.u, "annotationAdded").await;
    let request = crate::annotations::body(1);
    let watch = lock_watch(&lab.u).await;
    let (added, ()) = tokio::join!(
        crate::annotations::add(&lab, &lab.alice, &dataset, &request),
        async {
            wait_for_lock(&watch, "INSERT INTO audit_log", None).await;
            ask(&lab.u, &admin, VIN).await;
            let done = delete_requested(&lab.u.w.pool, None, 10).await.unwrap();
            assert_eq!(done, NOTHING);
            held.commit().await.unwrap();
        }
    );
    assert_eq!(added.status, 201, "{} {}", added.head, added.body);
    let done = delete_requested(&lab.u.w.pool, None, 10).await.unwrap();
    assert_eq!((done.jobs, done.completed), (1, 1));
    assert_eq!(
        lab.u
            .w
            .sql(
                "SELECT count(*) || '|' || count(vin) FROM audit_log \
                 WHERE action = 'annotationAdded'"
            )
            .await,
        "1|0"
    );
    lab.u.finish().await;
}

// A write about a dataset asks for the job's lock before it holds the dataset's: a redaction
// holds the job while it removes the datasets, and the other order would deadlock with it.
#[tokio::test]
async fn an_annotation_holds_no_dataset_lock_while_it_waits_for_the_job() {
    let lab = crate::work_records::Lab::new().await;
    let dataset = lab.dataset().await;
    let request = crate::annotations::body(1);
    let watch = lock_watch(&lab.u).await;
    let mut held = lab.u.w.pool.begin().await.unwrap();
    sqlx::query(
        "SELECT 1 FROM jobs WHERE id = (SELECT job_id FROM datasets WHERE id = $1::uuid) \
         FOR NO KEY UPDATE",
    )
    .bind(&dataset)
    .execute(&mut *held)
    .await
    .unwrap();
    let (added, ()) = tokio::join!(
        crate::annotations::add(&lab, &lab.alice, &dataset, &request),
        async {
            wait_for_lock(&watch, "SELECT 1 FROM jobs WHERE tenant_id", None).await;
            sqlx::query("SELECT 1 FROM datasets WHERE id = $1::uuid FOR UPDATE NOWAIT")
                .bind(&dataset)
                .execute(&mut *held)
                .await
                .unwrap();
            held.commit().await.unwrap();
        }
    );
    assert_eq!(added.status, 201, "{} {}", added.head, added.body);
    lab.u.finish().await;
}

/// A transaction on the lab's database that holds what `lock` takes for the lab's tenant.
async fn locked_vehicle<'a>(
    lab: &'a Lab,
    lock: impl AsyncFnOnce(&mut PgConnection, &str, &str) -> Result<(), sqlx::Error>,
) -> Transaction<'a, Postgres> {
    let mut tx = lab.u.w.pool.begin().await.unwrap();
    lock(&mut tx, &lab.tenant, VIN).await.unwrap();
    tx
}

// A creation that began before a request and commits after it was asked is a target: the request
// waits for it.
#[tokio::test]
async fn a_request_waits_for_a_creation_in_flight_and_targets_its_job() {
    let lab = Lab::new().await;
    let template = lab.ended_job(OTHER_VIN).await;
    let watch = lock_watch(&lab.u).await;
    let mut creation = locked_vehicle(&lab, lock_for_creation).await;
    let job: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO jobs SELECT n.* FROM jobs t, LATERAL jsonb_populate_record(NULL::jobs, \
             to_jsonb(t) || jsonb_build_object('id', gen_random_uuid(), 'vin', '{VIN}', \
                 'idempotency_key', 'in-flight')) n \
         WHERE t.id = '{template}' RETURNING id::text"
    )))
    .fetch_one(&mut *creation)
    .await
    .unwrap();

    let origin = pinned_origin(lab.u.s.addr.port());
    let raw = request(
        lab.u.s.addr,
        "POST",
        PATH,
        Some(&lab.admin),
        Some(&origin),
        Some("application/json"),
        &json!({ "vin": VIN }).to_string(),
    );
    let addr = lab.u.s.addr;
    let asked = tokio::spawn(async move { exchange(addr, &raw).await });
    wait_for_lock(&watch, "SELECT pg_advisory_xact_lock(", Some(&asked)).await;
    creation.commit().await.unwrap();

    let r = asked.await.unwrap();
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    assert_eq!(
        lab.sql("SELECT string_agg(job_id::text, ',') FROM vin_deletion_jobs")
            .await,
        job
    );
    lab.finish().await;
}

// The creation takes the same lock: while a request holds it, a job of the VIN is not made.
#[tokio::test]
async fn a_creation_waits_for_a_request_in_flight() {
    let lab = Lab::new().await;
    let creator = alice(&lab.u).await;
    hold_named(&lab.u.w.pool, &lab.u.id).await;
    let watch = lock_watch(&lab.u).await;
    let held = locked_vehicle(&lab, lock_for_request).await;

    let (addr, body) = (lab.u.s.addr, creation_body(&lab.u.id));
    let made = tokio::spawn(async move { post_job(addr, &creator.cookie, "key-1", &body).await });
    wait_for_lock(&watch, "SELECT pg_advisory_xact_lock_shared(", Some(&made)).await;
    assert_eq!(lab.sql("SELECT count(*) FROM jobs").await, "0");
    held.commit().await.unwrap();

    let r = made.await.unwrap();
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    lab.finish().await;
}

// Requests made at once for one VIN are one request.
#[tokio::test]
async fn requests_made_at_once_are_one_request() {
    let lab = Lab::new().await;
    lab.ended_job(VIN).await;
    let body = json!({ "vin": VIN }).to_string();
    let post = || post(&lab.u, Some(&lab.admin), &body);
    let (a, b, c, d) = tokio::join!(post(), post(), post(), post());
    let ids: Vec<String> = [a, b, c, d]
        .iter()
        .map(|r| {
            assert_eq!(r.status, 202, "{} {}", r.head, r.body);
            id_of(&json(r))
        })
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(
        lab.sql(
            "SELECT concat_ws('|', (SELECT count(*) FROM vin_deletion_requests), \
                 (SELECT count(*) FROM audit_log WHERE action = 'vinDeletionRequested'))"
        )
        .await,
        "1|1"
    );
    lab.finish().await;
}

// A request that finds the VIN taken each time and no request in progress when it reads gives up
// with 503 and leaves nothing. The trigger stands for a request that completes in between.
#[tokio::test]
async fn a_request_whose_rival_is_always_gone_is_503() {
    let lab = Lab::new().await;
    lab.exec(
        "CREATE FUNCTION taken() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RETURN NULL; END $$; \
         CREATE TRIGGER taken BEFORE INSERT ON vin_deletion_requests \
             FOR EACH ROW EXECUTE FUNCTION taken()"
            .to_owned(),
    )
    .await;
    let body = json!({ "vin": VIN }).to_string();
    let r = post(&lab.u, Some(&lab.admin), &body).await;
    assert_eq!(r.status, 503, "{} {}", r.head, r.body);
    assert_eq!(
        lab.sql("SELECT count(*) FROM audit_log WHERE action = 'vinDeletionRequested'")
            .await,
        "0"
    );
    lab.finish().await;
}

// A job redacted between a log request's read of its scope and its write is refused: the read
// that holds the jobs' rows sees the redaction. The held agent row stops the request between the
// two.
#[tokio::test]
async fn a_log_request_refuses_a_job_redacted_while_it_is_being_made() {
    let lab = Lab::new().await;
    let creator = alice(&lab.u).await;
    hold_named(&lab.u.w.pool, &lab.u.id).await;
    let r = post_job(
        lab.u.s.addr,
        &creator.cookie,
        "key-1",
        &creation_body(&lab.u.id),
    )
    .await;
    assert_eq!(r.status, 202, "{} {}", r.head, r.body);
    let job = created_id(&r);
    lab.exec(format!(
        "UPDATE jobs SET state = 'failed', finished_at = now(), delivered_at = now() \
         WHERE id = '{job}'"
    ))
    .await;
    let shown = scope(&lab.u, &creator, &[&job]).await;
    assert_eq!(shown.status, 200, "{} {}", shown.head, shown.body);
    let body = comm_log_uploads::body(&[&job], &digest_of(&shown));

    let watch = lock_watch(&lab.u).await;
    let mut held = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM agents WHERE id = $1::uuid FOR UPDATE")
        .bind(&lab.u.id)
        .execute(&mut *held)
        .await
        .unwrap();
    let requested = spawn_post(&lab.u, &creator, &body);
    wait_for_lock(
        &watch,
        "SELECT 1 FROM agents WHERE id = ANY",
        Some(&requested),
    )
    .await;
    lab.exec(format!(
        "UPDATE jobs SET vin = NULL, request_hash = NULL, signed_job = NULL, \
             vin_redacted_at = now() \
         WHERE id = '{job}'"
    ))
    .await;
    held.commit().await.unwrap();

    let r = requested.await.unwrap();
    assert_eq!(r.status, 422, "{} {}", r.head, r.body);
    assert_eq!(json(&r)["code"], "JOB_RETENTION_PASSED", "{}", r.body);
    assert_eq!(lab.sql("SELECT count(*) FROM comm_log_requests").await, "0");
    lab.finish().await;
}

// Neither a log line of a pass that fails nor one of a refused body holds the VIN.
#[tokio::test]
async fn no_log_line_holds_the_vin() {
    let (log, _guard) = capture();
    let lab = Lab::new().await;
    lab.ended_job(VIN).await;
    let r = post(&lab.u, Some(&lab.admin), &format!(r#""{VIN}""#)).await;
    assert_eq!(r.status, 400, "{} {}", r.head, r.body);
    ask(&lab.u, &lab.admin, VIN).await;
    lab.exec(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'refused %', OLD.vin; END $$; \
         CREATE TRIGGER refuse BEFORE UPDATE ON jobs FOR EACH ROW EXECUTE FUNCTION refuse()"
            .to_owned(),
    )
    .await;
    assert_eq!(lab.pass().await.failures, 1);
    let text = log.text();
    assert!(text.contains("a step of a VIN deletion failed"), "{text}");
    assert!(!text.contains(VIN), "{text}");
    lab.finish().await;
}
