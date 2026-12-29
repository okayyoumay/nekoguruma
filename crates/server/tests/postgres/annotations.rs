//! Annotations (design 4.3, ADR-586, ADR-599) over real TCP against a throwaway PostgreSQL, with the
//! datasets the work-record tests make.

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, exchange_bytes, host_header};
use serde_json::{Value, json};
use server::annotations::MAX_BODY;

use crate::comm_log_uploads::{Who, who};
use crate::job_read::{OTHER_TENANT, exec, headers, other_tenant};
use crate::jobs::{wait_for_lock, wait_for_locks};
use crate::redeem::json as document;
use crate::support::request_with;
use crate::work_records::{
    Lab, TEMPLATE, UNKNOWN, free_ids_after_an_insert, made, problem, read_of, record_id as id,
    request_body,
};

/// The statement that the creating transaction reads and locks the dataset with.
const DATASET_LOCK: &str = "SELECT job_id::text FROM datasets";
const INSERT: &str = "INSERT INTO annotations";
const UPDATE: &str = "UPDATE annotations";

pub(crate) fn path(dataset: &str) -> String {
    format!("/api/v1/datasets/{dataset}/annotations")
}

/// A request for the annotation `n` with a text and a verdict.
pub(crate) fn body(n: u32) -> Value {
    json!({ "annotationId": id(n), "target": "DTC P0100", "text": "seen", "verdict": "ng" })
}

/// [`body`] with `member` set to `value`, or removed when `value` is `None`.
fn with(n: u32, member: &str, value: Option<Value>) -> Value {
    let mut request = body(n);
    let members = request.as_object_mut().unwrap();
    match value {
        Some(value) => members.insert(member.to_owned(), value),
        None => members.remove(member),
    };
    request
}

pub(crate) async fn add(lab: &Lab, who: &Who, dataset: &str, request: &Value) -> Reply {
    let raw = lab.raw_post(
        Some(who),
        &path(dataset),
        "application/json",
        &request.to_string(),
    );
    exchange(lab.u.s.addr, &raw).await
}

/// `who` deletes the annotation `annotation` (a path segment) of the dataset, sending `origin`.
async fn delete_from(
    lab: &Lab,
    who: Option<&Who>,
    origin: &str,
    dataset: &str,
    annotation: &str,
) -> Reply {
    let addr = lab.u.s.addr;
    let mut lines = vec![format!("Origin: {origin}")];
    lines.extend(who.map(|who| format!("Cookie: {}", who.cookie)));
    let target = format!("{}/{annotation}", path(dataset));
    let raw = request_with("DELETE", &host_header(addr), &target, None, &lines, "");
    exchange(addr, &raw).await
}

pub(crate) async fn delete(lab: &Lab, who: &Who, dataset: &str, annotation: &str) -> Reply {
    let origin = pinned_origin(lab.u.s.addr.port());
    delete_from(lab, Some(who), &origin, dataset, annotation).await
}

fn deleted(r: &Reply) {
    assert_eq!(r.status, 204, "{} {}", r.head, r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.body, "");
}

/// The annotations marked deleted, the audit rows of deletions and the feed's deletions.
async fn deletions(lab: &Lab) -> (String, String, String) {
    (
        lab.count("annotations WHERE deleted_at IS NOT NULL").await,
        lab.count("audit_log WHERE action = 'annotationDeleted'")
            .await,
        lab.count("change_feed WHERE kind = 'annotationDeleted'")
            .await,
    )
}

fn each(n: u32) -> (String, String, String) {
    (n.to_string(), n.to_string(), n.to_string())
}

