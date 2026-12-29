//! The change feed (design 4.4, ADR-597): `GET /api/v1/changes` over real TCP against a
//! throwaway PostgreSQL, with the writes that append to it.

use std::collections::BTreeSet;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ngr_server_harness::http::{Reply, exchange};
use serde_json::{Value, json};

use crate::annotations::{add, body, delete, path as annotations_path};
use crate::comm_log_uploads::{Who, who};
use crate::job_read::{OTHER_TENANT, exec, other_tenant};
use crate::jobs::wait_for_lock;
use crate::redeem::json as document;
use crate::work_record_items::{ITEMS, RECORD_LOCK, item_body, item_path};
use crate::work_records::{Lab, made, problem, record_id as id, records_path, request_body};

const CHANGES: &str = "/api/v1/changes";
/// The statement a writer appends its change with.
const APPEND: &str = "WITH head AS";

fn cursor(number: i64) -> String {
    URL_SAFE_NO_PAD.encode(json!([1, number]).to_string())
}

/// A lab with the template [`ITEMS`] beside the example one.
async fn lab() -> Lab {
    let lab = Lab::new().await;
    lab.template_of("items", 1, ITEMS).await;
    lab
}

/// Creates the record `n` of [`ITEMS`] for the dataset.
async fn record(lab: &Lab, dataset: &str, n: u32) {
    let request = request_body(&id(n), "items", 1);
    made(&lab.post(&lab.alice, dataset, &request).await, 201);
}

async fn annotate(lab: &Lab, dataset: &str, n: u32) {
    let r = add(lab, &lab.alice, dataset, &body(n)).await;
    assert_eq!(r.status, 201, "{} {}", r.head, r.body);
}

async fn changes(lab: &Lab, who: &Who, query: &str) -> Reply {
    lab.get(Some(who), &format!("{CHANGES}{query}")).await
}

/// The changes and the next cursor of a 200.
fn page_of(r: &Reply) -> (Vec<Value>, String) {
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let mut page = document(r);
    let next = page["nextCursor"].as_str().expect("a cursor").to_owned();
    let changes = serde_json::from_value(page["changes"].take()).expect("changes");
    assert_eq!(page.as_object().unwrap().len(), 2, "{}", r.body);
    (changes, next)
}

async fn after(lab: &Lab, who: &Who, number: i64) -> (Vec<Value>, String) {
    page_of(&changes(lab, who, &format!("?cursor={}", cursor(number))).await)
}

/// The tenant's last number and the feed's rows, as one text that changes with any append.
async fn feed(lab: &Lab) -> String {
    lab.u
        .w
        .sql(
            "SELECT concat_ws('|', \
                 (SELECT string_agg(tenant_id || ':' || last_seq, ',') FROM change_feed_head), \
                 (SELECT string_agg(seq || ':' || kind, ',' ORDER BY seq) FROM change_feed))",
        )
        .await
}

fn annotation_change(dataset: &str, n: u32) -> Value {
    json!({ "kind": "annotationAdded", "datasetId": dataset, "annotationId": id(n) })
}

fn deletion_change(dataset: &str, n: u32) -> Value {
    json!({ "kind": "annotationDeleted", "datasetId": dataset, "annotationId": id(n) })
}

