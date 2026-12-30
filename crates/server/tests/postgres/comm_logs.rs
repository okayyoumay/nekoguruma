//! `GET /api/v1/jobs/{jobId}/comm-logs` and `.../comm-logs/{generation}` over real TCP
//! (design 8.11, ADR-601), with the logs uploaded through the agent's upload routes into the
//! pinned object server where the store's answers matter.

use std::time::Duration;

use ngr_server_harness::http::Reply;
use serde_json::{Value, json};
use server::storage::{MultipartStore, ObjectKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::comm_log_uploads::{Who, raw_get, who};
use crate::job_read::{OTHER_TENANT, exec, headers, other_tenant, path};
use crate::job_result::{get, reader, sent, upload};
use crate::redeem::{capture, json};
use crate::uploads::{Fail, Fx, With, sha_of};

const UNKNOWN: &str = "00000000-0000-7000-8000-000000000000";

fn list_path(job: &str) -> String {
    format!("{}/comm-logs", path(job))
}

fn log_path(job: &str, generation: &str) -> String {
    format!("{}/comm-logs/{generation}", path(job))
}

async fn list(fx: &Fx, who: &Who, job: &str) -> Reply {
    get(fx, &list_path(job), Some(&who.cookie)).await
}

async fn log(fx: &Fx, who: &Who, job: &str, generation: &str) -> Reply {
    get(fx, &log_path(job, generation), Some(&who.cookie)).await
}

/// The request row of `job` at `generation` in `state`, as the Web API would have left it.
async fn requested(fx: &Fx, job: &str, generation: i64, state: &str) {
    exec(
        &fx.u,
        format!(
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, \
                 requested_by, state, refusal, sent_at, answered_at) \
             SELECT tenant_id, id, {generation}, agent_id, operator_id, '{state}', \
                 CASE WHEN '{state}' = 'refused' THEN 'noLog' END, now(), \
                 CASE WHEN '{state}' IN ('accepted', 'refused') THEN now() END \
             FROM jobs WHERE id = '{job}'"
        ),
    )
    .await;
}

/// A log of `size` bytes: lines of JSON, so that it is what a log is.
fn log_bytes(size: usize) -> Vec<u8> {
    b"{\"seq\":1,\"event\":\"header\"}\n"
        .iter()
        .copied()
        .cycle()
        .take(size)
        .collect()
}

/// A finished `commLog` row of generation 1 that records `bytes`, served by the fake store.
async fn fake_log(fx: &Fx, job: &str, bytes: &[u8]) {
    let size = i64::try_from(bytes.len()).unwrap();
    fx.row(job, 1, "commLog", size, "finished", 5 * 1024 * 1024)
        .await;
    exec(
        &fx.u,
        format!(
            "UPDATE job_objects SET digest = '{}' WHERE job_id = '{job}'",
            sha_of(bytes)
        ),
    )
    .await;
}

/// What a client gets of a GET: the head, and the bytes of the body that arrived before the
/// server ended the connection. `None` when no head arrived.
async fn transfer(fx: &Fx, target: &str, cookie: &str) -> Option<(String, Vec<u8>)> {
    let mut stream = TcpStream::connect(fx.u.s.addr).await.unwrap();
    stream
        .write_all(raw_get(fx.u.s.addr, target, Some(cookie)).as_bytes())
        .await
        .unwrap();
    let mut answer = Vec::new();
    // A connection that is cut may end in a reset, which keeps what arrived before it.
    let _ = tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
        .await
        .expect("the server ends the connection");
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body = answer.split_off(end + 4);
    Some((String::from_utf8(answer).unwrap(), body))
}

fn assert_not_available(r: &Reply, what: &str) {
    assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"), "{what}");
    assert_eq!(json(r)["code"], "COMM_LOG_NOT_AVAILABLE", "{what}");
}

