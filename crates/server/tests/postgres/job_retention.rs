//! The removal of the details of jobs whose retention date has passed (design 4.3, ADR-589)
//! against a throwaway PostgreSQL: the pass ([`server::job_retention::remove_expired`]), run by
//! hand at the moment a test chooses, the task that runs it, and what an agent's later reports do
//! to a job the pass has marked.
//!
//! The setting is 48 months, so that every date within a century of today is the end of some
//! earlier day plus the setting, a 29 February included. A test pauses a pass by holding a lock
//! that one of its statements needs: the audit table (the batch has removed and not committed) or
//! an event's row (the delete waits for it).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use server::Server;
use server::config::Http;
use server::job_retention::{
    BOUND_SQL, DATE_SQL, Report, SweepCursor, remove_expired, remove_expired_from,
};
use server::storage::{MultipartStore, ObjectKey, StoreError};
use server::uploads::{Backend, MAX_UPLOADS, PART_BYTES, Pause};
use sqlx::{PgPool, Postgres, Transaction};

use crate::agent_events::{frame_of, own_job, read_ack, say, send};
use crate::comm_log_uploads::who;
use crate::control::{Client, open, token};
use crate::dataset_retention::{
    dataset, hold, hold_audit_log, server_with, task, until_at_least, zoned_pool,
};
use crate::datasets::{dataset_path, good, job_document};
use crate::job_queue::{LONG, settings};
use crate::job_read::{OTHER_TENANT, allow, exec, other_tenant, path, read as read_job};
use crate::job_result::{get as web_get, reader, upload};
use crate::jobs::wait_for_lock;
use crate::redeem::capture;
use crate::retention_settings::{admin_of, delete_setting, set_months};
use crate::serving::Running;
use crate::session::Up;
use crate::uploads::{Fail, Fx, With, decl, problem, sha_of};

/// The statements a pass can wait in, and the writers that wait for it.
const AUDIT: &str = "INSERT INTO audit_log";
const REMOVAL: &str = "WITH due AS ( SELECT retain_until";
const SHARED_LOCK: &str = "SELECT pg_advisory_xact_lock_shared(";
const CHANGE_LOCK: &str = "SELECT pg_advisory_xact_lock(";
/// The lock an event store takes of the job its report names.
const JOB_LOCK: &str = "SELECT state, finished_at IS NOT NULL";

/// The unlocked and the locked read of a job's mark.
const MARK_READ: &str = "SELECT details_removed_at IS NOT NULL FROM jobs";

const MONTHS: u32 = 48;
/// A job ID no tenant has a row of.
const UNKNOWN: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f";

fn report(jobs: u64, events: u64, events_without_job: u64, failure_details: u64) -> Report {
    Report {
        jobs,
        events,
        events_without_job,
        failure_details,
        ..NOTHING
    }
}

const NOTHING: Report = Report {
    jobs: 0,
    events: 0,
    events_without_job: 0,
    failure_details: 0,
    objects: 0,
    comm_log_requests: 0,
    datasets: 0,
    swept: 0,
    sweep_failures: 0,
    failed_tenants: 0,
};

/// Ends the job (keeping its state if it has ended) so that its date is `days` from today.
fn redate_sql(job: &str, days: i32) -> String {
    let finished = format!(
        "((((now() AT TIME ZONE 'UTC')::date + {days}) - interval '{MONTHS} months') \
          + interval '12 hours') AT TIME ZONE 'UTC'"
    );
    format!(
        "UPDATE jobs SET state = CASE WHEN finished_at IS NULL THEN 'failed' ELSE state END, \
             finished_at = {finished}, \
             retain_until = (now() AT TIME ZONE 'UTC')::date + {days} \
         WHERE id = '{job}'"
    )
}

/// Gives the job's tenant the setting, if it has none, and [`redate_sql`]s the job.
pub(crate) async fn due(fx: &Fx, job: &str, days: i32) {
    exec(
        &fx.u,
        format!(
            "INSERT INTO retention_settings (tenant_id, kind, months) \
             SELECT tenant_id, 'jobResult', {MONTHS} FROM jobs WHERE id = '{job}' \
             ON CONFLICT DO NOTHING; {}",
            redate_sql(job, days)
        ),
    )
    .await;
}

/// One pass over the fixture's database and store.
async fn swept_pass(fx: &Fx, limit: u32) -> Report {
    remove_expired(&fx.u.w.pool, Some(&*fx.wrap), limit)
        .await
        .unwrap()
}

struct Lab {
    u: Up,
    tenant: String,
}

impl Lab {
    /// A server whose delivery queue runs, with a registered agent and no retention setting.
    async fn bare() -> Lab {
        let u = Up::with_queue(2, Some(settings(LONG))).await;
        let tenant =
            u.w.sql(&format!(
                "SELECT tenant_id::text FROM agents WHERE id = '{}'",
                u.id
            ))
            .await;
        Lab { u, tenant }
    }

    /// [`Lab::bare`] with the setting.
    async fn new() -> Lab {
        let lab = Lab::bare().await;
        lab.exec(format!(
            "INSERT INTO retention_settings (tenant_id, kind, months) \
             VALUES ('{}', 'jobResult', {MONTHS})",
            lab.tenant
        ))
        .await;
        lab
    }

    fn pool(&self) -> &PgPool {
        &self.u.w.pool
    }

    async fn sql(&self, query: &str) -> String {
        self.u.w.sql(query).await
    }

    async fn exec(&self, query: String) {
        exec(&self.u, query).await;
    }

    async fn run(&self, limit: u32) -> Report {
        remove_expired(self.pool(), None, limit).await.unwrap()
    }

    /// The database's UTC date `days` from today.
    async fn day(&self, days: i32) -> String {
        self.sql(&format!(
            "SELECT ((now() AT TIME ZONE 'UTC')::date + {days})::text"
        ))
        .await
    }

    /// An open job of the lab's agent that no delivery touches.
    async fn open_job(&self) -> String {
        own_job(&self.u, &self.u.id, true).await
    }

    /// [`redate_sql`] on the lab's database.
    async fn redate(&self, job: &str, days: i32) {
        self.exec(redate_sql(job, days)).await;
    }

    /// An ended job dated `days` from today, with a failure detail.
    async fn ended(&self, days: i32) -> String {
        let job = self.open_job().await;
        self.redate(&job, days).await;
        self.exec(format!(
            "UPDATE jobs SET failure_detail = 'cable', failure_code = 'other', \
                 procedure_code = '7F' WHERE id = '{job}'"
        ))
        .await;
        job
    }

    /// A stored event of the lab's agent that names `job`, received so that its own date is
    /// `days` from today.
    async fn event(&self, job: Option<&str>, days: i32) -> i64 {
        let job = job.map_or_else(|| "NULL".to_owned(), |job| format!("'{job}'"));
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO agent_events (tenant_id, agent_id, seq, kind, job_id, body, received_at) \
             SELECT tenant_id, id, \
                 (SELECT coalesce(max(seq), 1000) + 1 FROM agent_events), 'jobState', {job}, 'x', \
                 ((((now() AT TIME ZONE 'UTC')::date + {days}) - interval '{MONTHS} months') \
                  + interval '12 hours') AT TIME ZONE 'UTC' \
             FROM agents WHERE id = '{}' RETURNING seq",
            self.u.id
        )))
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    /// Moves the receipt of every event that names `job` so that its date is `days` from today.
    async fn receive_at(&self, job: &str, days: i32) {
        self.exec(format!(
            "UPDATE agent_events SET received_at = \
                 ((((now() AT TIME ZONE 'UTC')::date + {days}) - interval '{MONTHS} months') \
                  + interval '12 hours') AT TIME ZONE 'UTC' WHERE job_id = '{job}'"
        ))
        .await;
    }

    async fn there(&self, seq: i64) -> bool {
        self.sql(&format!(
            "SELECT count(*) FROM agent_events WHERE seq = {seq}"
        ))
        .await
            == "1"
    }

    async fn events_of(&self, job: &str) -> u32 {
        self.sql(&format!(
            "SELECT count(*) FROM agent_events WHERE job_id = '{job}'"
        ))
        .await
        .parse()
        .unwrap()
    }

    /// `marked|failure detail` of the job.
    async fn marks(&self, job: &str) -> String {
        self.sql(&format!(
            "SELECT concat_ws('|', (details_removed_at IS NOT NULL)::text, \
                 coalesce(failure_detail, '-')) FROM jobs WHERE id = '{job}'"
        ))
        .await
    }

    /// The details of the removal's audit rows, oldest first.
    async fn removals(&self) -> Vec<Value> {
        let text = self
            .sql(
                "SELECT coalesce(json_agg(detail ORDER BY id), '[]')::text FROM audit_log \
                 WHERE action = 'retentionJobDetailsRemoved'",
            )
            .await;
        serde_json::from_str(&text).unwrap()
    }

    async fn connect(&self) -> Client {
        open(self.u.s.addr, &token(&self.u).await).await
    }

    async fn finish(self) {
        self.u.finish().await;
    }
}

