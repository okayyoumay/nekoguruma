//! The job delivery queue against a throwaway PostgreSQL (design 5.3, 14.1, ADR-476): fake agents
//! are WebSocket clients of a server whose queue is on with a short period, and the jobs are rows
//! the test inserts. The steps that need no database are unit tests in `src/job_queue.rs`.
//!
//! The tests run on the current-thread runtime and wait in real time, never on a paused clock
//! (ADR-467): a delivery needs a pass, which needs the database. A negative (a frame that must not
//! come, a row that must not change) is asserted only after something positive that comes later
//! in the same order has been seen.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::SinkExt;
use ngr_server_harness::postgres::TestPostgres;
use server::Server;
use server::config::{Config, Database, Http, InstructionKeyConfig, Profile};
use server::job_queue::{Settings, TAKE_SQL};
use shared_proto::ServerMessage;
use tokio_tungstenite::tungstenite::Message;

use crate::control::{Client, close_code, heartbeat, open, quiet_for, revoke_row};
use crate::control::{second_agent, text, token};
use crate::redeem::{World, capture, instruction_key, json};
use crate::serving::Running;
use crate::session::Up;

pub(crate) const PERIOD: Duration = Duration::from_millis(50);
/// A lease no test waits for.
pub(crate) const LONG: Duration = Duration::from_secs(600);
pub(crate) const FRESH: &str = "received|0|false|false|||false";
pub(crate) const SENT: &str = "received|1|true|false|||false";
pub(crate) const DELIVERED: &str = "received|1|true|true|||false";
const RETIRED: &str = "failed|0|false|false|instructionKeyRetired|the instruction was signed by a key that is no longer active|true";

pub(crate) fn settings(lease: Duration) -> Settings {
    Settings {
        period: PERIOD,
        lease,
        passes: None,
        events: None,
    }
}

async fn up(lease: Duration) -> Up {
    Up::with_queue(2, Some(settings(lease))).await
}

/// [`up`] with the count of the passes that finished.
async fn up_counting(lease: Duration) -> (Up, Arc<AtomicU64>) {
    let passes = Arc::new(AtomicU64::new(0));
    let counted = Settings {
        passes: Some(Arc::clone(&passes)),
        ..settings(lease)
    };
    (Up::with_queue(2, Some(counted)).await, passes)
}