/// The `Annotation` of a 201 or 200.
fn added(r: &Reply, status: u16) -> Value {
    assert_eq!(r.status, status, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    serde_json::from_str(&r.body).unwrap()
}

async fn listed(lab: &Lab, who: &Who, dataset: &str) -> Vec<Value> {
    let mut list = read_of(&lab.get(Some(who), &path(dataset)).await);
    serde_json::from_value(list["annotations"].take()).unwrap()
}

/// The annotations and the audit rows of their additions.
async fn counts(lab: &Lab) -> (String, String) {
    let audits = lab
        .count("audit_log WHERE action = 'annotationAdded'")
        .await;
    (lab.count("annotations").await, audits)
}

fn expect(annotations: u32, audits: u32) -> (String, String) {
    (annotations.to_string(), audits.to_string())
}

#[tokio::test]
async fn an_annotation_is_added_once_per_id_and_a_repeat_answers_it() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;

    let first = added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    let created_at = first["createdAt"].as_str().unwrap();
    assert!(created_at.ends_with('Z'), "{created_at}");
    assert_eq!(
        first,
        json!({
            "annotationId": id(1),
            "datasetId": dataset,
            "target": "DTC P0100",
            "text": "seen",
            "verdict": "ng",
            "authorId": lab.alice.id,
            "createdAt": created_at,
        })
    );
    let audit = lab
        .u
        .w
        .sql(&format!(
            "SELECT count(*) FROM audit_log a JOIN datasets d ON d.id = '{dataset}' \
             JOIN jobs j ON j.id = d.job_id \
             WHERE a.action = 'annotationAdded' AND a.operator_id = '{}' \
             AND a.job_id = j.id AND a.agent_id = j.agent_id AND a.vin = j.vin \
             AND a.detail = jsonb_build_object('annotationId', '{}', 'datasetId', '{dataset}')",
            lab.alice.id,
            id(1)
        ))
        .await;
    assert_eq!(audit, "1");

    // Another worker who reads the dataset gets it too, with its author.
    let bob = lab.member("bob", &["worker"]).await;
    for caller in [&lab.alice, &bob] {
        assert_eq!(
            added(&add(&lab, caller, &dataset, &body(1)).await, 200),
            first
        );
    }
    assert_eq!(counts(&lab).await, expect(1, 1));

    // A verdict or a text alone is enough, and the other reads as null.
    let verdict = with(2, "text", None);
    let second = added(&add(&lab, &bob, &dataset, &verdict).await, 201);
    assert_eq!(second["text"], Value::Null);
    let text = with(3, "verdict", Some(Value::Null));
    let third = added(&add(&lab, &bob, &dataset, &text).await, 201);
    assert_eq!(third["verdict"], Value::Null);
    // An absent member and a null one are the same request.
    let repeat = with(3, "verdict", None);
    assert_eq!(added(&add(&lab, &bob, &dataset, &repeat).await, 200), third);
    assert_eq!(
        listed(&lab, &lab.alice, &dataset).await,
        [first, second, third]
    );
    lab.u.finish().await;
}

#[tokio::test]
async fn an_id_that_is_taken_adds_nothing() {
    let lab = Lab::new().await;
    let (first, second) = (lab.dataset().await, lab.dataset().await);
    added(&add(&lab, &lab.alice, &first, &body(1)).await, 201);
    added(
        &add(&lab, &lab.alice, &first, &with(2, "text", None)).await,
        201,
    );
    // An annotation of a dataset the caller cannot read.
    let hidden = lab
        .dataset_row("tenant_id", "NULL", "procedure", &lab.job)
        .await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO annotations (tenant_id, id, dataset_id, target, verdict, author_id) \
             SELECT tenant_id, '{}', id, 'DTC P0100', 'ok', '{}' FROM datasets \
             WHERE id = '{hidden}'",
            id(3),
            lab.alice.id
        ),
    )
    .await;

    for (what, dataset, request) in [
        ("another dataset", &second, body(1)),
        (
            "another target",
            &first,
            with(1, "target", Some(json!("P0101"))),
        ),
        (
            "another text",
            &first,
            with(1, "text", Some(json!("other"))),
        ),
        ("no text", &first, with(1, "text", None)),
        (
            "another verdict",
            &first,
            with(1, "verdict", Some(json!("ok"))),
        ),
        ("no verdict", &first, with(1, "verdict", None)),
        ("a text where there was none", &first, body(2)),
        ("an annotation that is not the caller's", &first, body(3)),
    ] {
        let r = add(&lab, &lab.alice, dataset, &request).await;
        problem(&r, 422, Some("ANNOTATION_ID_IN_USE"), what);
        assert!(!r.body.contains(&hidden), "{what}: {}", r.body);
    }
    assert_eq!(counts(&lab).await, expect(3, 2));

    // Another tenant's annotation takes no ID of this tenant's.
    other_tenant(&lab.u).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO datasets (tenant_id, id, kind, captured_at) \
             VALUES ('{OTHER_TENANT}', '{first}', 'procedure', now()); \
             INSERT INTO annotations (tenant_id, id, dataset_id, target, verdict, author_id) \
             VALUES ('{OTHER_TENANT}', '{}', '{first}', 'theirs', 'ok', '{}')",
            id(4),
            lab.alice.id
        ),
    )
    .await;
    added(&add(&lab, &lab.alice, &first, &body(4)).await, 201);
    lab.u.finish().await;
}