const REMOVED: &str = "true|-";
const KEPT: &str = "false|cable";

fn removal(events: u64, without_job: u64, details: u64, oldest: &str, newest: &str) -> Value {
    json!({
        "events": events,
        "eventsWithoutJob": without_job,
        "failureDetails": details,
        "oldestRetainUntil": oldest,
        "newestRetainUntil": newest,
        "objects": 0,
        "commLogRequests": 0,
        "datasets": 0,
        "workRecords": 0,
        "annotations": 0,
    })
}

// A job's details, and an event of no job, are kept through the last day of their date and removed
// from the day after, whatever the session's time zone; an open job keeps its events however old
// they are.
#[tokio::test]
async fn details_are_removed_from_the_day_after_the_date_in_every_session_time_zone() {
    let lab = Lab::new().await;
    for zone in [
        "SET TIME ZONE 'Etc/GMT-14'",
        "SET TIME ZONE 'Etc/GMT+12'",
        "SET TIME ZONE 'UTC'",
    ] {
        let older = lab.ended(-400).await;
        let yesterday = lab.ended(-1).await;
        let today = lab.ended(0).await;
        let open = lab.open_job().await;
        for job in [&older, &yesterday, &today, &open] {
            lab.event(Some(job), -500).await;
        }
        let old = lab.event(None, -1).await;
        let due = lab.event(None, 0).await;
        let pool = zoned_pool(lab.pool(), zone).await;

        let done = remove_expired(&pool, None, 10).await.unwrap();
        pool.close().await;

        assert_eq!(done, report(2, 2, 1, 2), "{zone}");
        for (job, mark, events) in [
            (&older, REMOVED, 0),
            (&yesterday, REMOVED, 0),
            (&today, KEPT, 1),
            (&open, "false|-", 1),
        ] {
            assert_eq!(lab.marks(job).await, mark, "{zone}");
            assert_eq!(lab.events_of(job).await, events, "{zone}");
        }
        assert!(!lab.there(old).await, "{zone}");
        assert!(lab.there(due).await, "{zone}");
        lab.exec("DELETE FROM agent_events; DELETE FROM jobs".to_owned())
            .await;
    }
    lab.finish().await;
}

// Without a setting nothing is removed, however old: not after one was never made, and not after
// one was removed.
#[tokio::test]
async fn nothing_is_removed_for_a_tenant_without_a_setting() {
    let lab = Lab::bare().await;
    let admin = admin_of(&lab.u, &lab.tenant, "ada").await;
    let job = lab.open_job().await;
    lab.redate(&job, -400).await;
    lab.exec("UPDATE jobs SET retain_until = NULL, failure_detail = 'cable'".to_owned())
        .await;
    let seq = lab.event(Some(&job), -400).await;
    let lone = lab.event(None, -400).await;
    assert_eq!(lab.run(10).await, NOTHING);

    set_months(&lab.u, &admin, 1).await;
    let r = delete_setting(&lab.u, &admin).await;
    assert_eq!(r.status, 204, "{} {}", r.head, r.body);
    assert_eq!(lab.run(10).await, NOTHING);

    assert_eq!(lab.marks(&job).await, KEPT);
    assert!(lab.there(seq).await && lab.there(lone).await);
    assert_eq!(lab.removals().await, Vec::<Value>::new());
    lab.finish().await;
}

// A due job loses its events, whoever sent them, and its failure detail, and is marked; its codes,
// and everything of other jobs and of the other tenant under the same job ID, stay. The one audit
// row names no job, agent, operator or VIN, and a second pass does nothing.
#[tokio::test]
async fn a_due_jobs_events_and_detail_are_removed_and_nothing_else() {
    let lab = Lab::new().await;
    other_tenant(&lab.u).await;
    let due = lab.ended(-3).await;
    let later = lab.ended(3).await;
    for _ in 0..2 {
        lab.event(Some(&due), 10).await;
        lab.event(Some(&later), 10).await;
    }
    // Another agent's event that names the job: stored unapplied, and the job's all the same.
    let (other_agent, _) = crate::control::second_agent(&lab.u).await;
    lab.exec(format!(
        "UPDATE agent_events SET agent_id = '{other_agent}' \
         WHERE seq = (SELECT min(seq) FROM agent_events WHERE job_id = '{due}')"
    ))
    .await;
    lab.exec(format!(
        "INSERT INTO jobs SELECT n.* FROM jobs t, LATERAL jsonb_populate_record(NULL::jobs, \
             to_jsonb(t) || jsonb_build_object('tenant_id', '{OTHER_TENANT}')) n \
         WHERE t.id = '{due}'; \
         INSERT INTO agent_events (tenant_id, agent_id, seq, kind, job_id, body) \
         VALUES ('{OTHER_TENANT}', '{}', 1, 'jobState', '{due}', 'x')",
        lab.u.id
    ))
    .await;
    let others = format!(
        "SELECT concat_ws('|', \
             (SELECT string_agg(to_jsonb(j)::text, ',' ORDER BY j.tenant_id, j.id) FROM jobs j \
              WHERE NOT (j.id = '{due}' AND j.tenant_id = '{tenant}')), \
             (SELECT string_agg(e::text, ',' ORDER BY e::text) FROM agent_events e \
              WHERE e.job_id IS DISTINCT FROM '{due}' OR e.tenant_id <> '{tenant}'))",
        tenant = lab.tenant
    );
    let row = format!(
        "SELECT (to_jsonb(j) - 'failure_detail' - 'details_removed_at')::text FROM jobs j \
         WHERE id = '{due}' AND tenant_id = '{}'",
        lab.tenant
    );
    let (others_before, row_before) = (lab.sql(&others).await, lab.sql(&row).await);

    assert_eq!(lab.run(10).await, report(1, 2, 0, 1));

    assert_eq!(lab.sql(&others).await, others_before);
    assert_eq!(lab.sql(&row).await, row_before);
    assert_eq!(
        lab.sql(&format!(
            "SELECT count(*) FROM agent_events WHERE job_id = '{due}' AND tenant_id = '{}'",
            lab.tenant
        ))
        .await,
        "0"
    );
    let date = lab.day(-3).await;
    assert_eq!(lab.removals().await, vec![removal(2, 0, 1, &date, &date)]);
    assert_eq!(
        lab.sql(&format!(
            "SELECT count(*) FROM audit_log a JOIN jobs j ON j.tenant_id = a.tenant_id \
                 AND j.id = '{due}' AND j.details_removed_at = a.recorded_at \
             WHERE a.action = 'retentionJobDetailsRemoved' AND a.operator_id IS NULL \
                 AND a.agent_id IS NULL AND a.job_id IS NULL AND a.vin IS NULL"
        ))
        .await,
        "1"
    );
    let marked = format!(
        "SELECT details_removed_at::text FROM jobs WHERE id = '{due}' AND tenant_id = '{}'",
        lab.tenant
    );
    let mark = lab.sql(&marked).await;

    assert_eq!(lab.run(10).await, NOTHING);
    assert_eq!(lab.sql(&marked).await, mark);
    assert_eq!(lab.removals().await.len(), 1);
    lab.finish().await;
}

// The database holds that a marked job has ended and has no failure detail.
#[tokio::test]
async fn the_database_refuses_a_mark_on_an_open_job_or_beside_a_detail() {
    let lab = Lab::new().await;
    let job = lab.open_job().await;
    for columns in [
        "details_removed_at = now()",
        "details_removed_at = now(), state = 'failed', finished_at = now(), failure_detail = 'x'",
    ] {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET {columns} WHERE id = '{job}'"
        )))
        .execute(lab.pool())
        .await
        .unwrap_err();
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("23514"),
            "{columns}: {error}"
        );
    }
    lab.finish().await;
}