#[tokio::test]
async fn each_write_appends_a_change_that_names_what_to_read_again() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    // Without a cursor: no change and the head, which is 0 for a tenant with none.
    let (none, start) = page_of(&changes(&lab, &lab.alice, "").await);
    assert_eq!((none, start), (Vec::new(), cursor(0)));

    record(&lab, &dataset, 1).await;
    let item = item_path(&id(1), "note");
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(0, &json!("seen")))
        .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(1, &json!("twice")))
        .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    annotate(&lab, &dataset, 2).await;
    let r = delete(&lab, &lab.alice, &dataset, &id(2)).await;
    assert_eq!(r.status, 204, "{} {}", r.head, r.body);

    let written = |version: i32| {
        json!({ "kind": "workRecordItemWritten", "datasetId": dataset, "recordId": id(1),
            "itemId": "note", "itemVersion": version })
    };
    let all = vec![
        json!({ "kind": "workRecordCreated", "datasetId": dataset, "recordId": id(1) }),
        written(1),
        written(2),
        annotation_change(&dataset, 2),
        deletion_change(&dataset, 2),
    ];
    assert_eq!(after(&lab, &lab.alice, 0).await, (all.clone(), cursor(5)));
    assert_eq!(
        after(&lab, &lab.alice, 2).await,
        (all[2..].to_vec(), cursor(5))
    );
    // At the head: nothing, and the cursor that was sent.
    assert_eq!(after(&lab, &lab.alice, 5).await, (Vec::new(), cursor(5)));
    let (none, head) = page_of(&changes(&lab, &lab.alice, "").await);
    assert_eq!((none, head), (Vec::new(), cursor(5)));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_write_that_changes_nothing_appends_nothing() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    record(&lab, &dataset, 1).await;
    let item = item_path(&id(1), "note");
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(0, &json!("seen")))
        .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    annotate(&lab, &dataset, 2).await;
    let before = feed(&lab).await;

    // A repeat of each creation.
    let request = request_body(&id(1), "items", 1);
    made(&lab.post(&lab.alice, &dataset, &request).await, 200);
    let r = add(&lab, &lab.alice, &dataset, &body(2)).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    // An unchanged value, whatever the base version says.
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(0, &json!("seen")))
        .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    // Refusals.
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(0, &json!("new")))
        .await;
    problem(&r, 409, Some("STALE_ITEM_VERSION"), "stale");
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(1, &json!("too long")))
        .await;
    problem(&r, 422, Some("INVALID_ITEM_VALUE"), "invalid");
    let viewer = lab.member("vera", &["viewer"]).await;
    let r = add(&lab, &viewer, &dataset, &body(3)).await;
    problem(&r, 403, None, "viewer");
    let other = lab.dataset().await;
    let r = add(&lab, &lab.alice, &other, &body(2)).await;
    problem(&r, 422, Some("ANNOTATION_ID_IN_USE"), "taken");
    let r = lab.post(&lab.alice, &other, &request).await;
    problem(&r, 422, Some("RECORD_ID_IN_USE"), "taken");

    assert_eq!(feed(&lab).await, before);
    lab.u.finish().await;
}

/// Each write whose append or commit fails answers 503 and leaves nothing, and takes no number.
#[tokio::test]
async fn a_write_and_its_change_are_stored_together_or_not_at_all() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    record(&lab, &dataset, 1).await;
    annotate(&lab, &dataset, 4).await;
    let before = feed(&lab).await;
    let stored = async || {
        lab.u
            .w
            .sql(
                "SELECT concat_ws('|', (SELECT count(*) FROM work_records), \
                     (SELECT count(*) FROM work_record_items), \
                     (SELECT count(*) FROM work_record_history), \
                     (SELECT count(*) FROM annotations), \
                     (SELECT count(*) FROM annotations WHERE deleted_at IS NOT NULL), \
                     (SELECT count(*) FROM audit_log))",
            )
            .await
    };
    let untouched = stored().await;
    exec(
        &lab.u,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'refused'; END $$"
            .to_owned(),
    )
    .await;
    // The first fails the append itself, the second the commit that follows it.
    for trigger in [
        "CREATE TRIGGER refuse BEFORE INSERT ON change_feed_default \
         FOR EACH ROW EXECUTE FUNCTION refuse()",
        "CREATE CONSTRAINT TRIGGER refuse AFTER INSERT ON change_feed_default \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse()",
    ] {
        exec(&lab.u, trigger.to_owned()).await;
        let second = lab.dataset().await;
        let request = request_body(&id(2), "items", 1);
        let r = lab.post(&lab.alice, &second, &request).await;
        problem(&r, 503, None, "creation");
        let item = item_path(&id(1), "note");
        let r = lab
            .put(Some(&lab.alice), &item, &item_body(0, &json!("seen")))
            .await;
        problem(&r, 503, None, "item");
        let r = add(&lab, &lab.alice, &dataset, &body(3)).await;
        problem(&r, 503, None, "annotation");
        let r = delete(&lab, &lab.alice, &dataset, &id(4)).await;
        problem(&r, 503, None, "deletion");
        assert_eq!(stored().await, untouched, "{trigger}");
        assert_eq!(feed(&lab).await, before, "{trigger}");
        exec(
            &lab.u,
            "DROP TRIGGER refuse ON change_feed_default".to_owned(),
        )
        .await;
    }
    annotate(&lab, &dataset, 3).await;
    assert_eq!(
        after(&lab, &lab.alice, 2).await,
        (vec![annotation_change(&dataset, 3)], cursor(3))
    );
    lab.u.finish().await;
}

