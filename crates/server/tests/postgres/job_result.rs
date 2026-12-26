//! `GET /api/v1/jobs/{jobId}/result` over real TCP, with the objects uploaded through the
//! agent's upload routes into the pinned object server (design 6.8, ADR-571).

use ngr_server_harness::http::{Reply, exchange};
use serde_json::json;
use server::storage::{MultipartStore, ObjectKey};
use server::uploads::MAX_RESULT_SIZE;

use crate::comm_log_uploads::{Who, raw_get, who};
use crate::job_read::{OTHER_TENANT, allow, exec, headers, other_tenant, path};
use crate::redeem::{capture, json};
use crate::storage::put_answer;
use crate::uploads::{Fail, Fx, With, decl, sha_of};

const UNKNOWN: &str = "00000000-0000-7000-8000-000000000000";

fn result_path(job: &str) -> String {
    format!("{}/result", path(job))
}

pub(crate) async fn get(fx: &Fx, target: &str, cookie: Option<&str>) -> Reply {
    exchange(fx.u.s.addr, &raw_get(fx.u.s.addr, target, cookie)).await
}

async fn result(fx: &Fx, who: &Who, job: &str) -> Reply {
    get(fx, &result_path(job), Some(&who.cookie)).await
}

/// An operator without a role who is on the allow-list of the fixture's agent.
pub(crate) async fn reader(fx: &Fx) -> Who {
    let reader = who(&fx.u, "rita", &[]).await;
    allow(&fx.u, &reader).await;
    reader
}

/// Begins the upload of `bytes` as the object of `kind` of `job` through the agent's routes and
/// sends its one part; its ID.
pub(crate) async fn sent(fx: &Fx, job: &str, kind: &str, bytes: &[u8]) -> String {
    let body = decl(job, 1, kind, bytes.len() as u64, &sha_of(bytes));
    let begun = fx.begin(&body).await;
    assert_eq!(begun.status, 201, "{} {}", begun.head, begun.body);
    let id = json(&begun)["uploadId"].as_str().unwrap().to_owned();
    let part = fx.part(&id, "1").await;
    assert_eq!(put_answer(&part, bytes.to_vec()).await.0, 200);
    id
}

/// [`sent`], to the end.
pub(crate) async fn upload(fx: &Fx, job: &str, kind: &str, bytes: &[u8]) {
    let id = sent(fx, job, kind, bytes).await;
    let done = fx.complete(&id).await;
    assert_eq!(done.status, 200, "{} {}", done.head, done.body);
}

fn assert_not_available(r: &Reply, what: &str) {
    assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"), "{what}");
    assert_eq!(
        json(r),
        json!({
            "type": "about:blank",
            "title": "The job has no result",
            "status": 404,
            "code": "RESULT_NOT_AVAILABLE",
        }),
        "{what}"
    );
}

#[tokio::test]
async fn a_listed_operator_reads_the_bytes_the_agent_uploaded() {
    let fx = Fx::new(With::Real).await;
    let job = fx.job().await;
    // Spacing and member order that a re-encoding would not keep.
    let bytes = "{ \"pc\" : 7,\n\"stack\":[ ], \"note\":\"\u{00e9}\" }";
    upload(&fx, &job, "result", bytes.as_bytes()).await;
    let rita = reader(&fx).await;
    let audits = fx.sql("SELECT count(*) FROM audit_log").await;

    let r = result(&fx, &rita, &job).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.body, bytes);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        r.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    let length = bytes.len().to_string();
    assert_eq!(r.header("content-length"), Some(length.as_str()));
    assert_eq!(fx.sql("SELECT count(*) FROM audit_log").await, audits);

    // The job's state plays no part: what was uploaded stays readable.
    exec(
        &fx.u,
        format!("UPDATE jobs SET state = 'failed', failure_code = 'procedure' WHERE id = '{job}'"),
    )
    .await;
    assert_eq!(result(&fx, &rita, &job).await.body, bytes);
    fx.finish().await;
}