// Jobs with nothing to remove are marked, without an audit row, and do not keep the pass from the
// jobs behind them.
#[tokio::test]
async fn a_job_with_nothing_to_remove_is_marked_and_the_pass_goes_past_it() {
    let lab = Lab::new().await;
    let mut empty = Vec::new();
    for age in [9, 8, 7, 6] {
        let job = lab.open_job().await;
        lab.redate(&job, -age).await;
        empty.push(job);
    }
    assert_eq!(lab.run(2).await, report(4, 0, 0, 0));
    for job in &empty {
        assert_eq!(lab.marks(job).await, REMOVED);
    }
    assert_eq!(lab.removals().await, Vec::<Value>::new());

    let first = lab.open_job().await;
    lab.redate(&first, -9).await;
    let second = lab.open_job().await;
    lab.redate(&second, -8).await;
    let behind = lab.ended(-1).await;
    assert_eq!(lab.run(2).await, report(3, 0, 0, 1));
    assert_eq!(lab.marks(&behind).await, REMOVED);
    let date = lab.day(-1).await;
    assert_eq!(lab.removals().await, vec![removal(0, 0, 1, &date, &date)]);
    lab.finish().await;
}

// A transaction takes at most the limit, oldest date first, and the pass goes on while one was
// full: the jobs', then the receipt-dated events'.
#[tokio::test]
async fn jobs_and_receipt_dated_events_are_removed_in_batches_of_the_limit_oldest_first() {
    for (count, sizes) in [(3, vec![3]), (4, vec![3, 1]), (7, vec![3, 3, 1])] {
        let lab = Lab::new().await;
        // Made newest first, so that the order of insertion is not the order of removal.
        for age in 1..=count {
            lab.ended(-age).await;
            lab.event(None, -age).await;
        }
        let n = u64::from(count.unsigned_abs());
        assert_eq!(lab.run(3).await, report(n, 0, n, n), "{count}");
        let mut jobs = Vec::new();
        let mut events = Vec::new();
        let mut oldest = count;
        for size in sizes {
            let newest = oldest - size + 1;
            let (from, to) = (lab.day(-oldest).await, lab.day(-newest).await);
            let size_u = u64::from(size.unsigned_abs());
            jobs.push(removal(0, 0, size_u, &from, &to));
            events.push(removal(0, size_u, 0, &from, &to));
            oldest -= size;
        }
        jobs.extend(events);
        assert_eq!(lab.removals().await, jobs, "{count}");
        lab.finish().await;
    }
}

// The pass looks for rows before a bound on the end or the receipt: every one whose date has
// passed is before it, at the month ends too, where months added and taken away do not cancel.
#[tokio::test]
async fn the_bound_of_the_candidates_lets_every_passed_date_through() {
    let lab = Lab::new().await;
    for months in [1, 13, 48, 1200] {
        lab.exec(format!("UPDATE retention_settings SET months = {months}"))
            .await;
        // The instants are the first and last of each day around `months` before each today.
        let (due, outside): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH todays AS ( \
               SELECT d::date AS today FROM generate_series( \
                   timestamp '2028-02-01', '2028-03-31', '1 day') d \
               UNION ALL SELECT d::date FROM unnest(ARRAY['2027-02-28', '2027-03-28', \
                   '2027-03-29', '2027-03-30', '2027-03-31', '2027-04-30']) d), \
             t AS ( \
               SELECT today, {months} AS months, \
                   (((today - {months} * interval '1 month')::date + around)::timestamp + at) \
                       AT TIME ZONE 'UTC' AS instant \
               FROM todays, generate_series(-5, 5) around, \
                   (VALUES (interval '0'), (interval '23:59:59.999999')) x (at)) \
             SELECT count(*), count(*) FILTER (WHERE NOT instant < {BOUND_SQL}) \
             FROM t WHERE {DATE_SQL} < today"
        )))
        .bind(&lab.tenant)
        .fetch_one(lab.pool())
        .await
        .unwrap();
        assert!(due > 0, "{months}");
        assert_eq!(outside, 0, "{months} months: of {due} passed dates");
    }
    lab.finish().await;
}

// An event that no unmarked job holds is removed by the date of its receipt: one that names no
// job, a job the tenant has no row of, or a marked job. An event of a job that is not marked
// follows the job.
#[tokio::test]
async fn an_event_without_an_unmarked_job_is_dated_by_its_receipt() {
    let lab = Lab::new().await;
    let marked = lab.ended(-1).await;
    assert_eq!(lab.run(10).await, report(1, 0, 0, 1));
    let open = lab.open_job().await;
    let later = lab.ended(5).await;
    let mut gone = Vec::new();
    let mut kept = Vec::new();
    for job in [None, Some(UNKNOWN), Some(marked.as_str())] {
        gone.push(lab.event(job, -1).await);
        kept.push(lab.event(job, 0).await);
    }
    kept.push(lab.event(Some(&open), -900).await);
    kept.push(lab.event(Some(&later), -900).await);

    assert_eq!(lab.run(10).await, report(0, 0, 3, 0));

    for seq in gone {
        assert!(!lab.there(seq).await, "{seq}");
    }
    for seq in kept {
        assert!(lab.there(seq).await, "{seq}");
    }
    assert_eq!(lab.marks(&marked).await, REMOVED);
    let date = lab.day(-1).await;
    assert_eq!(
        lab.removals().await.last(),
        Some(&removal(0, 3, 0, &date, &date))
    );
    lab.finish().await;
}

// The date of a receipt is found as a job's date is: its UTC day plus the months, with a month
// end clamped.
#[tokio::test]
async fn the_date_of_a_receipt_clamps_a_month_end_as_a_jobs_does() {
    let lab = Lab::bare().await;
    lab.exec(format!(
        "INSERT INTO retention_settings (tenant_id, kind, months) \
         VALUES ('{}', 'jobResult', 1)",
        lab.tenant
    ))
    .await;
    for received in ["2023-01-28T23:59:59Z", "2023-01-31T23:59:59Z"] {
        let seq = lab.event(None, 0).await;
        lab.exec(format!(
            "UPDATE agent_events SET received_at = '{received}' WHERE seq = {seq}"
        ))
        .await;
    }
    assert_eq!(lab.run(10).await, report(0, 0, 2, 0));
    assert_eq!(
        lab.removals().await,
        vec![removal(0, 2, 0, "2023-02-28", "2023-02-28")]
    );
    lab.finish().await;
}

/// Ends the job at its deadline by one pass of the expiry.
async fn expire_at_deadline(lab: &Lab, job: &str) {
    lab.exec(format!(
        "UPDATE jobs SET start_deadline = now() - interval '1 second' WHERE id = '{job}'"
    ))
    .await;
    assert_eq!(server::job_expiry::expire(lab.pool()).await.unwrap(), 1);
}

/// Makes the ended job due and has the pass remove its details.
async fn removed(lab: &Lab, job: &str) {
    lab.redate(job, -1).await;
    assert_eq!(lab.run(10).await.jobs, 1);
    assert_eq!(lab.marks(job).await, REMOVED);
    assert_eq!(lab.events_of(job).await, 0);
}

/// `ended mark dated` of the job.
async fn standing(lab: &Lab, job: &str) -> String {
    lab.sql(&format!(
        "SELECT concat_ws('|', (finished_at IS NOT NULL)::text, \
             (details_removed_at IS NOT NULL)::text, (retain_until IS NOT NULL)::text) \
         FROM jobs WHERE id = '{job}'"
    ))
    .await
}