#[tokio::test]
async fn a_body_that_is_no_annotation_adds_nothing() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    let long = |c: &str, n: usize| Some(json!(c.repeat(n)));
    let mut neither = with(1, "text", None);
    neither.as_object_mut().unwrap().remove("verdict");
    let refused = [
        (
            "an ID of version 4",
            with(
                1,
                "annotationId",
                Some(json!("01890a5d-ac96-474b-8bcc-000000000001")),
            ),
        ),
        (
            "an ID in upper case",
            with(1, "annotationId", Some(json!(id(1).to_uppercase()))),
        ),
        ("no ID", with(1, "annotationId", None)),
        ("no target", with(1, "target", None)),
        ("an empty target", with(1, "target", Some(json!("")))),
        (
            "a target of white space",
            with(1, "target", Some(json!(" \u{3000}"))),
        ),
        ("a LF in the target", with(1, "target", Some(json!("a\nb")))),
        ("a CR in the target", with(1, "target", Some(json!("a\rb")))),
        (
            "a tab in the target",
            with(1, "target", Some(json!("a\tb"))),
        ),
        (
            "a C1 control character in the target",
            with(1, "target", Some(json!("a\u{9b}b"))),
        ),
        // Beside a verdict, and with none.
        (
            "a text of white space",
            with(1, "text", Some(json!(" \r\n\t\u{2028}"))),
        ),
        ("only a text of white space", {
            let mut request = with(1, "verdict", None);
            request["text"] = json!("  ");
            request
        }),
        (
            "a C1 control character in the text",
            with(1, "text", Some(json!("a\u{9b}b"))),
        ),
        ("a null text and verdict", {
            let mut request = with(1, "text", Some(Value::Null));
            request["verdict"] = Value::Null;
            request
        }),
        ("a target too long", with(1, "target", long("é", 257))),
        (
            "a NUL in the target",
            with(1, "target", Some(json!("a\u{0}b"))),
        ),
        ("an empty text", with(1, "text", Some(json!("")))),
        ("a text too long", with(1, "text", long("é", 4001))),
        ("a NUL in the text", with(1, "text", Some(json!("a\u{0}b")))),
        (
            "a control character",
            with(1, "text", Some(json!("a\u{7}b"))),
        ),
        ("a text that is a number", with(1, "text", Some(json!(1)))),
        ("another verdict", with(1, "verdict", Some(json!("maybe")))),
        ("neither text nor verdict", neither),
        (
            "an unknown member",
            with(1, "authorId", Some(json!(lab.alice.id))),
        ),
        ("an array", json!([id(1), "P0100", "seen", null])),
    ];
    for (what, request) in refused {
        let r = add(&lab, &lab.alice, &dataset, &request).await;
        problem(&r, 400, None, what);
    }
    let raw = lab.raw_post(
        Some(&lab.alice),
        &path(&dataset),
        "text/plain",
        &body(1).to_string(),
    );
    problem(&exchange(lab.u.s.addr, &raw).await, 400, None, "not JSON");
    let padded = |length: usize| {
        let request = body(3).to_string();
        format!("{request}{}", " ".repeat(length - request.len()))
    };
    let post = async |sent: String| {
        let raw = lab.raw_post(Some(&lab.alice), &path(&dataset), "application/json", &sent);
        exchange(lab.u.s.addr, &raw).await
    };
    let r = post(padded(MAX_BODY + 1)).await;
    problem(&r, 413, None, "a body over the bound");
    assert_eq!(counts(&lab).await, expect(0, 0));
    added(&post(padded(MAX_BODY)).await, 201);

    // The bounds count scalar values, and line breaks and tabs are text.
    let mut longest = with(1, "text", long("\u{1f600}", 4000));
    longest["target"] = json!("é".repeat(256));
    let stored = added(&add(&lab, &lab.alice, &dataset, &longest).await, 201);
    assert_eq!(stored["target"], longest["target"]);
    assert_eq!(stored["text"], longest["text"]);
    let lines = with(2, "text", Some(json!("a\r\n\tb")));
    let stored = added(&add(&lab, &lab.alice, &dataset, &lines).await, 201);
    assert_eq!(stored["text"], "a\r\n\tb");
    lab.u.finish().await;
}