#[tokio::test]
async fn a_listed_operator_sees_each_generation_and_reads_the_bytes_the_agent_uploaded() {
    let fx = Fx::new(With::Real).await;
    let job = fx.job().await;
    let bytes = log_bytes(200_000);
    requested(&fx, &job, 1, "accepted").await;
    upload(&fx, &job, "commLog", &bytes).await;
    // A generation asked for and refused, and one stored whose request row is gone.
    requested(&fx, &job, 3, "refused").await;
    fx.row(&job, 2, "commLog", 7, "finished", 5 * 1024 * 1024)
        .await;
    let rita = reader(&fx).await;
    let audits = fx.sql("SELECT count(*) FROM audit_log").await;

    let r = list(&fx, &rita, &job).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let second: Value = json(&r)["commLogs"][1].clone();
    assert_eq!(
        json(&r),
        json!({ "commLogs": [
            {
                "generation": 1,
                "requestState": "accepted",
                "sizeBytes": bytes.len(),
                "sha256": sha_of(&bytes),
            },
            {
                "generation": 2,
                "sizeBytes": 7,
                "sha256": second["sha256"],
            },
            { "generation": 3, "requestState": "refused" },
        ]})
    );

    let r = log(&fx, &rita, &job, "1").await;
    assert_eq!(r.status, 200, "{}", r.head);
    assert_eq!(r.body.as_bytes(), bytes);
    assert_eq!(r.header("content-type"), Some("application/x-ndjson"));
    let file = format!("attachment; filename=\"{job}.g1.commlog.jsonl\"");
    assert_eq!(r.header("content-disposition"), Some(file.as_str()));
    let length = bytes.len().to_string();
    assert_eq!(r.header("content-length"), Some(length.as_str()));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        r.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(fx.sql("SELECT count(*) FROM audit_log").await, audits);
    fx.finish().await;
}

#[tokio::test]
async fn whoever_cannot_read_the_job_gets_the_jobs_own_answer() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;
    let stranger = who(&fx.u, "bob", &["worker", "admin"]).await;
    let with = fx.job().await;
    requested(&fx, &with, 1, "accepted").await;
    fake_log(&fx, &with, b"{}\n").await;
    let without = fx.job().await;

    // Asserts that both routes answer `who` as the job read does for the same ID.
    async fn same(fx: &Fx, who: &Who, job: &str, what: &str) {
        let job_read = get(fx, &path(job), Some(&who.cookie)).await;
        for r in [list(fx, who, job).await, log(fx, who, job, "1").await] {
            assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
            assert_eq!(r.body, job_read.body, "{what}");
            assert_eq!(headers(&r), headers(&job_read), "{what}");
        }
    }

    same(&fx, &stranger, &with, "not on the allow-list, with a log").await;
    same(
        &fx,
        &stranger,
        &without,
        "not on the allow-list, without one",
    )
    .await;
    same(&fx, &rita, UNKNOWN, "an unknown ID").await;
    for malformed in ["not-a-job", "%FF", &with.to_uppercase()] {
        same(&fx, &rita, malformed, malformed).await;
    }

    other_tenant(&fx.u).await;
    exec(
        &fx.u,
        format!(
            "DELETE FROM job_objects WHERE job_id = '{with}'; \
             DELETE FROM comm_log_requests WHERE job_id = '{with}'; \
             UPDATE jobs SET tenant_id = '{OTHER_TENANT}' WHERE id = '{with}'"
        ),
    )
    .await;
    same(&fx, &rita, &with, "another tenant's job").await;
    fx.finish().await;
}

#[tokio::test]
async fn a_read_without_a_live_session_is_refused() {
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    for target in [list_path(&job), log_path(&job, "1")] {
        let r = get(&fx, &target, None).await;
        assert_eq!(r.status, 401, "{target}: {} {}", r.head, r.body);
        assert_eq!(r.header("www-authenticate"), Some("Ngr-Session"));
    }
    fx.finish().await;
}

#[tokio::test]
async fn a_generation_without_a_finished_log_has_none() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;

    let job = fx.job().await;
    let r = list(&fx, &rita, &job).await;
    assert_eq!(json(&r), json!({ "commLogs": [] }), "{}", r.head);
    requested(&fx, &job, 1, "requested").await;
    assert_not_available(&log(&fx, &rita, &job, "1").await, "only requested");

    for (generation, kind, state, what) in [
        (1, "commLog", "open", "an open upload"),
        (1, "commLog", "completing", "an upload being verified"),
        (1, "commLog", "failed", "a failed upload"),
        (1, "result", "finished", "a result only"),
        (2, "commLog", "finished", "another generation's log"),
    ] {
        let job = fx.job().await;
        fx.row(&job, generation, kind, 2, state, 1024).await;
        assert_not_available(&log(&fx, &rita, &job, "1").await, what);
    }

    let job = fx.job().await;
    fx.row(&job, 1, "commLog", 2, "finished", 1024).await;
    // Each would be generation 1, or none, to a laxer reading.
    for text in ["-1", "+1", "01", "001", "one", "99999999999999999999"] {
        assert_not_available(&log(&fx, &rita, &job, text).await, text);
    }
    // A segment that does not decode as text is answered as a job there is not.
    let r = log(&fx, &rita, &job, "%FF").await;
    let unknown = get(&fx, &path(UNKNOWN), Some(&rita.cookie)).await;
    assert_eq!((r.status, &r.body), (404, &unknown.body), "{}", r.head);
    fx.finish().await;
}