/// Waits until five more passes have finished.
async fn more_passes(passes: &AtomicU64) {
    let before = passes.load(Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(15);
    while passes.load(Ordering::Relaxed) < before + 5 {
        assert!(Instant::now() < deadline, "no passes ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A job row for `agent`, created `order` seconds after an arbitrary earlier moment, so that a
/// smaller `order` is delivered first; its instruction is the bytes `bytes`.
pub(crate) async fn add_job_with(
    w: &World,
    agent: &str,
    order: i64,
    bytes: &[u8],
    key_id: &str,
    deadline_secs: i64,
) -> String {
    sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
             confirmation_level, start_deadline, signed_job, signing_key_id, created_at, \
             idempotency_key) \
         SELECT a.tenant_id, gen_random_uuid(), 'runSequence', a.id, o.id, 'vci', 'notifyOnly', \
             now() + $3 * interval '1 second', $4, $5, \
             now() - interval '1 hour' + $2 * interval '1 second', gen_random_uuid()::text \
         FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id WHERE a.id = $1::uuid \
         ORDER BY o.id LIMIT 1 RETURNING id::text",
    )
    .bind(agent)
    .bind(order)
    .bind(deadline_secs)
    .bind(bytes)
    .bind(key_id)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

pub(crate) async fn add_job(w: &World, agent: &str, order: i64, bytes: &[u8]) -> String {
    add_job_with(w, agent, order, bytes, &w.key.key_id(), 3600).await
}

/// The take's report parameters (`$6` to `$9`) of reports that allow the jobs [`add_job`] adds for
/// `agents`: VCI `vci`, and the documents' schema version 1.
pub(crate) fn allowing(agents: &[&str]) -> (Vec<String>, Vec<String>, Vec<String>, Vec<i32>) {
    let agents: Vec<String> = agents.iter().map(|a| (*a).to_owned()).collect();
    let vcis = vec!["vci".to_owned(); agents.len()];
    (agents.clone(), vcis, agents.clone(), vec![1; agents.len()])
}

/// The delivery columns and the end of the job, as one line.
pub(crate) async fn row(w: &World, job: &str) -> String {
    sqlx::query_scalar(
        "SELECT concat_ws('|', state, delivery_attempts, \
             (delivery_sent_at IS NOT NULL)::text, (delivered_at IS NOT NULL)::text, \
             coalesce(failure_code, ''), coalesce(failure_detail, ''), \
             (finished_at IS NOT NULL)::text) FROM jobs WHERE id = $1::uuid",
    )
    .bind(job)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

pub(crate) async fn until_row(w: &World, job: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let now = row(w, job).await;
        if now == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the row is {now}, not {expected}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The `jobEnded` rows of `job` in the order written, each `level|detail`. Every row is checked
/// to be of the job's tenant and agent, of no operator and with the job's VIN in its column only,
/// and to hold nothing of the job's failure detail, and a server end no device time.
pub(crate) async fn job_ends(w: &World, job: &str) -> Vec<String> {
    let rows: Vec<(bool, String)> = sqlx::query_as(
        "SELECT a.tenant_id = j.tenant_id AND a.agent_id = j.agent_id AND a.operator_id IS NULL \
             AND a.vin IS NOT DISTINCT FROM j.vin \
             AND (j.vin IS NULL OR position(j.vin IN (to_jsonb(a) - 'vin')::text) = 0) \
             AND (j.failure_detail IS NULL \
                  OR position(j.failure_detail IN to_jsonb(a)::text) = 0) \
             AND (a.agent_reported_at IS NULL OR a.detail->>'endedByServer' = 'false'), \
             concat_ws('|', a.confirmation_level, a.detail::text) \
         FROM audit_log a JOIN jobs j ON j.id = a.job_id \
         WHERE a.job_id = $1::uuid AND a.action = 'jobEnded' ORDER BY a.id",
    )
    .bind(job)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(sound, line)| {
            assert!(sound, "the row of {job} is not as it must be: {line}");
            line
        })
        .collect()
}

/// The [`job_ends`] line of an end of a job of level `notifyOnly`.
pub(crate) fn ended_line(state: &str, failure_code: Option<&str>, by_server: bool) -> String {
    let code =
        failure_code.map_or_else(String::new, |code| format!(r#""failureCode": "{code}", "#));
    format!(r#"notifyOnly|{{"state": "{state}", {code}"endedByServer": {by_server}}}"#)
}

/// The next job command: its command ID and the stored bytes it carries.
pub(crate) async fn command(client: &mut Client) -> (String, Vec<u8>) {
    match ServerMessage::decode(&text(client).await).unwrap() {
        ServerMessage::JobCommand {
            command_id,
            signed_job,
        } => (command_id, STANDARD.decode(signed_job.unwrap()).unwrap()),
        other => panic!("a job command was due: {other:?}"),
    }
}

async fn answer(client: &mut Client, body: String) {
    client.send(Message::Text(body.into())).await.unwrap();
}

pub(crate) async fn ack(client: &mut Client, command_id: &str) {
    answer(
        client,
        format!(r#"{{"type":"commandAck","commandId":"{command_id}"}}"#),
    )
    .await;
}

pub(crate) async fn reject(client: &mut Client, command_id: &str, reason: &str) {
    answer(
        client,
        format!(r#"{{"type":"commandRejected","commandId":"{command_id}","reason":"{reason}"}}"#),
    )
    .await;
}

/// Another server on the same database, with its own hub and pool, and its queue on.
async fn second_server(u: &Up, lease: Duration) -> Running {
    let http = Http {
        port: 0,
        shutdown_grace_secs: 2,
    };
    let server = Server::bind(&http, u.w.pg.pool_connected().await, Arc::clone(&u.w.key))
        .await
        .unwrap()
        .with_job_queue(settings(lease));
    Running::spawn(server)
}

pub(crate) async fn session_token(reply: ngr_server_harness::http::Reply) -> String {
    assert_eq!(reply.status, 200, "{}", reply.head);
    json(&reply)["token"].as_str().unwrap().to_owned()
}

// Case 1
#[tokio::test]
async fn a_queued_job_is_sent_once_with_its_stored_bytes_and_an_ack_settles_it() {
    let u = up(LONG).await;
    let a = add_job(&u.w, &u.id, 1, b"envelope-a").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (id, bytes) = command(&mut client).await;
    assert_eq!(bytes, b"envelope-a");
    until_row(&u.w, &a, SENT).await;
    ack(&mut client, &id).await;
    until_row(&u.w, &a, DELIVERED).await;
    // A job queued later is the next frame: the settled one was not sent again.
    let b = add_job(&u.w, &u.id, 2, b"envelope-b").await;
    assert_eq!(command(&mut client).await.1, b"envelope-b");
    until_row(&u.w, &b, SENT).await;
    assert_eq!(row(&u.w, &a).await, DELIVERED);
    u.finish().await;
}

// Case 2
#[tokio::test]
async fn a_job_of_an_agent_that_is_not_connected_is_not_taken_and_is_sent_on_connect() {
    let u = up(LONG).await;
    let (other_id, other_token) = second_agent(&u).await;
    let offline = add_job(&u.w, &u.id, 1, b"offline").await;
    let online = add_job(&u.w, &other_id, 2, b"online").await;
    let mut other = open(u.s.addr, &other_token).await;
    assert_eq!(command(&mut other).await.1, b"online");
    until_row(&u.w, &online, SENT).await;
    assert_eq!(row(&u.w, &offline).await, FRESH);
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"offline");
    u.finish().await;
}

// Case 6
#[tokio::test]
async fn two_servers_on_one_database_send_every_job_on_exactly_one_socket() {
    let u = up(LONG).await;
    let s2 = second_server(&u, LONG).await;
    let (t1, t2) = (token(&u).await, session_token(u.valid_on(&s2).await).await);
    // The agent is connected to both servers before the jobs exist, so both passes see each row.
    let mut c1 = open(u.s.addr, &t1).await;
    let mut c2 = open(s2.addr, &t2).await;
    let jobs = [
        add_job(&u.w, &u.id, 1, b"j1").await,
        add_job(&u.w, &u.id, 2, b"j2").await,
        add_job(&u.w, &u.id, 3, b"j3").await,
        add_job(&u.w, &u.id, 4, b"j4").await,
        add_job(&u.w, &u.id, 5, b"j5").await,
    ];
    let mut got: Vec<Vec<u8>> = Vec::new();
    while got.len() < jobs.len() {
        let (on_first, (id, bytes)) = tokio::select! {
            r = command(&mut c1) => (true, r),
            r = command(&mut c2) => (false, r),
        };
        got.push(bytes);
        ack(if on_first { &mut c1 } else { &mut c2 }, &id).await;
    }
    for job in &jobs {
        until_row(&u.w, job, DELIVERED).await;
    }
    got.sort();
    assert_eq!(got, [b"j1", b"j2", b"j3", b"j4", b"j5"]);
    // All five are settled, so a sixth frame on either socket would be a duplicate.
    quiet_for(&mut c1, 300).await;
    quiet_for(&mut c2, 300).await;
    s2.finish().await;
    u.finish().await;
}

// Case 6b, and the EXPLAIN check
#[tokio::test]
async fn a_take_skips_the_rows_another_take_holds_and_a_marked_row_is_not_taken_again() {
    let u = Up::new().await;
    for n in 0..8 {
        add_job(&u.w, &u.id, n, b"x").await;
    }
    type Row = (String, String, String, Vec<u8>, i32);
    let take = |limit: i64| {
        let (va, vci, sa, sv) = allowing(&[u.id.as_str()]);
        sqlx::query_as::<_, Row>(TAKE_SQL)
            .bind(vec![u.id.clone()])
            .bind(60.0_f64)
            .bind(Vec::<String>::new())
            .bind(limit)
            .bind(1000_i64)
            .bind(va)
            .bind(vci)
            .bind(sa)
            .bind(sv)
    };
    let mark =
        "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now() WHERE id = $1::uuid";
    let mut t1 = u.w.pool.begin().await.unwrap();
    let first = take(5).fetch_all(&mut *t1).await.unwrap();
    let mut t2 = u.w.pool.begin().await.unwrap();
    let second = take(100).fetch_all(&mut *t2).await.unwrap();
    assert_eq!((first.len(), second.len()), (5, 3));
    assert!(second.iter().all(|s| first.iter().all(|f| f.1 != s.1)));
    for row in first.iter().chain(&second) {
        let tx = if first.contains(row) {
            &mut t1
        } else {
            &mut t2
        };
        sqlx::query(mark)
            .bind(&row.1)
            .execute(&mut **tx)
            .await
            .unwrap();
    }
    t1.commit().await.unwrap();
    t2.commit().await.unwrap();
    assert!(take(100).fetch_all(&u.w.pool).await.unwrap().is_empty());

    // The take reaches the rows through the partial index of the queue, also beside many jobs that
    // are open for another reason.
    sqlx::query(
        "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
             confirmation_level, start_deadline, signed_job, signing_key_id, state, \
             idempotency_key) \
         SELECT a.tenant_id, gen_random_uuid(), 'runSequence', a.id, o.id, 'vci', 'notifyOnly', \
             now() + interval '1 hour', 'x', 'k', 'running', gen_random_uuid()::text \
         FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id, generate_series(1, 5000) \
         WHERE a.id = $1::uuid",
    )
    .bind(&u.id)
    .execute(&u.w.pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE jobs")
        .execute(&u.w.pool)
        .await
        .unwrap();
    let mut tx = u.w.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let (va, vci, sa, sv) = allowing(&[u.id.as_str()]);
    let plan: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN {TAKE_SQL}")))
        .bind(vec![u.id.clone()])
        .bind(60.0_f64)
        .bind(Vec::<String>::new())
        .bind(10_i64)
        .bind(64_i64)
        .bind(va)
        .bind(vci)
        .bind(sa)
        .bind(sv)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan: String = plan.into_iter().map(|(l,)| l + "\n").collect();
    assert!(plan.contains("jobs_pending"), "{plan}");
    drop(tx);
    u.finish().await;
}

// A cancel that commits after the take read the row and before it locks it: the conditions checked
// on the locked row leave it (ADR-568, ADR-569).
#[tokio::test]
async fn a_take_leaves_a_job_whose_cancel_was_committed_after_it_read_the_rows() {
    let u = Up::new().await;
    let job = add_job(&u.w, &u.id, 1, b"x").await;
    // The take reads `ir_documents` for a job that names a document; a view of it that waits on an
    // advisory lock holds the take after its snapshot and before its row locks.
    u.w.pg
        .execute("ALTER TABLE ir_documents RENAME TO ir_documents_stored")
        .await;
    u.w.pg
        .execute(
            "CREATE FUNCTION test_gate() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN PERFORM pg_advisory_xact_lock_shared(42); RETURN true; END $$",
        )
        .await;
    u.w.pg
        .execute(
            "CREATE VIEW ir_documents AS \
             SELECT tenant_id, repeat('a', 64) AS digest, 1 AS schema_version FROM jobs \
             WHERE test_gate()",
        )
        .await;
    u.w.pg
        .execute("UPDATE jobs SET ir_digests = ARRAY[repeat('a', 64)]")
        .await;
    let mut gate = u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(42)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let take = async { take(&u, &[u.id.as_str()], &[], 16).await };
    let cancel = async {
        let deadline = Instant::now() + Duration::from_secs(15);
        while u
            .w
            .sql("SELECT count(*)::text FROM pg_locks WHERE locktype = 'advisory' AND NOT granted")
            .await
            == "0"
        {
            assert!(Instant::now() < deadline, "the take is not held");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        sqlx::query(
            "UPDATE jobs SET cancel_requested_at = now(), cancel_requested_by = operator_id \
             WHERE id = $1::uuid",
        )
        .bind(&job)
        .execute(&u.w.pool)
        .await
        .unwrap();
        gate.commit().await.unwrap();
    };
    let (taken, ()) = tokio::join!(take, cancel);
    assert_eq!(taken, Vec::<Taken>::new());
    u.finish().await;
}

// Case 7
#[tokio::test]
async fn a_take_that_is_dropped_before_the_send_marks_nothing_and_the_next_pass_delivers_once() {
    let u = up(LONG).await;
    let held = add_job(&u.w, &u.id, 1, b"held").await;
    let free = add_job(&u.w, &u.id, 2, b"free").await;
    let mut tx = u.w.pool.begin().await.unwrap();
    let (va, vci, sa, sv) = allowing(&[u.id.as_str()]);
    let taken: Vec<Taken> = sqlx::query_as(TAKE_SQL)
        .bind(vec![u.id.clone()])
        .bind(60.0_f64)
        .bind(vec![free.clone()])
        .bind(1_i64)
        .bind(64_i64)
        .bind(va)
        .bind(vci)
        .bind(sa)
        .bind(sv)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(taken[0].1, held);
    let mut client = open(u.s.addr, &token(&u).await).await;
    // The queue skips the locked row, and the later job shows that its passes are running.
    assert_eq!(command(&mut client).await.1, b"free");
    until_row(&u.w, &free, SENT).await;
    assert_eq!(row(&u.w, &held).await, FRESH);
    drop(tx);
    assert_eq!(command(&mut client).await.1, b"held");
    until_row(&u.w, &held, SENT).await;
    u.finish().await;
}

// Case 9
#[tokio::test]
async fn an_unanswered_delivery_outlives_its_server_and_is_resent_after_the_lease() {
    let lease = Duration::from_secs(2);
    let u = up(lease).await;
    let s2 = second_server(&u, lease).await;
    let (t1, t2) = (token(&u).await, session_token(u.valid_on(&s2).await).await);
    let job = add_job(&u.w, &u.id, 1, b"survivor").await;
    let mut c1 = open(u.s.addr, &t1).await;
    assert_eq!(command(&mut c1).await.1, b"survivor");
    until_row(&u.w, &job, SENT).await;
    let marked: String =
        sqlx::query_scalar("SELECT delivery_sent_at::text FROM jobs WHERE id = $1::uuid")
            .bind(&job)
            .fetch_one(&u.w.pool)
            .await
            .unwrap();
    // The first server stops without an answer; its stop releases nothing. The first socket is
    // read, so that it answers the Close and the stop is quick, well inside the lease.
    let Up { w, s, .. } = u;
    let (_, ()) = tokio::join!(close_code(&mut c1), s.finish());
    assert_eq!(row(&w, &job).await, SENT);
    let mut c2 = open(s2.addr, &t2).await;
    assert_eq!(command(&mut c2).await.1, b"survivor");
    let waited: bool =
        sqlx::query_scalar("SELECT now() - $1::timestamptz >= $2::float8 * interval '1 second'")
            .bind(&marked)
            .bind(lease.as_secs_f64())
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(waited, "the job was sent again before its lease ran out");
    until_row(&w, &job, "received|2|true|false|||false").await;
    s2.finish().await;
    w.finish().await;
}

// Case 10
#[tokio::test]
async fn a_delivery_whose_socket_drops_unanswered_is_released_and_sent_on_the_next_connection() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let job = add_job(&u.w, &u.id, 1, b"again").await;
    let mut client = open(u.s.addr, &t).await;
    let (first, _) = command(&mut client).await;
    until_row(&u.w, &job, SENT).await;
    drop(client);
    until_row(&u.w, &job, "received|1|false|false|||false").await;
    let mut client = open(u.s.addr, &t).await;
    let (second, bytes) = command(&mut client).await;
    assert_ne!(first, second);
    assert_eq!(bytes, b"again");
    until_row(&u.w, &job, "received|2|true|false|||false").await;
    u.finish().await;
}

// Case 11
#[tokio::test]
async fn a_replacement_releases_the_unanswered_delivery_and_only_the_new_id_settles_it() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let mut old = open(u.s.addr, &t).await;
    let (old_id, _) = command(&mut old).await;
    until_row(&u.w, &a, SENT).await;
    let mut new = open(u.s.addr, &t).await;
    assert_eq!(close_code(&mut old).await, 4001);
    let (new_id, bytes) = command(&mut new).await;
    assert_ne!(old_id, new_id);
    assert_eq!(bytes, b"a");
    until_row(&u.w, &a, "received|2|true|false|||false").await;
    // The old ID on the new connection matches nothing; a later job's ack, read after it, shows
    // that it was handled.
    let b = add_job(&u.w, &u.id, 2, b"b").await;
    let (b_id, _) = command(&mut new).await;
    ack(&mut new, &old_id).await;
    ack(&mut new, &b_id).await;
    until_row(&u.w, &b, DELIVERED).await;
    assert_eq!(row(&u.w, &a).await, "received|2|true|false|||false");
    ack(&mut new, &new_id).await;
    until_row(&u.w, &a, "received|2|true|true|||false").await;
    u.finish().await;
}

// Case 14
#[tokio::test]
async fn a_rejection_ends_the_job_with_the_agents_reason_and_the_next_job_is_delivered() {
    let u = up(LONG).await;
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let b = add_job(&u.w, &u.id, 2, b"b").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (a_id, _) = command(&mut client).await;
    let (b_id, _) = command(&mut client).await;
    reject(&mut client, &a_id, "badSignature").await;
    ack(&mut client, &b_id).await;
    until_row(&u.w, &b, DELIVERED).await;
    until_row(
        &u.w,
        &a,
        "failed|1|true|false|instructionRejected|badSignature|true",
    )
    .await;
    // Nothing is sent again.
    quiet_for(&mut client, 300).await;
    u.finish().await;
}

// Case 15
#[tokio::test]
async fn an_answer_for_a_finished_or_delivered_job_writes_nothing() {
    let u = up(LONG).await;
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let c = add_job(&u.w, &u.id, 2, b"c").await;
    let marker = add_job(&u.w, &u.id, 3, b"m").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (a_id, _) = command(&mut client).await;
    let (c_id, _) = command(&mut client).await;
    let (m_id, _) = command(&mut client).await;
    for job in [&a, &c, &marker] {
        until_row(&u.w, job, SENT).await;
    }
    sqlx::query("UPDATE jobs SET finished_at = now(), state = 'cancelled' WHERE id = $1::uuid")
        .bind(&a)
        .execute(&u.w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET delivered_at = now() WHERE id = $1::uuid")
        .bind(&c)
        .execute(&u.w.pool)
        .await
        .unwrap();
    ack(&mut client, &a_id).await;
    reject(&mut client, &c_id, "malformed").await;
    ack(&mut client, &m_id).await;
    until_row(&u.w, &marker, DELIVERED).await;
    assert_eq!(row(&u.w, &a).await, "cancelled|1|true|false|||true");
    assert_eq!(row(&u.w, &c).await, DELIVERED);
    u.finish().await;
}

// Case 16
#[tokio::test]
async fn a_job_of_a_retired_key_is_ended_connected_or_not_and_an_active_one_is_delivered() {
    let u = up(LONG).await;
    let (other_id, _) = second_agent(&u).await;
    let stale = "0".repeat(64);
    let connected = add_job_with(&u.w, &u.id, 1, b"stale-1", &stale, 3600).await;
    let offline = add_job_with(&u.w, &other_id, 2, b"stale-2", &stale, 3600).await;
    let fresh = add_job(&u.w, &u.id, 3, b"fresh").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"fresh");
    until_row(&u.w, &fresh, SENT).await;
    assert_eq!(row(&u.w, &connected).await, RETIRED);
    assert_eq!(row(&u.w, &offline).await, RETIRED);
    quiet_for(&mut client, 200).await;
    u.finish().await;
}

// Case 16b
#[tokio::test]
async fn with_no_active_key_nothing_is_ended_or_taken_until_one_is_active_again() {
    let passes = Arc::new(AtomicU64::new(0));
    let counted = Settings {
        passes: Some(Arc::clone(&passes)),
        ..settings(LONG)
    };
    let u = Up::with_queue(2, Some(counted)).await;
    sqlx::query("UPDATE instruction_keys SET retired_at = now()")
        .execute(&u.w.pool)
        .await
        .unwrap();
    let stale = add_job_with(&u.w, &u.id, 1, b"stale", &"0".repeat(64), 3600).await;
    let fresh = add_job(&u.w, &u.id, 2, b"fresh").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    // Several passes complete after the rows exist; the rows stay as they are.
    more_passes(&passes).await;
    assert_eq!(row(&u.w, &stale).await, FRESH);
    assert_eq!(row(&u.w, &fresh).await, FRESH);
    sqlx::query("UPDATE instruction_keys SET retired_at = NULL")
        .execute(&u.w.pool)
        .await
        .unwrap();
    assert_eq!(command(&mut client).await.1, b"fresh");
    until_row(&u.w, &stale, RETIRED).await;
    u.finish().await;
}

// Case 17
#[tokio::test]
async fn a_revoked_agent_that_is_still_connected_gets_nothing() {
    let u = up(LONG).await;
    let (other_id, other_token) = second_agent(&u).await;
    let mut revoked = open(u.s.addr, &token(&u).await).await;
    let mut other = open(u.s.addr, &other_token).await;
    revoke_row(&u, &u.id).await;
    let skipped = add_job(&u.w, &u.id, 1, b"revoked").await;
    add_job(&u.w, &other_id, 2, b"other").await;
    assert_eq!(command(&mut other).await.1, b"other");
    assert_eq!(row(&u.w, &skipped).await, FRESH);
    quiet_for(&mut revoked, 200).await;
    u.finish().await;
}

// Cases 18 and 19
#[tokio::test]
async fn a_job_past_its_start_deadline_or_not_received_or_finished_is_not_taken() {
    let u = up(LONG).await;
    let late = add_job_with(&u.w, &u.id, 1, b"late", &u.w.key.key_id(), -10).await;
    let running = add_job(&u.w, &u.id, 2, b"running").await;
    let done = add_job(&u.w, &u.id, 3, b"done").await;
    let live = add_job(&u.w, &u.id, 4, b"live").await;
    sqlx::query("UPDATE jobs SET state = 'running' WHERE id = $1::uuid")
        .bind(&running)
        .execute(&u.w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET finished_at = now() WHERE id = $1::uuid")
        .bind(&done)
        .execute(&u.w.pool)
        .await
        .unwrap();
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"live");
    until_row(&u.w, &live, SENT).await;
    assert_eq!(row(&u.w, &late).await, FRESH);
    assert_eq!(row(&u.w, &running).await, "running|0|false|false|||false");
    assert_eq!(row(&u.w, &done).await, "received|0|false|false|||true");
    quiet_for(&mut client, 200).await;
    u.finish().await;
}

// Case 20
#[tokio::test]
async fn a_stop_while_the_queue_waits_for_its_tick_ends_it_at_once() {
    let long_period = Settings {
        period: Duration::from_secs(3600),
        lease: LONG,
        passes: None,
        events: None,
    };
    let u = Up::with_queue(2, Some(long_period)).await;
    let Up { w, s, .. } = u;
    let started = Instant::now();
    s.finish().await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the stop waited for the grace period: {:?}",
        started.elapsed()
    );
    w.finish().await;
}

// Case 21
#[tokio::test]
async fn a_failed_pass_sends_nothing_warns_once_keeps_draining_and_the_next_tick_retries() {
    let u = up(LONG).await;
    let (log, _guard) = capture();
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let t = token(&u).await;
    // A column the queue reads is missing: every pass fails.
    u.w.pg
        .execute("ALTER TABLE jobs RENAME COLUMN delivered_at TO delivered_at_x")
        .await;
    let seen = |log: &crate::redeem::Captured| {
        log.text()
            .lines()
            .filter(|l| l.contains("the delivery pass failed"))
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while seen(&log) == 0 {
        assert!(Instant::now() < deadline, "no warning");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut client = open(u.s.addr, &t).await;
    // More ticks pass, the warning is not repeated, nothing is sent, and the inbox is still read:
    // more events than it holds are taken in and the heartbeat after them is echoed.
    for _ in 0..300 {
        client.send(dropped_message()).await.unwrap();
    }
    heartbeat(&mut client).await;
    tokio::time::sleep(PERIOD * 4).await;
    assert_eq!(seen(&log), 1);
    quiet_for(&mut client, 100).await;
    u.w.pg
        .execute("ALTER TABLE jobs RENAME COLUMN delivered_at_x TO delivered_at")
        .await;
    assert_eq!(command(&mut client).await.1, b"a");
    until_row(&u.w, &a, SENT).await;
    u.finish().await;
}

/// A message the queue reads and drops (a reconciliation), as a stand-in for traffic that fills
/// the inbox; a numbered event would be stored and acknowledged now (ADR-479).
fn dropped_message() -> Message {
    Message::Text(r#"{"type":"reconcile","heldJobs":[]}"#.into())
}

/// A row as the take returns it.
type Taken = (String, String, String, Vec<u8>, i32);

async fn take(u: &Up, agents: &[&str], in_flight: &[&String], limit: i64) -> Vec<Taken> {
    let (va, vci, sa, sv) = allowing(agents);
    sqlx::query_as::<_, Taken>(TAKE_SQL)
        .bind(agents.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
        .bind(60.0_f64)
        .bind(in_flight.iter().map(|j| (*j).clone()).collect::<Vec<_>>())
        .bind(limit)
        .bind(64_i64)
        .bind(va)
        .bind(vci)
        .bind(sa)
        .bind(sv)
        .fetch_all(&u.w.pool)
        .await
        .unwrap()
}

/// The text of a job's mark.
async fn mark_of(w: &World, job: &str) -> String {
    sqlx::query_scalar("SELECT coalesce(delivery_sent_at::text, '') FROM jobs WHERE id = $1::uuid")
        .bind(job)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

// Head of line, in the take
#[tokio::test]
async fn the_take_gives_every_agent_its_turn_however_many_older_jobs_one_agent_has() {
    let u = Up::new().await;
    let (other_id, _) = second_agent(&u).await;
    for n in 0..80 {
        add_job(&u.w, &u.id, n, b"x").await;
    }
    let newer = add_job(&u.w, &other_id, 500, b"y").await;
    let taken = take(&u, &[&u.id, &other_id], &[], 16).await;
    assert_eq!(
        taken.len(),
        17,
        "16 of the first agent's and the other's one"
    );
    assert!(taken.iter().any(|row| row.1 == newer));
    assert_eq!(taken.iter().filter(|row| row.2 == u.id).count(), 16);
}

/// `count` jobs for `agent`, all older than anything `add_job` makes, each carrying `bytes`.
async fn add_old_jobs<'e>(
    db: impl sqlx::PgExecutor<'e>,
    w: &World,
    agent: &str,
    count: i32,
    bytes: &[u8],
) {
    sqlx::query(
        "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
             confirmation_level, start_deadline, signed_job, signing_key_id, created_at, \
             idempotency_key) \
         SELECT a.tenant_id, gen_random_uuid(), 'runSequence', a.id, o.id, 'vci', 'notifyOnly', \
             now() + interval '1 hour', $3, $4, \
             now() - interval '2 hours' + n * interval '1 millisecond', gen_random_uuid()::text \
         FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id, generate_series(1, $2) n \
         WHERE a.id = $1::uuid",
    )
    .bind(agent)
    .bind(count)
    .bind(bytes)
    .bind(w.key.key_id())
    .execute(db)
    .await
    .unwrap();
}

/// `count` agents besides the one `Up` registers: (agent ID, token).
async fn more_agents(u: &Up, count: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for _ in 0..count {
        out.push(second_agent(u).await);
    }
    out
}

/// The take's ranking when the pass limit is filled: five agents with 16 old jobs each (80 rows,
/// more than the pass takes) and a sixth with one newer job. Ordered by age alone the 64 oldest
/// rows would all be the first five agents'; by rank the sixth agent's only job is in the pass.
#[tokio::test]
async fn the_take_that_fills_the_pass_limit_still_includes_an_agents_only_newer_job() {
    let u = Up::new().await;
    let others = more_agents(&u, 5).await;
    let mut ids = vec![u.id.clone()];
    ids.extend(others.iter().take(4).map(|(id, _)| id.clone()));
    for id in &ids {
        add_old_jobs(&u.w.pool, &u.w, id, 16, b"backlog").await;
    }
    let single_agent = &others[4].0;
    let single = add_job(&u.w, single_agent, 500, b"single").await;
    let mut connected: Vec<&str> = ids.iter().map(String::as_str).collect();
    connected.push(single_agent);
    let taken = take(&u, &connected, &[], 16).await;
    assert_eq!(taken.len(), 64, "the pass limit");
    assert!(
        taken.iter().any(|row| row.1 == single),
        "an agent's only job waits behind other agents' second jobs"
    );
}

/// The take is by rank, so more agents with backlogs than a pass holds do not keep another
/// agent's only job out of the first pass. A pass takes the agents of the hub's snapshot it made
/// when it began, so the rows go in (in one transaction) only once a pass has finished after the
/// last connection opened: a pass that began before that registration may still be reading, and
/// would see the rows without the agent. Every pass that sees a row began after every connection
/// was registered, and a pass's marks commit together, so the first state with a mark is the
/// whole result of a pass that had every agent.
#[tokio::test]
async fn every_agents_oldest_job_is_sent_in_the_first_pass_however_many_agents_are_connected() {
    let passes = Arc::new(AtomicU64::new(0));
    let counted = Settings {
        period: Duration::from_millis(500),
        passes: Some(Arc::clone(&passes)),
        ..settings(LONG)
    };
    let u = Up::with_queue(2, Some(counted)).await;
    let others = more_agents(&u, 5).await;
    let mut clients = vec![open(u.s.addr, &token(&u).await).await];
    for (_, t) in &others {
        clients.push(open(u.s.addr, t).await);
    }
    let mut backlog = vec![u.id.clone()];
    backlog.extend(others.iter().take(4).map(|(id, _)| id.clone()));
    let single_agent = &others[4].0;
    // A pass that finishes after every `open` above returned (a connection registers before its
    // `hello`): the passes run one after another in one task, so every later pass takes its
    // snapshot of the hub with all six agents in it.
    let seen = passes.load(Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(30);
    while passes.load(Ordering::Relaxed) == seen {
        assert!(Instant::now() < deadline, "no pass finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut tx = u.w.pool.begin().await.unwrap();
    for id in &backlog {
        add_old_jobs(&mut *tx, &u.w, id, 16, b"backlog").await;
    }
    add_old_jobs(&mut *tx, &u.w, single_agent, 1, b"single").await;
    // The single job is newer than every backlog row.
    sqlx::query("UPDATE jobs SET created_at = now() WHERE agent_id = $1::uuid")
        .bind(single_agent)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // One statement, so one snapshot: (agent, marked rows) once any row is marked.
    let deadline = Instant::now() + Duration::from_secs(30);
    let marked: Vec<(String, i64)> = loop {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT agent_id::text, count(*) FROM jobs WHERE delivery_sent_at IS NOT NULL \
             GROUP BY agent_id",
        )
        .fetch_all(&u.w.pool)
        .await
        .unwrap();
        if !rows.is_empty() {
            break rows;
        }
        assert!(Instant::now() < deadline, "no pass marked anything");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let count = |id: &str| marked.iter().find(|(a, _)| a == id).map_or(0, |(_, n)| *n);
    assert_eq!(count(single_agent), 1, "an agent's only job waits");
    for id in &backlog {
        // 64 rows over six agents by rank: ten whole ranks and four of the eleventh.
        assert!(count(id) >= 10, "a backlog agent got only {}", count(id));
    }
    drop(clients);
    u.finish().await;
}

// The take's in-flight exclusion
#[tokio::test]
async fn the_take_leaves_out_the_jobs_that_are_in_flight_in_the_process() {
    let u = Up::new().await;
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let b = add_job(&u.w, &u.id, 2, b"b").await;
    assert_eq!(take(&u, &[&u.id], &[], 16).await.len(), 2);
    let taken = take(&u, &[&u.id], &[&a], 16).await;
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].1, b);
    u.finish().await;
}

// ADR-591: the sweep ends only a job that was never put on a connection.
#[tokio::test]
async fn the_sweep_leaves_a_job_that_was_put_on_a_connection_whether_or_not_its_mark_expired() {
    let u = up(LONG).await;
    let (other_id, _) = second_agent(&u).await;
    let stale = "0".repeat(64);
    // The rows are made stale by one statement once their marks are written, so that no pass
    // sees them half made.
    let unmarked = add_job(&u.w, &other_id, 1, b"u").await;
    let outstanding = add_job(&u.w, &other_id, 2, b"o").await;
    let expired = add_job(&u.w, &other_id, 3, b"e").await;
    sqlx::query(
        "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now() WHERE id = $1::uuid",
    )
    .bind(&outstanding)
    .execute(&u.w.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now() - interval '1 hour' \
         WHERE id = $1::uuid",
    )
    .bind(&expired)
    .execute(&u.w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET signing_key_id = $1 WHERE id = ANY($2::uuid[])")
        .bind(&stale)
        .bind(vec![unmarked.clone(), outstanding.clone(), expired.clone()])
        .execute(&u.w.pool)
        .await
        .unwrap();
    // One statement ends the stale rows, so the unmarked one shows that the pass ran.
    until_row(&u.w, &unmarked, RETIRED).await;
    assert_eq!(row(&u.w, &expired).await, SENT);
    assert_eq!(row(&u.w, &outstanding).await, SENT);
    u.finish().await;
}

// The release's guard on the attempt number and the mark
#[tokio::test]
async fn a_stale_flights_release_does_not_clear_a_newer_mark() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let newer = add_job(&u.w, &u.id, 1, b"newer").await;
    let bumped = add_job(&u.w, &u.id, 2, b"bumped").await;
    let mut client = open(u.s.addr, &t).await;
    command(&mut client).await;
    command(&mut client).await;
    until_row(&u.w, &newer, SENT).await;
    until_row(&u.w, &bumped, SENT).await;
    // Another instance took the rows since (the first mark's commit had failed): the same
    // attempt number under a later mark, and a later attempt under the same mark.
    sqlx::query(
        "UPDATE jobs SET delivery_sent_at = now() + interval '1 minute' WHERE id = $1::uuid",
    )
    .bind(&newer)
    .execute(&u.w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET delivery_attempts = 2 WHERE id = $1::uuid")
        .bind(&bumped)
        .execute(&u.w.pool)
        .await
        .unwrap();
    let newer_mark = mark_of(&u.w, &newer).await;
    // The connection leaves, which releases its flights; the job after it is delivered on the
    // next connection only once that has been done.
    drop(client);
    add_job(&u.w, &u.id, 3, b"marker").await;
    let mut client = open(u.s.addr, &t).await;
    assert_eq!(command(&mut client).await.1, b"marker");
    assert_eq!(row(&u.w, &newer).await, SENT);
    assert_eq!(mark_of(&u.w, &newer).await, newer_mark);
    assert_eq!(row(&u.w, &bumped).await, "received|2|true|false|||false");
    u.finish().await;
}

// The rejection's and the acknowledgement's guard on the mark
#[tokio::test]
async fn a_stale_flights_rejection_and_acknowledgement_do_not_touch_a_newer_mark() {
    let u = up(LONG).await;
    let rejected = add_job(&u.w, &u.id, 1, b"r").await;
    let acked = add_job(&u.w, &u.id, 2, b"a").await;
    let marker = add_job(&u.w, &u.id, 3, b"m").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (r_id, _) = command(&mut client).await;
    let (a_id, _) = command(&mut client).await;
    let (m_id, _) = command(&mut client).await;
    for job in [&rejected, &acked, &marker] {
        until_row(&u.w, job, SENT).await;
    }
    for job in [&rejected, &acked] {
        sqlx::query(
            "UPDATE jobs SET delivery_sent_at = now() + interval '1 minute' WHERE id = $1::uuid",
        )
        .bind(job)
        .execute(&u.w.pool)
        .await
        .unwrap();
    }
    reject(&mut client, &r_id, "badSignature").await;
    ack(&mut client, &a_id).await;
    ack(&mut client, &m_id).await;
    until_row(&u.w, &marker, DELIVERED).await;
    assert_eq!(row(&u.w, &rejected).await, SENT);
    assert_eq!(row(&u.w, &acked).await, SENT);
    u.finish().await;
}

/// Makes the commit of a transaction that changes a job's mark fail, as a lost connection would.
pub(crate) async fn refuse_marks(w: &World) {
    w.pg.execute(
        "CREATE OR REPLACE FUNCTION test_commit_refused() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'test: commit refused'; END $$",
    )
    .await;
    w.pg.execute(
        "CREATE CONSTRAINT TRIGGER test_marks_refused AFTER UPDATE ON jobs DEFERRABLE \
         INITIALLY DEFERRED FOR EACH ROW \
         WHEN (NEW.delivery_sent_at IS DISTINCT FROM OLD.delivery_sent_at) \
         EXECUTE FUNCTION test_commit_refused()",
    )
    .await;
}

/// Makes the commit of a transaction that settles a job's delivery fail.
async fn refuse_answers(u: &Up) {
    u.w.pg
        .execute(
            "CREATE OR REPLACE FUNCTION test_commit_refused() RETURNS trigger LANGUAGE plpgsql \
             AS $$ BEGIN RAISE EXCEPTION 'test: commit refused'; END $$",
        )
        .await;
    u.w.pg
        .execute(
            "CREATE CONSTRAINT TRIGGER test_answers_refused AFTER UPDATE ON jobs DEFERRABLE \
             INITIALLY DEFERRED FOR EACH ROW \
             WHEN (NEW.delivered_at IS DISTINCT FROM OLD.delivered_at) \
             EXECUTE FUNCTION test_commit_refused()",
        )
        .await;
}

pub(crate) async fn until_logged(log: &crate::redeem::Captured, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !log.text().contains(what) {
        assert!(Instant::now() < deadline, "not logged: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ADR-569: a frame is queued only after its mark has committed, so a pass that cannot commit
// sends nothing, and the next one that can delivers the job once.
#[tokio::test]
async fn a_pass_that_cannot_commit_queues_nothing_and_a_later_pass_delivers_the_job() {
    let u = up(LONG).await;
    let (log, _guard) = capture();
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    refuse_marks(&u.w).await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    // Several passes fail; the first warns.
    until_logged(&log, "could not mark deliveries").await;
    quiet_for(&mut client, 300).await;
    assert_eq!(row(&u.w, &job).await, FRESH);
    u.w.pg
        .execute("DROP TRIGGER test_marks_refused ON jobs")
        .await;
    assert_eq!(command(&mut client).await.1, b"a");
    until_row(&u.w, &job, SENT).await;
    quiet_for(&mut client, 200).await;
    u.finish().await;
}

// ADR-569: a commit that went through though it was reported as failed leaves a mark with no
// frame; the job is delivered once the lease is over.
#[tokio::test]
async fn a_mark_with_no_frame_is_delivered_after_the_lease() {
    let lease = Duration::from_secs(1);
    let u = up(lease).await;
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    sqlx::query(
        "UPDATE jobs SET delivery_attempts = 1, delivery_sent_at = now(), \
             delivery_marked_at = now() WHERE id = $1::uuid",
    )
    .bind(&job)
    .execute(&u.w.pool)
    .await
    .unwrap();
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"a");
    until_row(&u.w, &job, "received|2|true|false|||false").await;
    u.finish().await;
}

/// The mark kept for the reconcile's end (ADR-569) stays when a release clears the mark.
#[tokio::test]
async fn a_release_keeps_the_time_of_the_latest_mark() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    let mut client = open(u.s.addr, &t).await;
    command(&mut client).await;
    until_row(&u.w, &job, SENT).await;
    let same: bool = sqlx::query_scalar(
        "SELECT delivery_marked_at = delivery_sent_at FROM jobs WHERE id = $1::uuid",
    )
    .bind(&job)
    .fetch_one(&u.w.pool)
    .await
    .unwrap();
    assert!(same);
    drop(client);
    until_row(&u.w, &job, "received|1|false|false|||false").await;
    let kept: bool =
        sqlx::query_scalar("SELECT delivery_marked_at IS NOT NULL FROM jobs WHERE id = $1::uuid")
            .bind(&job)
            .fetch_one(&u.w.pool)
            .await
            .unwrap();
    assert!(kept);
    u.finish().await;
}

// The carry: an answer that could not be written is kept, retried, and its job stays out of the take
#[tokio::test]
async fn an_answer_that_could_not_be_written_is_retried_and_its_job_is_not_sent_again_meanwhile() {
    // A lease that runs out while the answer is unwritten: only the take's exclusion of the carried
    // job keeps the expired mark from being taken again.
    let lease = Duration::from_secs(1);
    let passes = Arc::new(AtomicU64::new(0));
    let counted = Settings {
        passes: Some(Arc::clone(&passes)),
        ..settings(lease)
    };
    let u = Up::with_queue(2, Some(counted)).await;
    let (log, _guard) = capture();
    // The trigger refuses only the write of the answer (the mark leaves `delivered_at` alone), so
    // it goes in before the job is sent, and the ack goes out as soon as the command arrives: a
    // pass forgets a flight older than the lease, and an ack read after that matches nothing.
    refuse_answers(&u).await;
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (id, _) = command(&mut client).await;
    ack(&mut client, &id).await;
    until_logged(&log, "could not record answers").await;
    // Passes keep running for longer than the lease, the write keeps failing, and the job is
    // neither sent again nor settled.
    tokio::time::sleep(lease + lease / 2).await;
    more_passes(&passes).await;
    quiet_for(&mut client, 100).await;
    assert_eq!(row(&u.w, &job).await, SENT);
    // The database accepts the write again: the kept answer is written without another ack.
    u.w.pg
        .execute("DROP TRIGGER test_answers_refused ON jobs")
        .await;
    until_row(&u.w, &job, DELIVERED).await;
    quiet_for(&mut client, 100).await;
    u.finish().await;
}

// The inbox is read while the pass waits for the database
#[tokio::test]
async fn the_inbox_is_still_read_while_a_pass_waits_for_a_lock_on_the_jobs_table() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let mut lock = u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE jobs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    // A pass is blocked on the lock (the database's lock timeout is 5 seconds, so it is blocked
    // for the rest of this test's reads).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let waiting =
            u.w.pg
                .scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE pid <> pg_backend_pid() \
                 AND wait_event_type = 'Lock' AND query LIKE 'SELECT tenant_id::text FROM jobs%'",
                )
                .await;
        if waiting != "0" {
            break;
        }
        assert!(Instant::now() < deadline, "no pass is waiting");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut client = open(u.s.addr, &t).await;
    // More events than the inbox holds, then a heartbeat: the connection keeps reading only if the
    // queue keeps taking from the inbox while it waits.
    for _ in 0..300 {
        client.send(dropped_message()).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(3), heartbeat(&mut client))
        .await
        .expect("the heartbeat is echoed while the pass is still blocked");
    lock.rollback().await.unwrap();
    let job = add_job(&u.w, &u.id, 1, b"after").await;
    assert_eq!(command(&mut client).await.1, b"after");
    until_row(&u.w, &job, SENT).await;
    u.finish().await;
}

/// `Server::start` turns the queue and the cancel delivery on, `Server::bind` leaves them off.
#[tokio::test]
async fn start_turns_the_queue_on_and_bind_leaves_it_off() {
    let pg = TestPostgres::start();
    let mut database = Database::new(pg.url());
    database.connect_timeout_secs = 5;
    let config = Config {
        profile: Profile::Local,
        http: Http {
            port: 0,
            shutdown_grace_secs: 2,
        },
        database,
        instruction_key: InstructionKeyConfig {
            path: pg.key_path(),
        },
        object_server: None,
        ui: None,
    };
    let started = Server::start(&config).await.unwrap();
    assert!(started.job_queue_enabled());
    assert!(started.cancel_requests_enabled());
    Running::spawn(started).finish().await;
    let bound = Server::bind(&config.http, pg.pool_connected().await, instruction_key())
        .await
        .unwrap();
    assert!(!bound.job_queue_enabled());
    assert!(!bound.cancel_requests_enabled());
}

// ---------------------------------------------------------------------------------------------
// The vehicle lock's release (design 8.8): V15 and V16

const LOCK_VIN: &str = "1HGCM82633A004352";

/// Gives the job a VIN and makes it the holder of that VIN's lock for an hour.
async fn hold_lock(w: &World, job: &str, vin: &str) {
    sqlx::query("UPDATE jobs SET vin = $2 WHERE id = $1::uuid")
        .bind(job)
        .bind(vin)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO vehicle_locks (tenant_id, vin, job_id, agent_id, expires_at) \
         SELECT tenant_id, vin, id, agent_id, now() + interval '1 hour' FROM jobs \
         WHERE id = $1::uuid",
    )
    .bind(job)
    .execute(&w.pool)
    .await
    .unwrap();
}

/// The job IDs that hold a lock, as one line.
async fn holders(w: &World) -> String {
    w.sql("SELECT coalesce(string_agg(job_id::text, ',' ORDER BY job_id), '') FROM vehicle_locks")
        .await
}

// V15: an agent's rejection ends the job and frees its lock; the queue's other ends do too.
#[tokio::test]
async fn a_rejection_frees_the_vehicle_lock_of_the_job_it_ends() {
    let u = up(LONG).await;
    let job = add_job(&u.w, &u.id, 1, b"a").await;
    hold_lock(&u.w, &job, LOCK_VIN).await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (id, _) = command(&mut client).await;
    assert_eq!(holders(&u.w).await, job);
    reject(&mut client, &id, "badSignature").await;
    until_row(
        &u.w,
        &job,
        "failed|1|true|false|instructionRejected|badSignature|true",
    )
    .await;
    assert_eq!(holders(&u.w).await, "");
    let ends = [ended_line("failed", Some("instructionRejected"), true)];
    assert_eq!(job_ends(&u.w, &job).await, ends);
    // The same refusal again, then something positive after it.
    reject(&mut client, &id, "badSignature").await;
    let next = add_job(&u.w, &u.id, 2, b"b").await;
    let (next_id, _) = command(&mut client).await;
    ack(&mut client, &next_id).await;
    until_row(&u.w, &next, DELIVERED).await;
    assert_eq!(job_ends(&u.w, &job).await, ends);
    u.finish().await;
}

// ADR-591: a job whose send was never acknowledged may be held by its agent. The sweep of its
// retired key leaves it with its lock, it is not sent again, and the agent's `reconcile` ends it
// only if it does not name it.
#[tokio::test]
async fn a_sent_job_of_a_retired_key_is_ended_only_by_a_reconcile_that_does_not_name_it() {
    let (log, _guard) = capture();
    let u = up(LONG).await;
    let t = token(&u).await;
    let (other_id, _) = second_agent(&u).await;
    let gone = add_job(&u.w, &u.id, 1, b"gone").await;
    let listed = add_job(&u.w, &u.id, 2, b"listed").await;
    let cancelled = add_job(&u.w, &u.id, 3, b"cancelled").await;
    hold_lock(&u.w, &gone, LOCK_VIN).await;
    hold_lock(&u.w, &listed, "WVWZZZ1JZXW000001").await;
    let mut client = open(u.s.addr, &t).await;
    for _ in 0..3 {
        command(&mut client).await;
    }
    for job in [&gone, &listed, &cancelled] {
        until_row(&u.w, job, SENT).await;
    }
    // The connection drops with every delivery unanswered: the queue releases the marks.
    drop(client);
    let released = "received|1|false|false|||false";
    for job in [&gone, &listed, &cancelled] {
        until_row(&u.w, job, released).await;
    }
    sqlx::query(
        "UPDATE jobs SET cancel_requested_at = now(), cancel_requested_by = operator_id \
         WHERE id = $1::uuid",
    )
    .bind(&cancelled)
    .execute(&u.w.pool)
    .await
    .unwrap();
    // A job never sent, of an agent that is away, shows that the sweep ran.
    let unsent = add_job(&u.w, &other_id, 4, b"unsent").await;
    sqlx::query("UPDATE jobs SET signing_key_id = $1 WHERE id = ANY($2::uuid[])")
        .bind("0".repeat(64))
        .bind(vec![
            gone.clone(),
            listed.clone(),
            cancelled.clone(),
            unsent.clone(),
        ])
        .execute(&u.w.pool)
        .await
        .unwrap();
    until_row(&u.w, &unsent, RETIRED).await;
    for job in [&gone, &listed, &cancelled] {
        assert_eq!(row(&u.w, job).await, released);
    }
    let mut both = [gone.clone(), listed.clone()];
    both.sort();
    assert_eq!(holders(&u.w).await, both.join(","));

    let mut client = open(u.s.addr, &t).await;
    quiet_for(&mut client, 200).await;
    client
        .send(Message::Text(
            format!(r#"{{"type":"reconcile","heldJobs":["{listed}"]}}"#).into(),
        ))
        .await
        .unwrap();

    // One statement ends every job the reconcile ends.
    until_row(
        &u.w,
        &gone,
        "failed|1|false|false|instructionKeyRetired|the instruction was signed by a key that is no longer active|true",
    )
    .await;
    assert_eq!(row(&u.w, &listed).await, released);
    assert_eq!(
        row(&u.w, &cancelled).await,
        "cancelled|1|false|false|||true"
    );
    assert_eq!(holders(&u.w).await, listed);
    assert_eq!(
        job_ends(&u.w, &gone).await,
        [ended_line("failed", Some("instructionKeyRetired"), true)]
    );
    assert_eq!(
        job_ends(&u.w, &cancelled).await,
        [ended_line("cancelled", None, true)]
    );
    assert_eq!(job_ends(&u.w, &listed).await, Vec::<String>::new());
    // The key's end has a line of its own.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = log.text();
        if text
            .lines()
            .any(|line| line.contains("key was retired") && line.contains(&gone))
        {
            break;
        }
        assert!(Instant::now() < deadline, "{text}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    u.finish().await;
}

/// `state|failure code|finished` of the job.
async fn end_of(w: &World, job: &str) -> String {
    w.sql(&format!(
        "SELECT concat_ws('|', state, coalesce(failure_code, '-'), (finished_at IS NOT NULL)::text) \
         FROM jobs WHERE id = '{job}'"
    ))
    .await
}

// ADR-591: a `reconcile` leaves an unlisted job of an old key whose latest mark is after the
// connection began, and every one while no key is active; a delivered one it ends as not held,
// whatever its key.
#[tokio::test]
async fn a_reconcile_judges_a_retired_key_only_by_an_earlier_mark_and_an_active_key() {
    for no_active_key in [false, true] {
        let u = up(LONG).await;
        let sent = add_job(&u.w, &u.id, 1, b"sent").await;
        let later = add_job(&u.w, &u.id, 2, b"later").await;
        let delivered = add_job(&u.w, &u.id, 3, b"delivered").await;
        // One statement each, so that no pass delivers or sweeps a row half made.
        for (job, marked_at, delivered_at) in [
            (&sent, "now()", "NULL"),
            (&later, "now() + interval '1 hour'", "NULL"),
            (&delivered, "now()", "now()"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE jobs SET delivery_attempts = 1, delivery_marked_at = {marked_at}, \
                         delivered_at = {delivered_at}, signing_key_id = repeat('0', 64) \
                     WHERE id = '{job}'"
            )))
            .execute(&u.w.pool)
            .await
            .unwrap();
        }
        if no_active_key {
            u.w.pg
                .execute("UPDATE instruction_keys SET retired_at = now()")
                .await;
        }

        let mut client = open(u.s.addr, &token(&u).await).await;
        client.send(dropped_message()).await.unwrap();

        // One statement ends every job the reconcile ends, so the delivered job shows that all
        // were judged.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !end_of(&u.w, &delivered)
            .await
            .ends_with("|notHeldByAgent|true")
        {
            assert!(Instant::now() < deadline, "the reconcile ended nothing");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let sent_end = if no_active_key {
            "received|-|false"
        } else {
            "failed|instructionKeyRetired|true"
        };
        assert_eq!(end_of(&u.w, &sent).await, sent_end, "{no_active_key}");
        assert_eq!(end_of(&u.w, &later).await, "received|-|false");
        u.finish().await;
    }
}

// V15: the sweep of a retired key frees the lock, and the other jobs' locks stay.
#[tokio::test]
async fn the_sweep_of_a_retired_key_frees_the_vehicle_lock_of_each_job_it_ends() {
    let (u, passes) = up_counting(LONG).await;
    // The sweep runs at every tick, connected agent or not, so the job's key is retired only
    // once the job holds its lock: a sweep between a retired-key insert and the lock would end
    // the job with no lock to free, and the test would prove nothing.
    let stale = add_job(&u.w, &u.id, 1, b"stale").await;
    let fresh = add_job(&u.w, &u.id, 2, b"fresh").await;
    hold_lock(&u.w, &stale, LOCK_VIN).await;
    hold_lock(&u.w, &fresh, "WVWZZZ1JZXW000001").await;
    sqlx::query("UPDATE jobs SET signing_key_id = $2 WHERE id = $1::uuid")
        .bind(&stale)
        .bind("0".repeat(64))
        .execute(&u.w.pool)
        .await
        .unwrap();
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"fresh");
    until_row(&u.w, &stale, RETIRED).await;
    assert_eq!(holders(&u.w).await, fresh);
    // Later passes, which end nothing, write nothing more.
    more_passes(&passes).await;
    assert_eq!(
        job_ends(&u.w, &stale).await,
        [ended_line("failed", Some("instructionKeyRetired"), true)]
    );
    assert_eq!(job_ends(&u.w, &fresh).await, Vec::<String>::new());
    u.finish().await;
}

// V15: a job whose instruction is too large to send is ended and frees its lock.
#[tokio::test]
async fn a_job_ended_as_too_large_frees_its_vehicle_lock() {
    let (u, passes) = up_counting(LONG).await;
    let big = add_job(&u.w, &u.id, 1, &vec![0u8; 200_000]).await;
    let next = add_job(&u.w, &u.id, 2, b"next").await;
    hold_lock(&u.w, &big, LOCK_VIN).await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"next");
    until_row(
        &u.w,
        &big,
        "failed|0|false|false|internal|the instruction is too large to send|true",
    )
    .await;
    assert_eq!(holders(&u.w).await, "");
    until_row(&u.w, &next, SENT).await;
    // Later passes, which end nothing, write nothing more.
    more_passes(&passes).await;
    assert_eq!(
        job_ends(&u.w, &big).await,
        [ended_line("failed", Some("internal"), true)]
    );
    u.finish().await;
}

// V16: a job's end does not free the lock another job holds on the same VIN, and a rejection
// that ends nothing (the job is delivered) frees nothing.
#[tokio::test]
async fn an_end_frees_only_the_lock_its_own_job_holds_and_a_stale_rejection_frees_nothing() {
    let u = up(LONG).await;
    let rejected = add_job(&u.w, &u.id, 1, b"a").await;
    let delivered = add_job(&u.w, &u.id, 2, b"c").await;
    let marker = add_job(&u.w, &u.id, 3, b"m").await;
    // `rejected` shares its VIN with `marker`, which holds the lock; `delivered` holds its own.
    sqlx::query("UPDATE jobs SET vin = $2 WHERE id = $1::uuid")
        .bind(&rejected)
        .bind(LOCK_VIN)
        .execute(&u.w.pool)
        .await
        .unwrap();
    hold_lock(&u.w, &marker, LOCK_VIN).await;
    hold_lock(&u.w, &delivered, "WVWZZZ1JZXW000001").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    let (a_id, _) = command(&mut client).await;
    let (c_id, _) = command(&mut client).await;
    let (m_id, _) = command(&mut client).await;
    for job in [&rejected, &delivered, &marker] {
        until_row(&u.w, job, SENT).await;
    }
    sqlx::query("UPDATE jobs SET delivered_at = now() WHERE id = $1::uuid")
        .bind(&delivered)
        .execute(&u.w.pool)
        .await
        .unwrap();
    reject(&mut client, &a_id, "malformed").await;
    reject(&mut client, &c_id, "malformed").await;
    ack(&mut client, &m_id).await;
    until_row(&u.w, &marker, DELIVERED).await;
    until_row(
        &u.w,
        &rejected,
        "failed|1|true|false|instructionRejected|malformed|true",
    )
    .await;
    assert_eq!(row(&u.w, &delivered).await, DELIVERED);
    let mut expected = [delivered, marker];
    expected.sort();
    assert_eq!(holders(&u.w).await, expected.join(","));
    u.finish().await;
}

// The sweep's count (the log line carries it): nothing ended is not logged, N ended is N.
#[tokio::test]
async fn the_sweep_logs_the_number_of_jobs_it_ended_and_nothing_when_it_ended_none() {
    let (log, _guard) = capture();
    let u = up(LONG).await;
    let fresh = add_job(&u.w, &u.id, 1, b"fresh").await;
    let mut client = open(u.s.addr, &token(&u).await).await;
    assert_eq!(command(&mut client).await.1, b"fresh");
    until_row(&u.w, &fresh, SENT).await;
    assert!(
        !log.text().contains("were ended"),
        "nothing ended: {}",
        log.text()
    );
    // Three stale jobs in one statement, so that one pass sees all of them.
    let stale: Vec<String> = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
             confirmation_level, start_deadline, signed_job, signing_key_id, idempotency_key) \
         SELECT a.tenant_id, gen_random_uuid(), 'runSequence', a.id, o.id, 'vci', 'notifyOnly', \
             now() + interval '1 hour', '\\x01'::bytea, $2, gen_random_uuid()::text \
         FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id, generate_series(1, 3) \
         WHERE a.id = $1::uuid RETURNING id::text",
    )
    .bind(&u.id)
    .bind("0".repeat(64))
    .fetch_all(&u.w.pool)
    .await
    .unwrap();
    assert_eq!(stale.len(), 3);
    for job in &stale {
        until_row(&u.w, job, RETIRED).await;
    }
    // The line is written in the pass, before its commit that the rows above waited for.
    until_logged(&log, "were ended").await;
    let ended: Vec<String> = log
        .text()
        .lines()
        .filter(|l| l.contains("were ended"))
        .map(str::to_owned)
        .collect();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert!(ended[0].contains("jobs=3"), "{ended:?}");
    u.finish().await;
}

// ---------------------------------------------------------------------------------------------
// The capabilities report (ADR-521 items 5 and 6): the queue delivers a job only on a connection
// whose report lists its VCI as loadable and the schema version of each of its IR documents; a
// held job stays `received` with no attempt counted.

/// Sends a capabilities report that lists `vcis` as loadable and the schema versions `versions`.
async fn send_report(client: &mut Client, vcis: &[&str], versions: &[u32]) {
    let report = crate::control::report(vcis, versions);
    client.send(Message::Text(report.into())).await.unwrap();
}

/// Gives `job` the VCI `vci` and one IR document of schema version `version`.
async fn name_document(w: &World, job: &str, vci: &str, version: i32) {
    let digest = format!("{:064x}", version);
    sqlx::query(
        "INSERT INTO ir_documents (tenant_id, digest, extension_id, schema_version, variant_name, \
             source_format, storage_key) \
         SELECT tenant_id, $2, NULL, $3, 'v', 'odx', gen_random_uuid()::text FROM jobs \
         WHERE id = $1::uuid ON CONFLICT DO NOTHING",
    )
    .bind(job)
    .bind(&digest)
    .bind(version)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET vci_id = $2, ir_digests = ARRAY[$3] WHERE id = $1::uuid")
        .bind(job)
        .bind(vci)
        .bind(&digest)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// How many times the log says a job was held.
fn held_lines(log: &crate::redeem::Captured, why: &str) -> usize {
    log.text()
        .lines()
        .filter(|l| l.contains("a job is held, not delivered") && l.contains(why))
        .count()
}

async fn until_held(log: &crate::redeem::Captured, why: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while held_lines(log, why) < count {
        assert!(Instant::now() < deadline, "the hold was not logged: {why}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// C1: a connection that has sent no report gets no job; its report delivers it.
#[tokio::test]
async fn a_connection_without_a_report_gets_no_job_until_it_reports() {
    let u = up(LONG).await;
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let mut client = crate::control::open_unreported(u.s.addr, &token(&u).await).await;
    heartbeat(&mut client).await;
    tokio::time::sleep(PERIOD * 6).await;
    quiet_for(&mut client, 100).await;
    assert_eq!(row(&u.w, &a).await, FRESH);
    send_report(&mut client, &["vci"], &[1]).await;
    assert_eq!(command(&mut client).await.1, b"a");
    until_row(&u.w, &a, SENT).await;
    u.finish().await;
}

// C2: a VCI the report lacks, or lists as not loadable, holds the job, which is logged once per
// connection; a report that allows it delivers it, and the agent's other jobs are not held back.
#[tokio::test]
async fn a_job_whose_vci_the_report_does_not_list_as_loadable_is_held_until_a_report_allows_it() {
    let u = up(LONG).await;
    let (log, _guard) = capture();
    let held = add_job(&u.w, &u.id, 1, b"held").await;
    name_document(&u.w, &held, "other-vci", 1).await;
    let free = add_job(&u.w, &u.id, 2, b"free").await;
    let mut client = crate::control::open_unreported(u.s.addr, &token(&u).await).await;
    send_report(&mut client, &["vci"], &[1]).await;
    assert_eq!(command(&mut client).await.1, b"free");
    until_row(&u.w, &free, SENT).await;
    let why = "does not list the job's VCI as loadable";
    until_held(&log, why, 1).await;
    tokio::time::sleep(PERIOD * 6).await;
    assert_eq!(held_lines(&log, why), 1, "logged once for the connection");
    assert_eq!(row(&u.w, &held).await, FRESH);
    send_report(&mut client, &["vci", "other-vci"], &[1]).await;
    assert_eq!(command(&mut client).await.1, b"held");
    until_row(&u.w, &held, SENT).await;
    u.finish().await;
}

// C3: a document of a schema version the report lacks holds the job.
#[tokio::test]
async fn a_job_whose_documents_need_a_schema_version_the_report_lacks_is_held() {
    let u = up(LONG).await;
    let (log, _guard) = capture();
    let job = add_job(&u.w, &u.id, 1, b"job").await;
    name_document(&u.w, &job, "vci", 7).await;
    let mut client = crate::control::open_unreported(u.s.addr, &token(&u).await).await;
    send_report(&mut client, &["vci"], &[1, 6]).await;
    until_held(&log, "lacks an IR schema version", 1).await;
    quiet_for(&mut client, 100).await;
    assert_eq!(row(&u.w, &job).await, FRESH);
    send_report(&mut client, &["vci"], &[7]).await;
    assert_eq!(command(&mut client).await.1, b"job");
    until_row(&u.w, &job, SENT).await;
    u.finish().await;
}

// C4: the report of a connection is gone with it: the next connection gets nothing until it
// reports, and the latest report is stored on the agent's row.
#[tokio::test]
async fn a_report_is_stored_and_the_next_connection_needs_its_own() {
    let u = up(LONG).await;
    let t = token(&u).await;
    let mut first = crate::control::open_unreported(u.s.addr, &t).await;
    send_report(&mut first, &["vci"], &[1]).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    let stored = loop {
        let stored: Option<(serde_json::Value, bool, Option<String>)> = sqlx::query_as(
            "SELECT capabilities, capabilities_at IS NOT NULL, agent_version FROM agents \
             WHERE id = $1::uuid AND capabilities_at IS NOT NULL",
        )
        .bind(&u.id)
        .fetch_optional(&u.w.pool)
        .await
        .unwrap();
        if let Some(stored) = stored {
            break stored;
        }
        assert!(Instant::now() < deadline, "the report was not stored");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(stored.0["vcis"][0]["vciId"], "vci");
    assert_eq!(stored.2.as_deref(), Some("0.0.0-test"));
    drop(first);
    let a = add_job(&u.w, &u.id, 1, b"a").await;
    let mut second = crate::control::open_unreported(u.s.addr, &t).await;
    heartbeat(&mut second).await;
    tokio::time::sleep(PERIOD * 6).await;
    quiet_for(&mut second, 100).await;
    assert_eq!(row(&u.w, &a).await, FRESH);
    send_report(&mut second, &["vci"], &[1]).await;
    assert_eq!(command(&mut second).await.1, b"a");
    u.finish().await;
}

// C5: more held jobs than one scan looks at are each logged, a later pass reaching the ones the
// first passes did not.
#[tokio::test]
async fn every_held_job_is_logged_although_one_scan_reaches_only_some_of_them() {
    let u = up(LONG).await;
    let (log, _guard) = capture();
    let count = 70;
    for n in 0..count {
        add_job(&u.w, &u.id, n, format!("held-{n}").as_bytes()).await;
    }
    sqlx::query("UPDATE jobs SET vci_id = 'other-vci' WHERE agent_id = $1::uuid")
        .bind(&u.id)
        .execute(&u.w.pool)
        .await
        .unwrap();
    let mut client = crate::control::open_unreported(u.s.addr, &token(&u).await).await;
    send_report(&mut client, &["vci"], &[1]).await;
    let why = "does not list the job's VCI as loadable";
    until_held(&log, why, usize::try_from(count).unwrap()).await;
    tokio::time::sleep(PERIOD * 6).await;
    assert_eq!(
        held_lines(&log, why),
        usize::try_from(count).unwrap(),
        "each logged once"
    );
    u.finish().await;
}