#[tokio::test]
async fn a_datasets_annotations_list_oldest_first_and_only_its_own() {
    let lab = Lab::new().await;
    let (dataset, other) = (lab.dataset().await, lab.dataset().await);
    assert_eq!(
        listed(&lab, &lab.alice, &dataset).await,
        Vec::<Value>::new()
    );
    for n in [1, 2, 3] {
        added(&add(&lab, &lab.alice, &dataset, &body(n)).await, 201);
    }
    added(&add(&lab, &lab.alice, &other, &body(4)).await, 201);
    // The third is the oldest; the other two are of one time, so their IDs order them.
    exec(
        &lab.u,
        format!(
            "UPDATE annotations SET created_at = CASE WHEN id = '{}' \
                 THEN '2026-01-01T00:00:00Z'::timestamptz \
                 ELSE '2026-01-02T00:00:00Z' END",
            id(3)
        ),
    )
    .await;
    // Another tenant's dataset of the same ID, with an annotation.
    other_tenant(&lab.u).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO datasets (tenant_id, id, kind, captured_at) \
             VALUES ('{OTHER_TENANT}', '{dataset}', 'procedure', now()); \
             INSERT INTO annotations (tenant_id, id, dataset_id, target, verdict, author_id) \
             VALUES ('{OTHER_TENANT}', '{}', '{dataset}', 'theirs', 'ok', '{}')",
            id(5),
            lab.alice.id
        ),
    )
    .await;

    let ids: Vec<Value> = listed(&lab, &lab.alice, &dataset)
        .await
        .iter_mut()
        .map(|annotation| annotation["annotationId"].take())
        .collect();
    assert_eq!(ids, [id(3), id(1), id(2)].map(Value::from));
    lab.u.finish().await;
}

#[tokio::test]
async fn whoever_cannot_read_the_job_cannot_tell_a_datasets_annotations_from_none() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    other_tenant(&lab.u).await;
    let theirs = lab
        .dataset_row(&format!("'{OTHER_TENANT}'"), "NULL", "procedure", &lab.job)
        .await;
    let no_job = lab
        .dataset_row("tenant_id", "NULL", "procedure", &lab.job)
        .await;
    let snapshot = lab
        .dataset_row("tenant_id", &format!("'{}'", lab.job), "snapshot", &lab.job)
        .await;
    let outside = who(&lab.u, "mallory", &["worker", "admin"]).await;
    let upper = dataset.to_uppercase();

    let mut hidden: Vec<(&Who, &str)> = [UNKNOWN, &upper, "%ff", &theirs, &no_job, &snapshot]
        .into_iter()
        .map(|dataset| (&lab.alice, dataset))
        .collect();
    hidden.push((&outside, &dataset));
    for (caller, target) in hidden {
        let no_job = lab
            .get(Some(caller), &format!("/api/v1/jobs/{UNKNOWN}"))
            .await;
        assert_eq!(no_job.status, 404, "{} {}", no_job.head, no_job.body);
        for r in [
            lab.get(Some(caller), &path(target)).await,
            add(&lab, caller, target, &body(9)).await,
        ] {
            assert_eq!(
                (headers(&r), r.body.as_str()),
                (headers(&no_job), no_job.body.as_str()),
                "{target}: {}",
                r.head
            );
        }
    }
    problem(&lab.get(None, &path(&dataset)).await, 401, None, "list");
    let raw = lab.raw_post(
        None,
        &path(&dataset),
        "application/json",
        &body(9).to_string(),
    );
    problem(&exchange(lab.u.s.addr, &raw).await, 401, None, "add");
    assert_eq!(counts(&lab).await, expect(1, 1));
    lab.u.finish().await;
}