// A report that reopens a marked job, after a deadline end or after an agent's
// needsOnSiteRecovery, or that ends it again, a completion included, clears the mark, and the
// job's details are removed again at its new date.
#[tokio::test]
async fn a_report_that_reopens_or_ends_a_marked_job_clears_the_mark() {
    for (deadline, reopen, end) in [
        // A deadline end reopened, then ended.
        (true, Some("running"), "failed"),
        // An agent's recovery end reopened, then ended.
        (false, Some("running"), "completed"),
        // Each ended again without a reopen between.
        (false, None, "completed"),
        (false, None, "failed"),
        (true, None, "failed"),
    ] {
        let lab = Lab::new().await;
        let mut client = lab.connect().await;
        let job = lab.open_job().await;
        let mut seq = 0;
        if deadline {
            expire_at_deadline(&lab, &job).await;
        } else {
            seq += 1;
            say(&mut client, seq, &job, "needsOnSiteRecovery", "").await;
        }
        removed(&lab, &job).await;

        if let Some(state) = reopen {
            seq += 1;
            say(&mut client, seq, &job, state, "").await;
            assert_eq!(standing(&lab, &job).await, "false|false|false", "{end}");
            // The open job keeps the event that reopened it, however old.
            lab.receive_at(&job, -900).await;
            assert_eq!(lab.run(10).await, NOTHING);
            assert_eq!(lab.events_of(&job).await, 1);
        }
        seq += 1;
        say(&mut client, seq, &job, end, r#","detail":"again""#).await;
        assert_eq!(standing(&lab, &job).await, "true|false|true", "{end}");
        removed(&lab, &job).await;
        lab.finish().await;
    }
}

// A report that changes nothing of a marked job is stored and acknowledged, leaves the mark, and
// is removed by the date of its receipt. A repeat of a removed event is acknowledged with the
// cursor, which no removal moves, and nothing comes back.
#[tokio::test]
async fn a_late_event_of_a_marked_job_stays_until_its_receipt_date() {
    let lab = Lab::new().await;
    let mut client = lab.connect().await;
    let job = lab.open_job().await;
    say(&mut client, 1, &job, "completed", "").await;
    removed(&lab, &job).await;
    let cursor = "SELECT last_seq::text FROM agent_event_cursor";

    say(&mut client, 2, &job, "running", "").await;
    send(&mut client, &frame_of(1, &job, "completed", "")).await;
    assert_eq!(read_ack(&mut client).await, 2);
    assert_eq!(lab.events_of(&job).await, 1);
    assert_eq!(standing(&lab, &job).await, "true|true|true");
    assert_eq!(lab.run(10).await, NOTHING);
    assert_eq!(lab.events_of(&job).await, 1);

    lab.receive_at(&job, -1).await;
    assert_eq!(lab.run(10).await, report(0, 0, 1, 0));
    assert_eq!(lab.events_of(&job).await, 0);
    send(&mut client, &frame_of(2, &job, "running", "")).await;
    assert_eq!(read_ack(&mut client).await, 2);
    assert_eq!(lab.events_of(&job).await, 0);
    assert_eq!(lab.sql(cursor).await, "2");
    say(&mut client, 3, &job, "running", "").await;
    lab.finish().await;
}

// A report that arrives while a batch holds its job's row waits for the batch and then reads the
// marked job: one that ends a deadline-expired job clears the mark and keeps its event as the
// job's, and one about a job ended for good is ignored and its event dated by its receipt.
#[tokio::test]
async fn a_report_that_waits_for_a_batch_is_judged_against_the_marked_job() {
    for for_good in [false, true] {
        let lab = Lab::new().await;
        let mut client = lab.connect().await;
        let job = lab.open_job().await;
        let (seq, state) = if for_good {
            say(&mut client, 1, &job, "completed", "").await;
            (2, "completed")
        } else {
            expire_at_deadline(&lab, &job).await;
            (1, "failed")
        };
        lab.redate(&job, -1).await;
        // Something to remove, so that the batch waits at its audit row.
        lab.exec(format!(
            "UPDATE jobs SET failure_detail = 'cable' WHERE id = '{job}'"
        ))
        .await;
        let held = hold_audit_log(lab.pool()).await;

        let (done, ()) = tokio::join!(lab.run(10), async {
            wait_for_lock(&lab.u.w, AUDIT).await;
            send(
                &mut client,
                &frame_of(seq, &job, state, r#","detail":"again""#),
            )
            .await;
            wait_for_lock(&lab.u.w, JOB_LOCK).await;
            held.commit().await.unwrap();
        });
        assert_eq!(read_ack(&mut client).await, seq);

        assert_eq!(done.jobs, 1, "{state}");
        assert_eq!(lab.events_of(&job).await, 1, "{state}");
        if for_good {
            assert_eq!(standing(&lab, &job).await, "true|true|true");
            assert_eq!(lab.marks(&job).await, REMOVED);
            lab.receive_at(&job, -1).await;
            assert_eq!(lab.run(10).await, report(0, 0, 1, 0));
            assert_eq!(lab.events_of(&job).await, 0);
        } else {
            assert_eq!(standing(&lab, &job).await, "true|false|true");
            assert_eq!(lab.marks(&job).await, "false|again");
            lab.receive_at(&job, -900).await;
            assert_eq!(lab.run(10).await, NOTHING);
            assert_eq!(lab.events_of(&job).await, 1);
        }
        lab.finish().await;
    }
}

// A job or event row that another transaction holds is left without waiting; the next pass takes
// it.
#[tokio::test]
async fn a_held_row_is_left_for_the_next_pass() {
    let lab = Lab::new().await;
    let busy = lab.ended(-2).await;
    let free = lab.ended(-1).await;
    let held_event = lab.event(None, -2).await;
    let free_event = lab.event(None, -1).await;
    let held = hold(
        lab.pool(),
        &format!(
            "SELECT 1 FROM jobs WHERE id = '{busy}' FOR UPDATE; \
             SELECT 1 FROM agent_events WHERE seq = {held_event} FOR UPDATE"
        ),
    )
    .await;

    assert_eq!(lab.run(10).await, report(1, 0, 1, 1));
    assert_eq!(lab.marks(&busy).await, KEPT);
    assert_eq!(lab.marks(&free).await, REMOVED);
    assert!(lab.there(held_event).await);
    assert!(!lab.there(free_event).await);

    held.rollback().await.unwrap();
    assert_eq!(lab.run(10).await, report(1, 0, 1, 1));
    assert_eq!(lab.marks(&busy).await, REMOVED);
    lab.finish().await;
}

// Two passes at once take different jobs and do not wait for each other.
#[tokio::test]
async fn two_passes_at_once_take_different_jobs() {
    let lab = Lab::new().await;
    let mut jobs = Vec::new();
    for age in (1..=4).rev() {
        jobs.push(lab.ended(-age).await);
    }
    let seq = lab.event(Some(&jobs[0]), 10).await;
    // The first pass takes the two oldest jobs and waits to delete the first one's event.
    let held = hold(
        lab.pool(),
        &format!("SELECT 1 FROM agent_events WHERE seq = {seq} FOR UPDATE"),
    )
    .await;
    let (first, ()) = tokio::join!(lab.run(2), async {
        wait_for_lock(&lab.u.w, REMOVAL).await;
        assert_eq!(lab.run(2).await, report(2, 0, 0, 2));
        assert_eq!(lab.marks(&jobs[2]).await, REMOVED);
        assert_eq!(lab.marks(&jobs[3]).await, REMOVED);
        held.commit().await.unwrap();
    });
    assert_eq!(first, report(2, 1, 0, 2));
    let details: u64 = lab
        .removals()
        .await
        .iter()
        .map(|detail| detail["failureDetails"].as_u64().unwrap())
        .sum();
    assert_eq!(details, 4);
    lab.finish().await;
}

// A change of the setting waits for a batch, and what the batch removed stays removed and marked;
// a batch that waits for a change judges the dates the change committed.
#[tokio::test]
async fn a_batch_and_a_change_of_the_setting_take_turns() {
    let lab = Lab::new().await;
    let admin = admin_of(&lab.u, &lab.tenant, "ada").await;
    let job = lab.ended(-1).await;
    let held = hold_audit_log(lab.pool()).await;
    let (done, ()) = tokio::join!(lab.run(10), async {
        wait_for_lock(&lab.u.w, AUDIT).await;
        tokio::join!(set_months(&lab.u, &admin, 1200), async {
            wait_for_lock(&lab.u.w, CHANGE_LOCK).await;
            held.commit().await.unwrap();
        });
    });
    assert_eq!(done, report(1, 0, 0, 1));
    assert_eq!(lab.marks(&job).await, REMOVED);
    assert_eq!(
        lab.sql("SELECT (retain_until > now())::text FROM jobs")
            .await,
        "true"
    );
    assert_eq!(lab.run(10).await, NOTHING);

    set_months(&lab.u, &admin, MONTHS).await;
    let second = lab.ended(-1).await;
    let mut held = hold(
        lab.pool(),
        &format!(
            "SELECT pg_advisory_xact_lock(hashtextextended('retentionSetting/{}', 0))",
            lab.tenant
        ),
    )
    .await;
    let (done, ()) = tokio::join!(lab.run(10), async {
        wait_for_lock(&lab.u.w, SHARED_LOCK).await;
        sqlx::query("UPDATE jobs SET retain_until = '2100-01-01' WHERE id = $1::uuid")
            .bind(&second)
            .execute(&mut *held)
            .await
            .unwrap();
        held.commit().await.unwrap();
    });
    assert_eq!(done, NOTHING);
    assert_eq!(lab.marks(&second).await, KEPT);
    lab.finish().await;
}

/// Refuses every change of `table` that `event` names on the rows `condition` holds for.
async fn refuse(lab: &Lab, table: &str, event: &str, condition: &str) {
    lab.exec(format!(
        "CREATE OR REPLACE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE {event} ON {table} FOR EACH ROW \
             WHEN ({condition}) EXECUTE FUNCTION refuse()"
    ))
    .await;
}

// A batch that fails is undone whole and ends its tenant's part; the earlier batches stay, and the
// other tenant's part is done.
#[tokio::test]
async fn a_failed_batch_is_undone_whole_and_ends_only_its_tenants_part() {
    let lab = Lab::new().await;
    other_tenant(&lab.u).await;
    let mut jobs = Vec::new();
    for age in (1..=5).rev() {
        let job = lab.ended(-age).await;
        lab.event(Some(&job), 10).await;
        jobs.push(job);
    }
    let lone = lab.event(None, -1).await;
    // The other tenant, whose ID sorts first, has a job of its own that fails.
    lab.exec(format!(
        "INSERT INTO retention_settings (tenant_id, kind, months) \
         VALUES ('{OTHER_TENANT}', 'jobResult', {MONTHS}); \
         INSERT INTO jobs SELECT n.* FROM jobs t, LATERAL jsonb_populate_record(NULL::jobs, \
             to_jsonb(t) || jsonb_build_object('tenant_id', '{OTHER_TENANT}')) n \
         WHERE t.id = '{}'",
        jobs[0]
    ))
    .await;
    refuse(
        &lab,
        "jobs",
        "UPDATE",
        &format!("OLD.tenant_id = '{OTHER_TENANT}' OR OLD.id = '{}'", jobs[3]),
    )
    .await;
    let failed = |jobs, events, failure_details, failed_tenants| Report {
        jobs,
        events,
        events_without_job: 0,
        failure_details,
        failed_tenants,
        ..NOTHING
    };

    // The other tenant's copy of the first job fails; this tenant's second batch does too, and
    // its receipt-dated events are not reached.
    assert_eq!(lab.run(2).await, failed(2, 2, 2, 2));

    for (at, job) in jobs.iter().enumerate() {
        let mark = if at < 2 { REMOVED } else { KEPT };
        assert_eq!(
            lab.sql(&format!(
                "SELECT concat_ws('|', (details_removed_at IS NOT NULL)::text, \
                     coalesce(failure_detail, '-')) FROM jobs \
                 WHERE id = '{job}' AND tenant_id = '{}'",
                lab.tenant
            ))
            .await,
            mark,
            "{at}"
        );
    }
    assert_eq!(lab.events_of(&jobs[2]).await, 1);
    assert!(lab.there(lone).await);
    assert_eq!(lab.removals().await.len(), 1);

    lab.exec("DROP TRIGGER refuse ON jobs".to_owned()).await;
    assert_eq!(lab.run(2).await, report(4, 3, 1, 4));
    lab.finish().await;
}

// A failed batch of receipt-dated events leaves the job batches of its tenant committed.
#[tokio::test]
async fn a_failed_receipt_batch_leaves_the_job_batches() {
    let lab = Lab::new().await;
    let job = lab.ended(-1).await;
    let lone = lab.event(None, -1).await;
    refuse(&lab, "agent_events", "DELETE", "OLD.job_id IS NULL").await;

    let done = lab.run(10).await;

    assert_eq!(
        done,
        Report {
            failed_tenants: 1,
            ..report(1, 0, 0, 1)
        }
    );
    assert_eq!(lab.marks(&job).await, REMOVED);
    assert!(lab.there(lone).await);
    assert_eq!(lab.removals().await.len(), 1);
    lab.finish().await;
}

// The dataset pass and this one, on one job: the one that comes second leaves the job without
// waiting. This pass takes a job's dataset with the rest; behind the dataset pass it takes the job
// later. Both marks are set either way.
#[tokio::test]
async fn the_dataset_pass_and_this_one_leave_each_others_job() {
    for datasets_first in [false, true] {
        let lab = crate::work_records::Lab::new().await;
        let owner = dataset(&lab, -1).await;
        let pool = &lab.u.w.pool;
        exec(
            &lab.u,
            format!(
                "INSERT INTO retention_settings (tenant_id, kind, months) \
                 SELECT tenant_id, 'jobResult', 1 FROM agents LIMIT 1; \
                 UPDATE jobs SET state = 'failed', finished_at = '2000-01-01Z', \
                     retain_until = '2000-02-01', failure_detail = 'cable' \
                 FROM datasets d WHERE d.id = '{owner}' AND jobs.id = d.job_id"
            ),
        )
        .await;
        let datasets = async || {
            server::dataset_retention::remove_expired(pool, 10)
                .await
                .unwrap()
                .datasets
        };
        let jobs = async || remove_expired(pool, None, 10).await.unwrap().jobs;
        let held = hold_audit_log(pool).await;
        if datasets_first {
            let (first, ()) = tokio::join!(datasets(), async {
                wait_for_lock(&lab.u.w, AUDIT).await;
                assert_eq!(jobs().await, 0);
                held.commit().await.unwrap();
            });
            assert_eq!((first, jobs().await), (1, 1));
        } else {
            let (first, ()) = tokio::join!(jobs(), async {
                wait_for_lock(&lab.u.w, AUDIT).await;
                assert_eq!(datasets().await, 0);
                held.commit().await.unwrap();
            });
            // The job's batch took the dataset with the rest.
            assert_eq!((first, datasets().await), (1, 0));
        }
        assert_eq!(
            lab.u
                .w
                .sql(
                    "SELECT count(*) FROM jobs WHERE details_removed_at IS NOT NULL \
                     AND dataset_removed_at IS NOT NULL AND dataset_id IS NULL"
                )
                .await,
            "1"
        );
        lab.u.finish().await;
    }
}

// The task passes as the server starts, without waiting for its period; a failing pass is warned
// about once and tried again at every tick.
#[tokio::test]
async fn the_task_passes_at_the_start_tries_again_and_warns_once() {
    let (log, _guard) = capture();
    let lab = Lab::new().await;
    let job = lab.ended(-1).await;
    refuse(&lab, "jobs", "UPDATE", "true").await;
    let (passes, failures) = Default::default();
    let tuned = task(Duration::from_millis(50), &passes, &failures);
    let server = server_with(&lab.u.w, |server| server.with_job_retention(tuned)).await;
    until_at_least(&failures, 3, "no retry").await;
    assert_eq!(lab.marks(&job).await, KEPT);
    assert_eq!(
        log.text()
            .matches("a batch of expired job details was not removed")
            .count(),
        1,
        "{}",
        log.text()
    );
    lab.exec("DROP TRIGGER refuse ON jobs".to_owned()).await;
    until_at_least(&passes, 1, "no pass after the failures").await;
    assert_eq!(lab.marks(&job).await, REMOVED);
    server.finish().await;

    let next = lab.ended(-1).await;
    let (passes, failures) = Default::default();
    let tuned = task(Duration::from_secs(3600), &passes, &failures);
    let server = server_with(&lab.u.w, |server| server.with_job_retention(tuned)).await;
    until_at_least(&passes, 1, "no pass at the start").await;
    assert_eq!(lab.marks(&next).await, REMOVED);
    server.finish().await;
    lab.finish().await;
}

// The task logs a pass that removed something, and not one that only marked jobs.
#[tokio::test]
async fn the_task_logs_a_removal_and_not_a_pass_that_only_marked() {
    const REMOVED_LOG: &str = "expired job details were removed";
    let (log, _guard) = capture();
    let lab = Lab::new().await;
    let empty = lab.open_job().await;
    lab.redate(&empty, -1).await;
    for (job, logged) in [(Some(empty), 0), (None, 1)] {
        let job = match job {
            Some(job) => job,
            None => lab.ended(-1).await,
        };
        let (passes, failures) = Default::default();
        let tuned = task(Duration::from_secs(3600), &passes, &failures);
        let server = server_with(&lab.u.w, |server| server.with_job_retention(tuned)).await;
        until_at_least(&passes, 1, "no pass").await;
        assert_eq!(lab.marks(&job).await, REMOVED);
        assert_eq!(
            log.text().matches(REMOVED_LOG).count(),
            logged,
            "{}",
            log.text()
        );
        server.finish().await;
    }
    lab.finish().await;
}

// A stop ends a pass that waits inside a statement, and its batch rolls back.
#[tokio::test]
async fn a_stop_during_a_batch_rolls_it_back() {
    let lab = Lab::new().await;
    let job = lab.ended(-1).await;
    let seq = lab.event(Some(&job), 10).await;
    let held: Transaction<'static, Postgres> = hold_audit_log(lab.pool()).await;
    let (passes, failures) = Default::default();
    let tuned = task(Duration::from_secs(3600), &passes, &failures);
    let server = server_with(&lab.u.w, |server| server.with_job_retention(tuned)).await;
    wait_for_lock(&lab.u.w, AUDIT).await;
    server.finish().await;
    held.commit().await.unwrap();
    assert_eq!(lab.marks(&job).await, KEPT);
    assert!(lab.there(seq).await);
    assert_eq!(lab.removals().await, Vec::<Value>::new());
    assert_eq!(passes.load(Ordering::Relaxed), 0);
    // The pass the stop cut off is not counted as a failure.
    assert_eq!(failures.load(Ordering::Relaxed), 0);
    lab.finish().await;
}

/// The store keys of the job's rows, joined.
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

/// `objects|requests|datasets` of the job, the objects by state.
async fn held_of(fx: &Fx, job: &str) -> String {
    fx.sql(&format!(
        "SELECT concat_ws('|', \
             (SELECT coalesce(string_agg(state, ',' ORDER BY state), '-') FROM job_objects \
              WHERE job_id = '{job}'), \
             (SELECT count(*) FROM comm_log_requests WHERE job_id = '{job}'), \
             (SELECT count(*) FROM datasets WHERE job_id = '{job}'))"
    ))
    .await
}

// A due job's objects, in the database and in the store, its log requests and its dataset go with
// its events; another job keeps all of its own. What was removed reads as absent.
#[tokio::test]
async fn a_due_jobs_objects_requests_and_dataset_are_removed_with_the_rest() {
    let mut lab = crate::datasets::Lab::new().await;
    let rita = reader(&lab.fx).await;
    let gone = lab.job().await;
    let kept = lab.job().await;
    for job in [&gone, &kept] {
        upload(&lab.fx, job, "result", &good()).await;
        lab.report(job, "completed").await;
        lab.fx
            .comm_log_request(job, 1, &lab.fx.u.id, "accepted")
            .await;
        upload(&lab.fx, job, "commLog", b"log").await;
    }
    lab.fx
        .row(&gone, 2, "result", 10, "failed", PART_BYTES)
        .await;
    let dataset = lab.dataset(&gone).await;
    due(&lab.fx, &gone, -1).await;
    due(&lab.fx, &kept, 1).await;
    let (gone_keys, kept_keys) = (keys_of(&lab.fx, &gone).await, keys_of(&lab.fx, &kept).await);
    assert_eq!((gone_keys.len(), kept_keys.len()), (3, 2));

    assert_eq!(
        swept_pass(&lab.fx, 10).await,
        Report {
            jobs: 1,
            events: 1,
            objects: 3,
            comm_log_requests: 1,
            datasets: 1,
            swept: 3,
            ..NOTHING
        }
    );

    assert_eq!(held_of(&lab.fx, &gone).await, "-|0|0");
    assert_eq!(held_of(&lab.fx, &kept).await, "finished,finished|1|1");
    for key in &gone_keys {
        let got = lab.fx.wrap.get(key).await.map(|body| body.length);
        assert!(matches!(got, Err(StoreError::NotFound)), "{got:?}");
    }
    for key in &kept_keys {
        lab.fx.wrap.get(key).await.map(|body| body.length).unwrap();
    }
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT concat_ws('|', dataset_id IS NULL, dataset_removed_at IS NOT NULL, \
                     details_removed_at IS NOT NULL) FROM jobs WHERE id = '{gone}'"
            ))
            .await,
        "t|t|t"
    );
    let audit = lab
        .fx
        .sql("SELECT detail::text FROM audit_log WHERE action = 'retentionJobDetailsRemoved'")
        .await;
    let audit: Value = serde_json::from_str(&audit).unwrap();
    for (member, count) in [
        ("events", 1),
        ("objects", 3),
        ("commLogRequests", 1),
        ("datasets", 1),
        ("workRecords", 0),
        ("annotations", 0),
    ] {
        assert_eq!(audit[member], count, "{member}: {audit}");
    }

    let cookie = Some(rita.cookie.as_str());
    let r = web_get(&lab.fx, &format!("{}/result", path(&gone)), cookie).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    assert!(r.body.contains("RESULT_NOT_AVAILABLE"), "{}", r.body);
    let r = web_get(&lab.fx, &format!("{}/comm-logs", path(&gone)), cookie).await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (200, r#"{"commLogs":[]}"#),
        "{}",
        r.head
    );
    let r = web_get(&lab.fx, &format!("{}/comm-logs/1", path(&gone)), cookie).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    assert!(r.body.contains("COMM_LOG_NOT_AVAILABLE"), "{}", r.body);
    let r = web_get(&lab.fx, &dataset_path(&dataset), cookie).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    let document = job_document(&lab.fx, &rita, &gone).await;
    assert!(document.get("retainUntil").is_none(), "{document}");
    assert!(document.get("datasetId").is_none(), "{document}");
    assert!(document.get("datasetRemovedAt").is_some(), "{document}");

    assert_eq!(swept_pass(&lab.fx, 10).await, NOTHING);
    lab.finish().await;
}