/// The store announces the recorded length and then gives other bytes. The head is already sent,
/// so a body that ends before its length is an incomplete transfer to any client, and the log
/// names the cause.
#[tokio::test]
async fn an_object_that_is_not_what_was_uploaded_is_broken_off_before_its_last_piece() {
    let recorded = log_bytes(1 << 20);
    let mut other = recorded.clone();
    other[recorded.len() - 2] ^= 1;
    for (served, cause) in [
        (other, "the SHA-256 differs"),
        (
            recorded[..recorded.len() - 100].to_vec(),
            "ends 100 bytes before the recorded length",
        ),
        (
            log_bytes(recorded.len() + 100),
            "is longer than the recorded length",
        ),
    ] {
        let (captured, _guard) = capture();
        let fx = Fx::new(With::Fake).await;
        let rita = reader(&fx).await;
        let job = fx.job().await;
        fake_log(&fx, &job, &recorded).await;
        fx.wrap.serve_get_announcing(served, recorded.len() as u64);

        let (head, body) = transfer(&fx, &log_path(&job, "1"), &rita.cookie)
            .await
            .unwrap_or_else(|| panic!("{cause}: no head"));
        assert!(head.starts_with("HTTP/1.1 200"), "{cause}: {head}");
        let length = format!("content-length: {}", recorded.len());
        assert!(head.to_lowercase().contains(&length), "{cause}: {head}");
        assert!(
            body.len() < recorded.len(),
            "{cause}: {} bytes arrived",
            body.len()
        );
        let text = captured.text();
        assert!(
            text.lines()
                .any(|line| line.contains("communication log read:")
                    && line.contains("broken off")
                    && line.contains(cause)),
            "{cause}: {text}"
        );
        // The slot of a broken read is free again.
        fx.wrap.serve_get(Some(recorded.clone()));
        for _ in 0..=server::comm_logs::MAX_CONCURRENT {
            let (_, body) = transfer(&fx, &log_path(&job, "1"), &rita.cookie)
                .await
                .unwrap();
            assert!(body == recorded, "{cause}: {} bytes", body.len());
        }
        fx.finish().await;
    }
}

/// A store that announces another length than the row's is found out before the answer.
#[tokio::test]
async fn an_object_of_another_length_than_recorded_is_500() {
    let recorded = log_bytes(1 << 20);
    for served in [
        recorded[..recorded.len() - 100].to_vec(),
        log_bytes(recorded.len() + 100),
    ] {
        let length = served.len();
        let (captured, _guard) = capture();
        let fx = Fx::new(With::Fake).await;
        let rita = reader(&fx).await;
        let job = fx.job().await;
        fake_log(&fx, &job, &recorded).await;
        fx.wrap.serve_get(Some(served));

        // More than run at once: a refused read keeps no slot.
        for _ in 0..=server::comm_logs::MAX_CONCURRENT {
            let r = log(&fx, &rita, &job, "1").await;
            assert_eq!(r.status, 500, "{length}: {} {}", r.head, r.body);
        }

        let cause = format!(
            "the store announces {length} bytes, {} are recorded",
            recorded.len()
        );
        let text = captured.text();
        assert!(
            text.lines()
                .any(|line| line.contains("communication log read:") && line.contains(&cause)),
            "{cause}: {text}"
        );
        fx.finish().await;
    }
}

/// An empty log has no piece to hold back, so it is judged before the answer.
#[tokio::test]
async fn an_empty_log_is_judged_before_it_is_answered() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    fake_log(&fx, &job, b"").await;
    fx.wrap.serve_get(Some(Vec::new()));
    let r = log(&fx, &rita, &job, "1").await;
    assert_eq!((r.status, r.body.as_str()), (200, ""), "{}", r.head);
    assert_eq!(r.header("content-length"), Some("0"));

    fx.wrap.serve_get(Some(b"x".to_vec()));
    let r = log(&fx, &rita, &job, "1").await;
    assert_eq!(r.status, 500, "{} {}", r.head, r.body);
    fx.finish().await;
}