#[tokio::test]
async fn listing_needs_no_role_and_adding_needs_an_unscoped_worker_before_the_body() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    let viewer = lab.member("vera", &["viewer"]).await;
    let none = lab.member("rita", &[]).await;
    let scoped = lab.member("sam", &[]).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO operator_roles (tenant_id, operator_id, role, scope) \
             SELECT tenant_id, id, 'worker', '{{\"oem\":[\"X\"]}}' FROM operators \
             WHERE id = '{}'",
            scoped.id
        ),
    )
    .await;
    let outside = who(&lab.u, "mallory", &["worker"]).await;
    for caller in [&viewer, &none, &scoped] {
        assert_eq!(listed(&lab, caller, &dataset).await.len(), 1);
        // The repeat of a request that added one, too.
        for n in [1, 2] {
            let r = add(&lab, caller, &dataset, &body(n)).await;
            problem(&r, 403, None, "add");
            assert_eq!(document(&r)["title"], "Not permitted to write annotations");
        }
    }
    let addr = lab.u.s.addr;
    for (caller, status) in [(&outside, 404), (&none, 403)] {
        let announced = format!(
            "POST {} HTTP/1.1\r\n{}\r\nOrigin: {}\r\nCookie: {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            path(&dataset),
            host_header(addr),
            pinned_origin(addr.port()),
            caller.cookie,
            MAX_BODY + 1
        );
        let r = exchange_bytes(addr, &announced, b"", false).await;
        problem(&r, status, None, "a body over the bound");
        // The request asks to keep the connection: the server ends it, the body unread.
        assert_eq!(r.header("connection"), Some("close"), "{status}");
    }
    assert_eq!(counts(&lab).await, expect(1, 1));
    lab.u.finish().await;
}

#[tokio::test]
async fn access_lost_while_an_annotation_arrives_writes_nothing() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    let bob = lab.member("bob", &["worker"]).await;
    for (caller, table, status) in [
        (&bob, "operator_roles", 403),
        (&lab.alice, "agent_allowed_operators", 404),
    ] {
        // The writing transaction waits for the dataset's row, after the check that precedes
        // the body.
        let mut hold = lab.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM datasets WHERE id = $1::uuid FOR UPDATE")
            .bind(&dataset)
            .execute(&mut *hold)
            .await
            .unwrap();
        let request = body(1);
        let (r, ()) = tokio::join!(add(&lab, caller, &dataset, &request), async {
            wait_for_lock(&lab.u.w, DATASET_LOCK).await;
            exec(
                &lab.u,
                format!("DELETE FROM {table} WHERE operator_id = '{}'", caller.id),
            )
            .await;
            hold.commit().await.unwrap();
        });
        problem(&r, status, None, table);
    }
    assert_eq!(counts(&lab).await, expect(0, 0));
    lab.u.finish().await;
}

#[tokio::test]
async fn an_add_that_waits_for_a_held_dataset_is_unavailable() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM datasets WHERE id = $1::uuid FOR UPDATE")
        .bind(&dataset)
        .execute(&mut *hold)
        .await
        .unwrap();
    let r = add(&lab, &lab.alice, &dataset, &body(1)).await;
    problem(&r, 503, None, "a held dataset");
    assert_eq!(document(&r)["title"], "Annotations unavailable");
    hold.rollback().await.unwrap();
    assert_eq!(counts(&lab).await, expect(0, 0));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_deletion_that_waits_for_a_held_dataset_is_unavailable() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM datasets WHERE id = $1::uuid FOR UPDATE")
        .bind(&dataset)
        .execute(&mut *hold)
        .await
        .unwrap();
    let r = delete(&lab, &lab.alice, &dataset, &id(1)).await;
    problem(&r, 503, None, "a held dataset");
    assert_eq!(document(&r)["title"], "Annotations unavailable");
    hold.rollback().await.unwrap();
    assert_eq!(deletions(&lab).await, each(0));
    lab.u.finish().await;
}