#[tokio::test]
async fn a_job_without_a_finished_result_of_its_generation_has_none() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;

    let job = fx.job().await;
    assert_not_available(&result(&fx, &rita, &job).await, "nothing was uploaded");
    exec(
        &fx.u,
        format!(
            "UPDATE jobs SET state = 'completed', progress_permille = 1000, \
             finished_at = now() WHERE id = '{job}'"
        ),
    )
    .await;
    assert_not_available(&result(&fx, &rita, &job).await, "completed, no upload");

    for (generation, kind, state, what) in [
        (1, "result", "open", "an open upload"),
        (1, "result", "completing", "an upload being verified"),
        (1, "result", "failed", "a failed upload"),
        (1, "commLog", "finished", "a communication log only"),
        (2, "result", "finished", "another generation's result"),
    ] {
        let job = fx.job().await;
        fx.row(&job, generation, kind, 2, state, 1024).await;
        assert_not_available(&result(&fx, &rita, &job).await, what);
    }
    fx.finish().await;
}

#[tokio::test]
async fn whoever_cannot_read_the_job_gets_the_jobs_own_answer() {
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;
    let stranger = who(&fx.u, "bob", &["worker", "admin"]).await;
    let with = fx.job().await;
    fx.row(&with, 1, "result", 2, "finished", 1024).await;
    let without = fx.job().await;

    // Asserts that the result's answer to `who` is the job read's for the same ID.
    async fn same(fx: &Fx, who: &Who, job: &str, what: &str) {
        let job_read = get(fx, &path(job), Some(&who.cookie)).await;
        let r = result(fx, who, job).await;
        assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.body, job_read.body, "{what}");
        assert_eq!(headers(&r), headers(&job_read), "{what}");
    }

    same(&fx, &stranger, &with, "never listed, with a result").await;
    same(&fx, &stranger, &without, "never listed, without one").await;
    same(&fx, &rita, UNKNOWN, "an unknown ID").await;
    for malformed in ["not-a-job", "%FF", &with.to_uppercase()] {
        same(&fx, &rita, malformed, malformed).await;
    }

    other_tenant(&fx.u).await;
    exec(
        &fx.u,
        format!(
            "DELETE FROM job_objects WHERE job_id = '{with}'; \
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
    fx.row(&job, 1, "result", 2, "finished", 1024).await;
    let unknown = format!("ngr_session={}", "A".repeat(43));
    for cookie in [None, Some(unknown.as_str())] {
        let r = get(&fx, &result_path(&job), cookie).await;
        assert_eq!(r.status, 401, "{cookie:?}: {} {}", r.head, r.body);
        assert_eq!(r.header("www-authenticate"), Some("Ngr-Session"));
    }
    fx.finish().await;
}

/// The object under a finished row is replaced by another of the same length, and then by one of
/// another length: nothing of either is answered, and the log says why.
#[tokio::test]
async fn an_object_that_is_not_what_was_uploaded_is_not_answered() {
    let (log, _guard) = capture();
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    for (other, cause) in [
        ("{\"pc\":2}", "the SHA-256 differs"),
        ("{\"pc\":222222}", "the row records 8"),
    ] {
        let (job, donor) = (fx.job().await, fx.job().await);
        upload(&fx, &job, "result", b"{\"pc\":1}").await;
        upload(&fx, &donor, "result", other.as_bytes()).await;
        let key = fx
            .sql(&format!(
                "SELECT storage_key FROM job_objects WHERE job_id = '{donor}'"
            ))
            .await;
        exec(
            &fx.u,
            format!(
                "DELETE FROM job_objects WHERE job_id = '{donor}'; \
                 UPDATE job_objects SET storage_key = '{key}' WHERE job_id = '{job}'"
            ),
        )
        .await;
        // A warning of one kind is written at most once a minute, so only the first case's
        // line can be read.
        let r = result(&fx, &rita, &job).await;
        assert_eq!(r.status, 500, "{cause}: {} {}", r.head, r.body);
        assert_eq!(r.header("content-type"), Some("application/problem+json"));
        assert!(!r.body.contains("pc"), "{}", r.body);
        if cause == "the SHA-256 differs" {
            // The route's own lines: the object server's forwarded output names its objects.
            let text = log.text();
            let line = text
                .lines()
                .find(|line| line.contains("job result:"))
                .unwrap_or_else(|| panic!("no line of the route: {text}"));
            assert!(
                line.contains("does not match its record") && line.contains(cause),
                "{line}"
            );
            assert!(!line.contains(&key), "a key is in the log: {line}");
        }
    }
    fx.finish().await;
}

#[tokio::test]
async fn a_result_over_the_bound_is_refused_without_reading_the_store() {
    let (log, _guard) = capture();
    let fx = Fx::new(With::Fake).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    let over = i64::try_from(MAX_RESULT_SIZE).unwrap() + 1;
    fx.row(&job, 1, "result", over, "finished", 5 * 1024 * 1024)
        .await;
    let r = result(&fx, &rita, &job).await;
    assert_eq!(r.status, 500, "{} {}", r.head, r.body);
    assert!(log.text().contains("too large to serve"), "{}", log.text());
    fx.finish().await;
}

#[tokio::test]
async fn a_store_that_cannot_read_is_503_and_a_server_without_one_too() {
    for with in [With::Fake, With::Nothing] {
        let fx = Fx::new(with).await;
        let rita = reader(&fx).await;
        let job = fx.job().await;
        fx.row(&job, 1, "result", 2, "finished", 1024).await;
        let r = result(&fx, &rita, &job).await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(json(&r)["title"], "The object store is unavailable");
        fx.finish().await;
    }
}

#[tokio::test]
async fn a_read_beyond_the_ones_in_memory_is_told_to_come_back() {
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    upload(&fx, &job, "result", b"{}").await;
    let hold = fx.wrap.hold_gets();
    let released = async {
        // As many reads as run at once are inside the store.
        for _ in 0..server::job_results::MAX_CONCURRENT {
            hold.entered().await;
        }
        let r = result(&fx, &rita, &job).await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(r.header("retry-after"), Some("5"));
        hold.release();
    };
    let (first, second, ()) =
        tokio::join!(result(&fx, &rita, &job), result(&fx, &rita, &job), released);
    assert_eq!((first.status, second.status), (200, 200));
    // Their slots are free again.
    assert_eq!(result(&fx, &rita, &job).await.status, 200);
    fx.finish().await;
}

#[tokio::test]
async fn the_result_of_a_revoked_agents_job_stays_readable() {
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    upload(&fx, &job, "result", b"{}").await;
    exec(
        &fx.u,
        format!(
            "UPDATE agents SET revoked_at = now() WHERE id = '{}'",
            fx.u.id
        ),
    )
    .await;
    let r = result(&fx, &rita, &job).await;
    assert_eq!((r.status, r.body.as_str()), (200, "{}"), "{}", r.head);
    fx.finish().await;
}

#[tokio::test]
async fn a_finished_result_the_store_no_longer_holds_is_500() {
    let (log, _guard) = capture();
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    upload(&fx, &job, "result", b"{}").await;
    let key = fx.sql("SELECT storage_key FROM job_objects").await;
    fx.wrap
        .delete(&ObjectKey::parse(&key).unwrap())
        .await
        .unwrap();
    let r = result(&fx, &rita, &job).await;
    assert_eq!(r.status, 500, "{} {}", r.head, r.body);
    let text = log.text();
    assert!(
        text.lines().any(|line| line.contains("job result:")
            && line.contains("does not hold the recorded result")
            && line.contains("no such object")),
        "{text}"
    );
    fx.finish().await;
}

/// More failed reads than run at once leave every slot free.
#[tokio::test]
async fn a_failed_read_gives_its_slot_back() {
    let fx = Fx::new(With::Real).await;
    let rita = reader(&fx).await;
    let job = fx.job().await;
    upload(&fx, &job, "result", b"{}").await;
    fx.wrap.fail_get(Some(Fail::Io));
    for _ in 0..=server::job_results::MAX_CONCURRENT {
        let r = result(&fx, &rita, &job).await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(r.header("retry-after"), None, "{}", r.head);
    }
    fx.wrap.fail_get(None);
    assert_eq!(result(&fx, &rita, &job).await.status, 200);

    // So does a read that ends in a mismatch.
    exec(
        &fx.u,
        format!("UPDATE job_objects SET digest = '{}'", "0".repeat(64)),
    )
    .await;
    for _ in 0..=server::job_results::MAX_CONCURRENT {
        assert_eq!(result(&fx, &rita, &job).await.status, 500);
    }
    fx.finish().await;
}