// The rows are marked before the store is called: without a store, and while the store fails, they
// stay and read as absent, and a later pass removes them, with or without a setting. A store that
// keeps failing ends the pass's sweeping after three, and a key that does not parse is left.
#[tokio::test]
async fn an_object_not_yet_deleted_keeps_its_row_until_a_later_pass_deletes_it() {
    let (log, _guard) = capture();
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    for generation in 1..=5 {
        fx.row(&job, generation, "result", 10, "finished", PART_BYTES)
            .await;
    }
    due(&fx, &job, -1).await;

    // As after a stop between the batch's commit and the first store call.
    let done = remove_expired(&fx.u.w.pool, None, 10).await.unwrap();
    assert_eq!(
        done,
        Report {
            jobs: 1,
            objects: 5,
            ..NOTHING
        }
    );
    let rows = "removing,removing,removing,removing,removing|0|0";
    assert_eq!(held_of(&fx, &job).await, rows);
    exec(&fx.u, "DELETE FROM retention_settings".to_owned()).await;

    let keys = keys_of(&fx, &job).await;
    fx.wrap.fail_delete(Some(Fail::Io));
    let failed = Report {
        sweep_failures: 3,
        ..NOTHING
    };
    assert_eq!(swept_pass(&fx, 10).await, failed);
    assert_eq!(fx.wrap.deleted().len(), 3);
    assert_eq!(held_of(&fx, &job).await, rows);
    let text = log.text();
    assert!(text.contains("was not deleted"), "{text}");
    assert!(
        keys.iter().all(|key| !text.contains(key.as_str())),
        "{text}"
    );

    fx.wrap.fail_delete(None);
    exec(
        &fx.u,
        "UPDATE job_objects SET storage_key = repeat('x', 36) WHERE generation = 1".to_owned(),
    )
    .await;
    let done = swept_pass(&fx, 10).await;
    assert_eq!(
        done,
        Report {
            swept: 4,
            sweep_failures: 1,
            ..NOTHING
        }
    );
    assert_eq!(held_of(&fx, &job).await, "removing|0|0");

    // More rows than one read of the sweep takes.
    exec(
        &fx.u,
        format!(
            "INSERT INTO job_objects (tenant_id, id, job_id, generation, kind, agent_id, \
                 storage_key, upload_id, part_bytes, size_bytes, digest, state) \
             SELECT tenant_id, gen_random_uuid(), id, n, 'result', agent_id, \
                 gen_random_uuid()::text, 'u', 1, 1, repeat('ab', 32), 'removing' \
             FROM jobs, generate_series(10, 1210) n WHERE id = '{job}'"
        ),
    )
    .await;
    let done = swept_pass(&fx, 10).await;
    assert_eq!((done.swept, done.sweep_failures), (1201, 1));
    fx.finish().await;
}