#[tokio::test]
async fn an_id_that_is_freed_while_the_annotation_is_added_is_used() {
    let lab = Lab::new().await;
    let gone = lab.dataset().await;
    added(&add(&lab, &lab.alice, &gone, &body(1)).await, 201);
    let dataset = lab.dataset().await;
    free_ids_after_an_insert(&lab, "annotations", &gone).await;
    let annotation = added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    assert_eq!(annotation["datasetId"], dataset.as_str());
    assert_eq!(lab.count("annotations").await, "1");
    lab.u.finish().await;
}

#[tokio::test]
async fn concurrent_adds_of_one_annotation_make_one() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    // Both inserts wait, then run at once.
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE annotations IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let request = body(1);
    let (a, b, ()) = tokio::join!(
        add(&lab, &lab.alice, &dataset, &request),
        add(&lab, &lab.alice, &dataset, &request),
        async {
            wait_for_locks(&lab.u.w, INSERT, 2).await;
            hold.commit().await.unwrap();
        }
    );
    let mut got = [a.status, b.status];
    got.sort_unstable();
    assert_eq!(got, [200, 201], "{} {}", a.body, b.body);
    assert_eq!(a.body, b.body);
    assert_eq!(counts(&lab).await, expect(1, 1));
    lab.u.finish().await;
}

#[tokio::test]
async fn an_add_that_races_the_datasets_removal_is_404_or_goes_with_it() {
    let lab = Lab::new().await;

    // The removal commits first.
    let dataset = lab.dataset().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM datasets WHERE id = $1::uuid")
        .bind(&dataset)
        .execute(&mut *hold)
        .await
        .unwrap();
    let request = body(1);
    let (r, ()) = tokio::join!(add(&lab, &lab.alice, &dataset, &request), async {
        wait_for_lock(&lab.u.w, DATASET_LOCK).await;
        hold.commit().await.unwrap();
    });
    problem(&r, 404, None, "removed first");
    assert_eq!(counts(&lab).await, expect(0, 0));

    // The addition commits first, the removal waiting for it.
    let dataset = lab.dataset().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE annotations IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let delete = format!("DELETE FROM datasets WHERE id = '{dataset}'");
    let request = body(2);
    let (r, ()) = tokio::join!(add(&lab, &lab.alice, &dataset, &request), async {
        wait_for_lock(&lab.u.w, INSERT).await;
        tokio::join!(exec(&lab.u, delete), async {
            wait_for_lock(&lab.u.w, "DELETE FROM datasets").await;
            hold.commit().await.unwrap();
        });
    });
    added(&r, 201);
    assert_eq!(counts(&lab).await, expect(0, 1));
    lab.u.finish().await;
}