#[tokio::test]
async fn a_store_that_cannot_read_is_503_and_one_that_lost_the_object_500() {
    for with in [With::Fake, With::Nothing] {
        let fx = Fx::new(with).await;
        let rita = reader(&fx).await;
        let job = fx.job().await;
        fx.row(&job, 1, "commLog", 2, "finished", 1024).await;
        fx.wrap.fail_get(Some(Fail::Io));
        let r = log(&fx, &rita, &job, "1").await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(r.header("retry-after"), None, "{}", r.head);
        fx.finish().await;
    }

    let (captured, _guard) = capture();
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    requested(&fx, &job, 1, "accepted").await;
    upload(&fx, &job, "commLog", b"{}\n").await;
    let key = fx.sql("SELECT storage_key FROM job_objects").await;
    fx.wrap
        .delete(&ObjectKey::parse(&key).unwrap())
        .await
        .unwrap();
    let r = log(&fx, &rita, &job, "1").await;
    assert_eq!(r.status, 500, "{} {}", r.head, r.body);
    assert!(
        captured.text().contains("does not hold the recorded log"),
        "{}",
        captured.text()
    );
    fx.finish().await;
}

/// The retention pass marks the row and then deletes the object (ADR-590); a read that found the
/// row before that, and the store after, answers as for a log that was never there.
#[tokio::test]
async fn a_log_removed_between_the_row_and_the_object_is_404() {
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    requested(&fx, &job, 1, "accepted").await;
    upload(&fx, &job, "commLog", b"{}\n").await;
    let key = fx.sql("SELECT storage_key FROM job_objects").await;
    let hold = fx.wrap.hold_gets();

    let (r, ()) = tokio::join!(log(&fx, &rita, &job, "1"), async {
        hold.entered().await;
        exec(
            &fx.u,
            "UPDATE job_objects SET state = 'removing', verdict = NULL, finished_at = NULL"
                .to_owned(),
        )
        .await;
        fx.wrap
            .delete(&ObjectKey::parse(&key).unwrap())
            .await
            .unwrap();
        hold.release();
    });

    assert_not_available(&r, "removed while it was opened");
    fx.finish().await;
}

#[tokio::test]
async fn a_read_beyond_the_ones_at_once_is_told_to_come_back() {
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    requested(&fx, &job, 1, "accepted").await;
    upload(&fx, &job, "commLog", b"{}\n").await;
    // Not completed, which the job's own result does not need.
    sent(&fx, &job, "result", b"{}").await;
    let hold = fx.wrap.hold_gets();
    let released = async {
        // As many reads as run at once are inside the store.
        for _ in 0..server::comm_logs::MAX_CONCURRENT {
            hold.entered().await;
        }
        let r = log(&fx, &rita, &job, "1").await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(r.header("retry-after"), Some("5"));
        hold.release();
    };
    let (first, second, ()) = tokio::join!(
        log(&fx, &rita, &job, "1"),
        log(&fx, &rita, &job, "1"),
        released
    );
    assert_eq!((first.status, second.status), (200, 200));
    // Their slots are free again.
    assert_eq!(log(&fx, &rita, &job, "1").await.status, 200);
    fx.finish().await;
}

/// The browser's viewer reads the first lines and cancels: a client that leaves frees its slot.
#[tokio::test]
async fn a_client_that_leaves_in_the_middle_gives_its_slot_back() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    // Far more than the sockets' buffers hold.
    let bytes = log_bytes(32 << 20);
    fake_log(&fx, &job, &bytes).await;
    fx.wrap.serve_get(Some(bytes));
    let target = log_path(&job, "1");

    let mut readers = Vec::new();
    for _ in 0..server::comm_logs::MAX_CONCURRENT {
        let mut stream = TcpStream::connect(fx.u.s.addr).await.unwrap();
        let request = raw_get(fx.u.s.addr, &target, Some(&rita.cookie));
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut start = [0u8; 12];
        stream.read_exact(&mut start).await.unwrap();
        assert_eq!(&start, b"HTTP/1.1 200");
        readers.push(stream);
    }
    assert_eq!(log(&fx, &rita, &job, "1").await.status, 503);
    drop(readers);

    // The server learns of the leaving when it next writes.
    fx.wrap.serve_get(Some(Vec::new()));
    exec(
        &fx.u,
        format!(
            "UPDATE job_objects SET size_bytes = 0, digest = '{}'",
            sha_of(b"")
        ),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while log(&fx, &rita, &job, "1").await.status == 503 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a slot comes free");
    assert_eq!(log(&fx, &rita, &job, "1").await.status, 200);
    fx.finish().await;
}