// An upload begun more than a day ago and never completed is given up with the job; a younger one,
// and one being completed however old, hold their job back, which does not keep the pass from the
// jobs behind it.
#[tokio::test]
async fn an_unfinished_upload_holds_its_job_back_until_it_is_a_day_old() {
    let fx = Fx::new(With::Fake).await;
    let mut jobs = Vec::new();
    for (days, state, hours) in [
        (-9, "open", 23),
        (-8, "completing", 720),
        (-7, "open", 25),
        (-6, "finished", 0),
    ] {
        let job = fx.job().await;
        let id = fx.row(&job, 1, "result", 10, state, PART_BYTES).await;
        exec(
            &fx.u,
            format!(
                "UPDATE job_objects SET created_at = now() - interval '{hours} hours' \
                 WHERE id = '{id}'"
            ),
        )
        .await;
        due(&fx, &job, days).await;
        jobs.push(job);
    }

    let done = swept_pass(&fx, 3).await;
    assert_eq!(
        done,
        Report {
            jobs: 2,
            objects: 2,
            swept: 2,
            ..NOTHING
        }
    );
    for (job, held) in jobs
        .iter()
        .zip(["open|0|0", "completing|0|0", "-|0|0", "-|0|0"])
    {
        assert_eq!(held_of(&fx, job).await, held);
    }
    fx.finish().await;
}