#[tokio::test]
async fn removing_a_dataset_removes_its_annotations_and_nothing_else() {
    let lab = Lab::new().await;
    let (removed, kept) = (lab.dataset().await, lab.dataset().await);
    for (dataset, n) in [(&removed, 1), (&removed, 2), (&kept, 3)] {
        added(&add(&lab, &lab.alice, dataset, &body(n)).await, 201);
    }
    let record = request_body(&id(4), TEMPLATE, 1);
    made(&lab.post(&lab.alice, &kept, &record).await, 201);

    exec(
        &lab.u,
        format!("DELETE FROM datasets WHERE id = '{removed}'"),
    )
    .await;

    let left = lab
        .u
        .w
        .sql("SELECT string_agg(id::text, ',') FROM annotations")
        .await;
    assert_eq!(left, id(3));
    assert_eq!(lab.count("datasets").await, "1");
    assert_eq!(lab.count("work_records").await, "1");
    // The audit rows of the removed annotations stay.
    assert_eq!(counts(&lab).await, expect(1, 3));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_worker_deletes_an_annotation_once_and_the_list_leaves_it_out() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    let kept = added(&add(&lab, &lab.alice, &dataset, &body(2)).await, 201);

    // Not the author.
    let bob = lab.member("bob", &["worker"]).await;
    deleted(&delete(&lab, &bob, &dataset, &id(1)).await);
    assert_eq!(listed(&lab, &lab.alice, &dataset).await, [kept]);
    assert_eq!(deletions(&lab).await, each(1));
    let row = async || {
        lab.u
            .w
            .sql(&format!(
                "SELECT concat_ws('|', version, updated_at = deleted_at, \
                     deleted_at > created_at, deleted_at) \
                 FROM annotations WHERE id = '{}'",
                id(1)
            ))
            .await
    };
    let marked = row().await;
    assert!(marked.starts_with("2|t|t|"), "{marked}");
    let audit = lab
        .u
        .w
        .sql(&format!(
            "SELECT count(*) FROM audit_log a JOIN datasets d ON d.id = '{dataset}' \
             JOIN jobs j ON j.id = d.job_id \
             WHERE a.action = 'annotationDeleted' AND a.operator_id = '{}' \
             AND a.job_id = j.id AND a.agent_id = j.agent_id AND a.vin = j.vin \
             AND a.detail = jsonb_build_object('annotationId', '{}', 'datasetId', '{dataset}')",
            bob.id,
            id(1)
        ))
        .await;
    assert_eq!(audit, "1");

    // Again, by either: the same answer, and nothing is written.
    for caller in [&bob, &lab.alice] {
        deleted(&delete(&lab, caller, &dataset, &id(1)).await);
    }
    assert_eq!(row().await, marked);
    assert_eq!(deletions(&lab).await, each(1));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_repeat_of_the_creation_of_a_deleted_annotation_is_refused() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    deleted(&delete(&lab, &lab.alice, &dataset, &id(1)).await);

    let r = add(&lab, &lab.alice, &dataset, &body(1)).await;
    problem(&r, 409, Some("ANNOTATION_DELETED"), "repeat");
    assert!(!r.body.contains("seen"), "{}", r.body);
    // Another request under the ID is still told apart from a repeat.
    let other = with(1, "text", Some(json!("other")));
    let r = add(&lab, &lab.alice, &dataset, &other).await;
    problem(&r, 422, Some("ANNOTATION_ID_IN_USE"), "another content");

    assert_eq!(
        listed(&lab, &lab.alice, &dataset).await,
        Vec::<Value>::new()
    );
    assert_eq!(counts(&lab).await, expect(1, 1));
    assert_eq!(deletions(&lab).await, each(1));
    assert_eq!(lab.count("change_feed").await, "2");
    lab.u.finish().await;
}

#[tokio::test]
async fn a_deletion_that_is_refused_marks_nothing() {
    let lab = Lab::new().await;
    let (dataset, other) = (lab.dataset().await, lab.dataset().await);
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    added(&add(&lab, &lab.alice, &other, &body(2)).await, 201);
    let viewer = lab.member("vera", &["viewer"]).await;
    let none = lab.member("rita", &[]).await;
    let scoped = lab.member("sam", &[]).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO operator_roles (tenant_id, operator_id, role, scope) \
             SELECT tenant_id, id, 'worker', '{{\"oem\":[\"X\"]}}' FROM operators \
             WHERE id = '{}'",
            scoped.id
        ),
    )
    .await;
    for caller in [&viewer, &none, &scoped] {
        // Whether the annotation is there or not.
        for n in [1, 9] {
            let r = delete(&lab, caller, &dataset, &id(n)).await;
            problem(&r, 403, None, "no worker");
            assert_eq!(document(&r)["title"], "Not permitted to write annotations");
        }
    }

    // A worker who is not on the agent's list, and one of this tenant who is on no list.
    let outside = who(&lab.u, "mallory", &["worker", "admin"]).await;
    other_tenant(&lab.u).await;
    let theirs = lab
        .dataset_row(&format!("'{OTHER_TENANT}'"), "NULL", "procedure", &lab.job)
        .await;
    // Another tenant's annotation of a dataset with the ID of one of this tenant's.
    exec(
        &lab.u,
        format!(
            "INSERT INTO datasets (tenant_id, id, kind, captured_at) \
             VALUES ('{OTHER_TENANT}', '{dataset}', 'procedure', now()); \
             INSERT INTO annotations (tenant_id, id, dataset_id, target, verdict, author_id) \
             VALUES ('{OTHER_TENANT}', '{}', '{dataset}', 'theirs', 'ok', '{}')",
            id(3),
            lab.alice.id
        ),
    )
    .await;
    let upper = dataset.to_uppercase();
    for (caller, target) in [
        (&outside, dataset.as_str()),
        (&lab.alice, theirs.as_str()),
        (&lab.alice, UNKNOWN),
        (&lab.alice, upper.as_str()),
        (&lab.alice, "%ff"),
    ] {
        let no_job = lab
            .get(Some(caller), &format!("/api/v1/jobs/{UNKNOWN}"))
            .await;
        let r = delete(&lab, caller, target, &id(1)).await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (404, no_job.body.as_str()),
            "{target}: {}",
            r.head
        );
    }
    for (what, annotation) in [
        ("an unknown annotation", id(9)),
        ("an annotation of another dataset", id(2)),
        ("another tenant's annotation", id(3)),
        ("an ID in upper case", id(1).to_uppercase()),
        ("no UUID", "first".to_owned()),
    ] {
        let r = delete(&lab, &lab.alice, &dataset, &annotation).await;
        problem(&r, 404, Some("NO_SUCH_ANNOTATION"), what);
    }
    let origin = pinned_origin(lab.u.s.addr.port());
    let r = delete_from(&lab, None, &origin, &dataset, &id(1)).await;
    problem(&r, 401, None, "no session");
    let elsewhere = "http://attacker.example";
    let r = delete_from(&lab, Some(&lab.alice), elsewhere, &dataset, &id(1)).await;
    problem(&r, 403, None, "another origin");

    assert_eq!(deletions(&lab).await, each(0));
    lab.u.finish().await;
}