// A writer that has its number and has not committed holds the next writer of the tenant back,
// so no follower sees a number before a lower one.
#[tokio::test]
async fn a_later_writer_waits_for_the_one_numbered_before_it_to_commit() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    record(&lab, &dataset, 1).await;
    // The commit of an annotation's change waits for an advisory lock that the test holds.
    exec(
        &lab.u,
        "CREATE FUNCTION wait_here() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             IF NEW.kind = 'annotationAdded' THEN PERFORM pg_advisory_xact_lock(4242); END IF; \
             RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER wait_here AFTER INSERT ON change_feed_default \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_here()"
            .to_owned(),
    )
    .await;
    let mut held = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(4242)")
        .execute(&mut *held)
        .await
        .unwrap();

    let request = body(2);
    let item = item_path(&id(1), "note");
    let write = item_body(0, &json!("seen"));
    let (annotation, item_written) =
        tokio::join!(add(&lab, &lab.alice, &dataset, &request), async {
            wait_for_lock(&lab.u.w, "COMMIT").await;
            let (r, ()) = tokio::join!(lab.put(Some(&lab.alice), &item, &write), async {
                wait_for_lock(&lab.u.w, APPEND).await;
                // Only the record's creation has committed.
                assert_eq!(after(&lab, &lab.alice, 1).await, (Vec::new(), cursor(1)));
                held.commit().await.unwrap();
            });
            r
        });
    assert_eq!(annotation.status, 201, "{}", annotation.body);
    assert_eq!(item_written.status, 200, "{}", item_written.body);
    let (changes, next) = after(&lab, &lab.alice, 1).await;
    let kinds: Vec<&str> = changes
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["annotationAdded", "workRecordItemWritten"]);
    assert_eq!(next, cursor(3));
    lab.u.finish().await;
}

// A writer takes its number last: one that waits for its record holds no other writer back.
#[tokio::test]
async fn a_writer_that_waits_for_its_record_holds_no_number() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    record(&lab, &dataset, 1).await;
    let mut held = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM work_records FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let item = item_path(&id(1), "note");
    let write = item_body(0, &json!("seen"));
    let (r, ()) = tokio::join!(lab.put(Some(&lab.alice), &item, &write), async {
        wait_for_lock(&lab.u.w, RECORD_LOCK).await;
        annotate(&lab, &dataset, 2).await;
        assert_eq!(
            after(&lab, &lab.alice, 1).await,
            (vec![annotation_change(&dataset, 2)], cursor(2))
        );
        held.commit().await.unwrap();
    });
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    let (changes, next) = after(&lab, &lab.alice, 2).await;
    assert_eq!(changes[0]["kind"], "workRecordItemWritten");
    assert_eq!((changes.len(), next), (1, cursor(3)));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_follower_beside_concurrent_writers_sees_each_change_once() {
    const WRITES: u32 = 24;
    let lab = lab().await;
    let dataset = lab.dataset().await;
    let (at_lab, dataset) = (&lab, dataset.as_str());
    let writers = async {
        for batch in 0..WRITES / 4 {
            let n = batch * 4;
            tokio::join!(
                annotate(at_lab, dataset, n),
                annotate(at_lab, dataset, n + 1),
                annotate(at_lab, dataset, n + 2),
                annotate(at_lab, dataset, n + 3),
            );
        }
    };
    let follower = async {
        let mut at = cursor(0);
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        while seen.len() < WRITES as usize {
            let query = format!("?cursor={at}");
            let (changes, next) = page_of(&changes(at_lab, &at_lab.alice, &query).await);
            seen.extend(
                changes
                    .iter()
                    .map(|c| c["annotationId"].as_str().unwrap().to_owned()),
            );
            at = next;
            assert!(tokio::time::Instant::now() < deadline, "{seen:?}");
        }
        (seen, at)
    };
    let ((), (seen, at)) = tokio::join!(writers, follower);
    let each: BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(each, (0..WRITES).map(id).collect::<BTreeSet<_>>());
    assert_eq!(seen.len(), each.len(), "{seen:?}");
    assert_eq!(at, cursor(i64::from(WRITES)));
    lab.u.finish().await;
}

#[tokio::test]
async fn each_tenant_numbers_its_changes_apart() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    other_tenant(&lab.u).await;
    // A change of another tenant's dataset, far ahead in that tenant's numbering.
    exec(
        &lab.u,
        format!(
            "INSERT INTO datasets (tenant_id, id, kind, captured_at) \
             VALUES ('{OTHER_TENANT}', '{dataset}', 'procedure', now()); \
             INSERT INTO change_feed_head VALUES ('{OTHER_TENANT}', 40); \
             INSERT INTO change_feed (tenant_id, seq, dataset_id, kind, payload) \
             VALUES ('{OTHER_TENANT}', 40, '{dataset}', 'annotationAdded', '{{}}')"
        ),
    )
    .await;
    annotate(&lab, &dataset, 1).await;
    assert_eq!(
        after(&lab, &lab.alice, 0).await,
        (vec![annotation_change(&dataset, 1)], cursor(1))
    );
    // The other tenant's numbers are not this tenant's.
    let r = changes(&lab, &lab.alice, &format!("?cursor={}", cursor(2))).await;
    problem(&r, 410, Some("CURSOR_GONE"), "beyond");
    let heads = lab
        .u
        .w
        .sql(&format!(
            "SELECT last_seq FROM change_feed_head WHERE tenant_id = '{OTHER_TENANT}'"
        ))
        .await;
    assert_eq!(heads, "40");
    lab.u.finish().await;
}