// No upload is admitted for a marked job, and one is again once a report has cleared the mark.
#[tokio::test]
async fn a_begin_for_a_marked_job_is_refused_until_the_mark_is_cleared() {
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    due(&fx, &job, -1).await;
    assert_eq!(swept_pass(&fx, 10).await.jobs, 1);
    let body = decl(&job, 1, "result", 3, &sha_of(b"abc"));

    let r = fx.begin(&body).await;
    problem(&r, 404, "marked");
    assert_eq!(fx.wrap.calls()[0], 0, "the store was not called");

    exec(
        &fx.u,
        format!("UPDATE jobs SET details_removed_at = NULL WHERE id = '{job}'"),
    )
    .await;
    let r = fx.begin(&body).await;
    assert_eq!(r.status, 201, "{} {}", r.head, r.body);
    fx.finish().await;
}

// A begin that looked at the job before the pass marked it waits for the pass at its insert, adds
// no row and aborts its upload.
#[tokio::test]
async fn a_begin_that_meets_the_pass_adds_nothing_to_the_marked_job() {
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    due(&fx, &job, -1).await;
    exec(
        &fx.u,
        format!("UPDATE jobs SET failure_detail = 'cable' WHERE id = '{job}'"),
    )
    .await;
    let body = decl(&job, 1, "result", 3, &sha_of(b"abc"));

    let held = hold_audit_log(&fx.u.w.pool).await;
    let (done, r) = tokio::join!(swept_pass(&fx, 10), async {
        wait_for_lock(&fx.u.w, AUDIT).await;
        let (r, ()) = tokio::join!(fx.begin(&body), async {
            wait_for_lock(&fx.u.w, MARK_READ).await;
            held.commit().await.unwrap();
        });
        r
    });

    assert_eq!(done.jobs, 1);
    problem(&r, 404, "marked meanwhile");
    assert_eq!(held_of(&fx, &job).await, "-|0|0");
    assert_eq!(fx.wrap.issued().len(), 1);
    assert_eq!(fx.wrap.deleted(), fx.wrap.issued());
    fx.finish().await;
}

// An upload the pass takes while a request to complete it is on its way is answered as unknown,
// without a call of the store, as are the routes that read its row.
#[tokio::test]
async fn an_upload_being_removed_is_unknown_to_its_agent() {
    let pause = Pause::new();
    let fx = Fx::tuned(With::Fake, |backend| backend.with_pause(Arc::clone(&pause))).await;
    let job = fx.job().await;
    let id = fx.row(&job, 1, "result", 10, "open", PART_BYTES).await;

    let (r, ()) = tokio::join!(fx.complete(&id), async {
        pause.entered().await;
        exec(
            &fx.u,
            "UPDATE job_objects SET state = 'removing'".to_owned(),
        )
        .await;
        pause.release();
    });

    problem(&r, 404, "complete across the removal");
    for r in [fx.complete(&id).await, fx.part(&id, "1").await] {
        problem(&r, 404, "a removing row");
    }
    assert_eq!(fx.wrap.completes(), 0);
    fx.finish().await;
}

// A read that found the row before the pass removed it, and the store after, answers as for what
// was never there.
#[tokio::test]
async fn a_read_that_straddles_the_removal_is_404() {
    let mut lab = crate::datasets::Lab::new().await;
    let rita = reader(&lab.fx).await;
    let cookie = Some(rita.cookie.as_str());
    for read_dataset in [false, true] {
        let job = lab.job().await;
        upload(&lab.fx, &job, "result", &good()).await;
        lab.report(&job, "completed").await;
        let target = if read_dataset {
            dataset_path(&lab.dataset(&job).await)
        } else {
            format!("{}/result", path(&job))
        };
        due(&lab.fx, &job, -1).await;
        let hold = lab.fx.wrap.hold_gets();

        let (r, ()) = tokio::join!(web_get(&lab.fx, &target, cookie), async {
            hold.entered().await;
            assert_eq!(swept_pass(&lab.fx, 10).await.swept, 1);
            hold.release();
        });

        assert_eq!(r.status, 404, "{read_dataset}: {} {}", r.head, r.body);
    }
    lab.finish().await;
}

// The pass waits for a dataset another transaction holds instead of leaving its job, so that it
// makes progress when the dataset pass holds the datasets of the jobs it has; that pass leaves them.
// The work records and annotations that go with a dataset are counted, and its change-feed rows go.
#[tokio::test]
async fn the_pass_waits_for_a_held_dataset_and_counts_what_goes_with_it() {
    let lab = crate::work_records::Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let record = crate::work_records::record_id(1);
    let request = crate::work_records::request_body(&record, crate::work_records::TEMPLATE, 1);
    crate::work_records::made(&lab.post(&lab.alice, &owner, &request).await, 201);
    let note = crate::annotations::body(1);
    let r = crate::annotations::add(&lab, &lab.alice, &owner, &note).await;
    assert_eq!(r.status, 201, "{} {}", r.head, r.body);
    let job = lab
        .u
        .w
        .sql(&format!(
            "SELECT job_id::text FROM datasets WHERE id = '{owner}'"
        ))
        .await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO retention_settings (tenant_id, kind, months) \
             SELECT tenant_id, 'jobResult', {MONTHS} FROM agents LIMIT 1; {}",
            redate_sql(&job, -1)
        ),
    )
    .await;
    let pool = &lab.u.w.pool;
    let changes = format!("change_feed WHERE dataset_id = '{owner}'");
    assert_eq!(lab.count(&changes).await, "2");

    let held = hold(pool, "SELECT 1 FROM datasets FOR UPDATE").await;
    let (done, ()) = tokio::join!(remove_expired(pool, None, 10), async {
        wait_for_lock(&lab.u.w, "SELECT id::text FROM datasets").await;
        let other = server::dataset_retention::remove_expired(pool, 10)
            .await
            .unwrap();
        assert_eq!(other.datasets, 0);
        held.commit().await.unwrap();
    });

    let done = done.unwrap();
    assert_eq!((done.jobs, done.datasets), (1, 1));
    let audit = lab
        .u
        .w
        .sql("SELECT detail::text FROM audit_log WHERE action = 'retentionJobDetailsRemoved'")
        .await;
    let audit: Value = serde_json::from_str(&audit).unwrap();
    assert_eq!(
        (
            &audit["datasets"],
            &audit["workRecords"],
            &audit["annotations"]
        ),
        (&json!(1), &json!(1), &json!(1)),
        "{audit}"
    );
    assert_eq!(lab.count(&changes).await, "0");
    lab.u.finish().await;
}