#[tokio::test]
async fn concurrent_deletions_of_one_annotation_write_one() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM annotations FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let annotation = id(1);
    let (a, b, ()) = tokio::join!(
        delete(&lab, &lab.alice, &dataset, &annotation),
        delete(&lab, &lab.alice, &dataset, &annotation),
        async {
            wait_for_locks(&lab.u.w, UPDATE, 2).await;
            hold.commit().await.unwrap();
        }
    );
    deleted(&a);
    deleted(&b);
    assert_eq!(deletions(&lab).await, each(1));
    lab.u.finish().await;
}

// A creation can commit after the deletion's update has looked for the row and before the deletion
// reads whether there is one.
#[tokio::test]
async fn a_deletion_that_overtakes_the_creation_it_names_marks_it() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    // A statement trigger runs even for an update of no row: the deletion's transaction waits in
    // it, between its statements, for a lock that the test holds.
    exec(
        &lab.u,
        "CREATE FUNCTION wait_here() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             PERFORM pg_advisory_xact_lock(4242); RETURN NULL; END $$; \
         CREATE TRIGGER wait_here AFTER UPDATE ON annotations \
             FOR EACH STATEMENT EXECUTE FUNCTION wait_here()"
            .to_owned(),
    )
    .await;
    let mut held = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(4242)")
        .execute(&mut *held)
        .await
        .unwrap();
    let annotation = id(1);
    let (removal, ()) = tokio::join!(delete(&lab, &lab.alice, &dataset, &annotation), async {
        wait_for_lock(&lab.u.w, UPDATE).await;
        added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
        held.commit().await.unwrap();
    });
    deleted(&removal);
    assert_eq!(
        listed(&lab, &lab.alice, &dataset).await,
        Vec::<Value>::new()
    );
    assert_eq!(counts(&lab).await, expect(1, 1));
    assert_eq!(deletions(&lab).await, each(1));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_repeat_of_the_creation_beside_a_deletion_writes_one_change() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    added(&add(&lab, &lab.alice, &dataset, &body(1)).await, 201);
    // Both wait for the table, then run at once.
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE annotations IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let (annotation, request) = (id(1), body(1));
    let (removal, repeat, ()) = tokio::join!(
        delete(&lab, &lab.alice, &dataset, &annotation),
        add(&lab, &lab.alice, &dataset, &request),
        async {
            wait_for_lock(&lab.u.w, UPDATE).await;
            wait_for_lock(&lab.u.w, INSERT).await;
            hold.commit().await.unwrap();
        }
    );
    deleted(&removal);
    // Ordered before the deletion, or after it.
    assert!(
        matches!(repeat.status, 200 | 409),
        "{} {}",
        repeat.head,
        repeat.body
    );
    assert_eq!(counts(&lab).await, expect(1, 1));
    assert_eq!(deletions(&lab).await, each(1));
    assert_eq!(lab.count("change_feed").await, "2");
    lab.u.finish().await;
}