#[tokio::test]
async fn a_query_that_is_no_cursor_of_the_feed_is_refused() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    // A tenant with no change: any number beyond 0 is beyond the head.
    let r = changes(&lab, &lab.alice, &format!("?cursor={}", cursor(1))).await;
    problem(&r, 410, Some("CURSOR_GONE"), "no change yet");
    annotate(&lab, &dataset, 1).await;
    let r = changes(&lab, &lab.alice, &format!("?cursor={}", cursor(2))).await;
    problem(&r, 410, Some("CURSOR_GONE"), "beyond the head");

    let good = cursor(0);
    let documents_cursor = URL_SAFE_NO_PAD.encode(json!(["name", "digest"]).to_string());
    for query in [
        "?cursor=".to_owned(),
        "?cursor=nonsense".to_owned(),
        format!("?cursor={documents_cursor}"),
        format!("?cursor={good}&cursor={good}"),
        format!("?cursor={}", URL_SAFE_NO_PAD.encode("[1, 0]")),
        format!("?cursor={good}&limit=10"),
        "?limit=10".to_owned(),
    ] {
        problem(&changes(&lab, &lab.alice, &query).await, 400, None, &query);
    }

    problem(&lab.get(None, CHANGES).await, 401, None, "no session");
    let raw = lab.raw_post(Some(&lab.alice), CHANGES, "application/json", "{}");
    assert_eq!(exchange(lab.u.s.addr, &raw).await.status, 405);
    lab.u.finish().await;
}

#[tokio::test]
async fn a_page_looks_at_500_changes_and_answers_those_the_caller_reads() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    // 501 changes of no dataset, which no one reads.
    exec(
        &lab.u,
        "INSERT INTO change_feed (tenant_id, seq, kind, payload) \
             SELECT t.id, n, 'annotationAdded', '{}' FROM tenants t, generate_series(1, 501) n; \
         INSERT INTO change_feed_head SELECT id, 501 FROM tenants"
            .to_owned(),
    )
    .await;
    annotate(&lab, &dataset, 1).await;

    assert_eq!(after(&lab, &lab.alice, 0).await, (Vec::new(), cursor(500)));
    assert_eq!(
        after(&lab, &lab.alice, 500).await,
        (vec![annotation_change(&dataset, 1)], cursor(502))
    );
    lab.u.finish().await;
}

#[tokio::test]
async fn a_change_is_served_to_whoever_reads_its_dataset_when_it_is_read() {
    let lab = lab().await;
    let dataset = lab.dataset().await;
    annotate(&lab, &dataset, 1).await;
    let served = (vec![annotation_change(&dataset, 1)], cursor(1));

    // No role is asked for, and a scoped one is no hindrance.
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
        assert_eq!(after(&lab, caller, 0).await, served);
    }
    // Off the agent's list: the changes are not there, and the cursor passes them.
    let outside = who(&lab.u, "mallory", &["worker"]).await;
    assert_eq!(after(&lab, &outside, 0).await, (Vec::new(), cursor(1)));
    exec(
        &lab.u,
        format!(
            "DELETE FROM agent_allowed_operators WHERE operator_id = '{}'",
            viewer.id
        ),
    )
    .await;
    assert_eq!(after(&lab, &viewer, 0).await, (Vec::new(), cursor(1)));
    assert_eq!(
        lab.get(Some(&viewer), &annotations_path(&dataset))
            .await
            .status,
        404
    );
    assert_eq!(
        lab.get(Some(&viewer), &records_path(&dataset)).await.status,
        404
    );

    // The jobs of a revoked agent stay readable, and so do their changes.
    exec(
        &lab.u,
        format!(
            "UPDATE agents SET revoked_at = now() WHERE id = '{}'",
            lab.u.id
        ),
    )
    .await;
    assert_eq!(after(&lab, &lab.alice, 0).await, served);

    // A dataset that is not read under a job's rule serves no one: of another kind, or of no job.
    for change in ["kind = 'series'", "kind = 'procedure', job_id = NULL"] {
        exec(
            &lab.u,
            format!("UPDATE datasets SET {change} WHERE id = '{dataset}'"),
        )
        .await;
        assert_eq!(
            after(&lab, &lab.alice, 0).await,
            (Vec::new(), cursor(1)),
            "{change}"
        );
    }
    lab.u.finish().await;
}