// The server's own task deletes what waits in the server's store.
#[tokio::test]
async fn the_task_of_a_server_with_a_store_sweeps_it() {
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    fx.row(&job, 1, "result", 10, "finished", PART_BYTES).await;
    exec(
        &fx.u,
        "UPDATE job_objects SET state = 'removing', finished_at = NULL".to_owned(),
    )
    .await;
    let (passes, failures) = Default::default();
    let store = Arc::clone(&fx.wrap) as Arc<dyn MultipartStore>;
    let http = Http {
        port: 0,
        shutdown_grace_secs: 8,
    };
    let server = Server::bind_with_store(
        &http,
        fx.u.w.pg.pool_connected().await,
        Arc::clone(&fx.u.w.key),
        Backend::new(Some(store)),
    )
    .await
    .unwrap();
    let server = Running::spawn(server.with_job_retention(task(
        Duration::from_millis(50),
        &passes,
        &failures,
    )));

    until_at_least(&passes, 1, "no pass").await;

    assert_eq!(held_of(&fx, &job).await, "-|0|0");
    assert_eq!(fx.wrap.deleted().len(), 1);
    server.finish().await;
    fx.finish().await;
}

// A `removing` row holds neither the slot nor a place under its cap: a job that was marked and then
// reopened starts the upload again while the old rows wait.
#[tokio::test]
async fn a_row_being_removed_does_not_hold_its_slot() {
    let fx = Fx::new(With::Fake).await;
    let reopened = fx.job().await;
    fx.row(&reopened, 1, "result", 10, "finished", PART_BYTES)
        .await;
    due(&fx, &reopened, -1).await;
    let done = remove_expired(&fx.u.w.pool, None, 10).await.unwrap();
    assert_eq!((done.jobs, done.objects), (1, 1));
    exec(
        &fx.u,
        format!("UPDATE jobs SET details_removed_at = NULL WHERE id = '{reopened}'"),
    )
    .await;
    let full = fx.job().await;
    for _ in 0..MAX_UPLOADS {
        fx.row(&full, 1, "result", 10, "removing", PART_BYTES).await;
    }

    for (job, held) in [(reopened, "1 row"), (full, "a full slot")] {
        let r = fx.begin(&decl(&job, 1, "result", 3, &sha_of(b"abc"))).await;
        assert_eq!(r.status, 201, "{held}: {} {}", r.head, r.body);
    }
    fx.finish().await;
}

// The document of a marked job shows no date, also when a change of the setting moves the date past
// today; with the mark cleared it shows again.
#[tokio::test]
async fn a_marked_jobs_document_shows_no_retention_date() {
    let lab = Lab::new().await;
    let admin = admin_of(&lab.u, &lab.tenant, "ada").await;
    let rita = who(&lab.u, "rita", &[]).await;
    allow(&lab.u, &rita).await;
    let job = lab.ended(-1).await;
    assert_eq!(lab.run(10).await.jobs, 1);

    set_months(&lab.u, &admin, MONTHS + 12).await;

    let date = lab
        .sql(&format!(
            "SELECT retain_until::text FROM jobs WHERE id = '{job}'"
        ))
        .await;
    assert!(date > lab.day(0).await, "the change moved the date: {date}");
    let document = read_job(&lab.u, &rita, &job).await;
    assert!(document.get("retainUntil").is_none(), "{document}");
    lab.exec(format!(
        "UPDATE jobs SET details_removed_at = NULL WHERE id = '{job}'"
    ))
    .await;
    let document = read_job(&lab.u, &rita, &job).await;
    assert_eq!(document["retainUntil"], date.as_str(), "{document}");
    lab.finish().await;
}

// Objects the store refuses every time, first in the sweep's order, do not keep the passes from the
// rows behind them: the next pass goes on after the last row tried.
#[tokio::test]
async fn refused_objects_do_not_keep_the_sweep_from_the_rows_behind_them() {
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    for _ in 0..5 {
        fx.row(&job, 1, "result", 10, "removing", PART_BYTES).await;
    }
    let keys: Vec<String> = fx
        .sql("SELECT string_agg(storage_key, ',' ORDER BY tenant_id, id) FROM job_objects")
        .await
        .split(',')
        .map(str::to_owned)
        .collect();
    fx.wrap.refuse_deletes_of(&keys[..3]);
    let cursor = SweepCursor::default();
    let sweep = async || {
        remove_expired_from(&fx.u.w.pool, Some(&*fx.wrap), &cursor, 10)
            .await
            .unwrap()
    };
    let left = async || {
        fx.sql("SELECT string_agg(storage_key, ',' ORDER BY tenant_id, id) FROM job_objects")
            .await
    };

    let first = sweep().await;
    assert_eq!((first.swept, first.sweep_failures), (0, 3));
    let second = sweep().await;
    assert_eq!((second.swept, second.sweep_failures), (2, 3));
    assert_eq!(left().await, keys[..3].join(","));

    // Round again, the refused rows are still tried.
    fx.wrap.refuse_deletes_of(&[]);
    assert_eq!(sweep().await.swept, 3);
    fx.finish().await;
}

// The batch and the request task's expiry lock the request rows they write in the order of their
// keys, whatever order the rows were written in, so that they cannot deadlock.
#[tokio::test]
async fn request_rows_are_locked_in_the_order_of_their_keys() {
    for expiry in [false, true] {
        let fx = Fx::new(With::Fake).await;
        let job = fx.job().await;
        for generation in [2, 1] {
            fx.comm_log_request(&job, generation, &fx.u.id, "requested")
                .await;
        }
        // The later key is written last to first, so that a scan of the table meets it first.
        for generation in [2, 1] {
            exec(
                &fx.u,
                format!(
                    "UPDATE comm_log_requests SET requested_at = now() - interval '2 days' \
                     WHERE generation = {generation}"
                ),
            )
            .await;
        }
        due(&fx, &job, -1).await;
        let pool = &fx.u.w.pool;
        let held = hold(
            pool,
            "SELECT 1 FROM comm_log_requests WHERE generation = 2 FOR UPDATE",
        )
        .await;
        let probe = async |prefix: &str| {
            wait_for_lock(&fx.u.w, prefix).await;
            let error = sqlx::query(
                "SELECT 1 FROM comm_log_requests WHERE generation = 1 FOR UPDATE NOWAIT",
            )
            .execute(pool)
            .await
            .unwrap_err();
            let code = error.as_database_error().and_then(|e| e.code());
            assert_eq!(code.as_deref(), Some("55P03"), "{prefix}: {error}");
            held.commit().await.unwrap();
        };
        if expiry {
            // The request task runs beside the delivery queue only.
            let server = server_with(&fx.u.w, |server| {
                server
                    .with_job_queue(settings(LONG))
                    .with_comm_log_requests(server::comm_log_requests::Settings {
                        period: Duration::from_millis(50),
                        ..Default::default()
                    })
            })
            .await;
            probe("WITH due AS MATERIALIZED").await;
            server.finish().await;
        } else {
            let (done, ()) = tokio::join!(swept_pass(&fx, 10), probe("WITH due AS MATERIALIZED"));
            assert_eq!(done.comm_log_requests, 2);
        }
        fx.finish().await;
    }
}

// More jobs held back by an upload being completed than one batch takes do not keep the pass from
// the job behind them, also when they ended at one instant.
#[tokio::test]
async fn jobs_held_back_do_not_keep_the_pass_from_the_jobs_behind_them() {
    let fx = Fx::new(With::Fake).await;
    let mut blocked = Vec::new();
    for _ in 0..3 {
        let job = fx.job().await;
        fx.row(&job, 1, "result", 10, "completing", PART_BYTES)
            .await;
        due(&fx, &job, -9).await;
        blocked.push(job);
    }
    let behind = fx.job().await;
    due(&fx, &behind, -1).await;

    let done = remove_expired(&fx.u.w.pool, None, 2).await.unwrap();

    assert_eq!((done.jobs, done.failed_tenants), (1, 0));
    let marked = fx
        .sql("SELECT string_agg(id::text, ',') FROM jobs WHERE details_removed_at IS NOT NULL")
        .await;
    assert_eq!(marked, behind);
    for job in &blocked {
        assert_eq!(held_of(&fx, job).await, "completing|0|0");
    }
    fx.finish().await;
}
