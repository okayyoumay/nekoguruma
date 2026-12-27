//! The record-template store (design 4.3.1, ADR-584) over real TCP against a throwaway
//! PostgreSQL. Operators are made by SQL and given a session in the server's table.

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, exchange_bytes, host_header};
use serde_json::{Value, json};
use server::record_templates::MAX_BODY;

use crate::comm_log_uploads::raw_get;
use crate::documents::{Operator, operator_at};
use crate::job_read::{OTHER_TENANT, other_tenant};
use crate::redeem::json;
use crate::session::Up;

const PATH: &str = "/api/v1/record-templates";

struct Lab {
    u: Up,
    admin: Operator,
    /// Signed in, with the role `worker` only.
    worker: Operator,
}

impl Lab {
    async fn new() -> Lab {
        let u = Up::new().await;
        let tenant =
            u.w.sql(&format!(
                "SELECT tenant_id::text FROM agents WHERE id = '{}'",
                u.id
            ))
            .await;
        let admin = person(&u, &tenant, "ada", &[("admin", "{}")]).await;
        let worker = person(&u, &tenant, "wanda", &[("worker", "{}")]).await;
        Lab { u, admin, worker }
    }

    async fn post(&self, who: Option<&Operator>, content_type: &str, body: &str) -> Reply {
        let addr = self.u.s.addr;
        let mut raw = format!(
            "POST {PATH} HTTP/1.1\r\n{}\r\nConnection: close\r\nOrigin: {}\r\n\
             Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            host_header(addr),
            pinned_origin(addr.port()),
            body.len()
        );
        if let Some(who) = who {
            raw.push_str(&format!("Cookie: {}\r\n", who.cookie));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        exchange(addr, &raw).await
    }

    /// The administrator stores `body`.
    async fn store(&self, body: &str) -> Reply {
        self.post(Some(&self.admin), "application/json", body).await
    }

    async fn get(&self, who: Option<&Operator>, path: &str) -> Reply {
        let addr = self.u.s.addr;
        let cookie = who.map(|who| who.cookie.as_str());
        exchange(addr, &raw_get(addr, path, cookie)).await
    }

    /// The rows of the store, and the audit rows of its stores.
    async fn counts(&self) -> (String, String) {
        let rows = self.u.w.sql("SELECT count(*) FROM record_templates").await;
        let audits = self
            .u
            .w
            .sql("SELECT count(*) FROM audit_log WHERE action = 'recordTemplateStored'")
            .await;
        (rows, audits)
    }
}

async fn person(u: &Up, tenant: &str, name: &str, roles: &[(&str, &str)]) -> Operator {
    operator_at(&u.w.pool, &u.operator_sessions, tenant, name, roles).await
}

/// A template of `id` whose text differs with `label`.
fn template(id: &str, label: u32) -> String {
    json!({
        "schemaVersion": 1,
        "id": id,
        "items": [{ "id": "note", "labelId": label, "type": "text" }],
    })
    .to_string()
}

fn version_path(id: &str, version: i64) -> String {
    format!("{PATH}/{id}/versions/{version}")
}

/// The stored version that a 201 or 200 names.
fn stored(r: &Reply, status: u16) -> Value {
    assert_eq!(r.status, status, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let value = json(r);
    let location = version_path(
        value["id"].as_str().unwrap(),
        value["version"].as_i64().unwrap(),
    );
    assert_eq!(r.header("location"), Some(location.as_str()));
    value
}

fn problem(r: &Reply, status: u16, code: Option<&str>, what: &str) {
    assert_eq!(r.status, status, "{what}: {} {}", r.head, r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/problem+json"),
        "{what}"
    );
    assert_eq!(json(r)["code"].as_str(), code, "{what}");
}

#[tokio::test]
async fn a_changed_body_is_the_next_version_and_the_same_bytes_are_the_latest_one() {
    let lab = Lab::new().await;
    let first = template("com.example.a", 1);
    let second = template("com.example.a", 2);

    let one = stored(&lab.store(&first).await, 201);
    assert_eq!(one["version"], 1);
    assert_eq!(one["id"], "com.example.a");
    // The same bytes again: the same version, and nothing written.
    let again = stored(&lab.store(&first).await, 200);
    assert_eq!(again, one);
    assert_eq!(lab.counts().await, ("1".to_owned(), "1".to_owned()));

    let two = stored(&lab.store(&second).await, 201);
    assert_eq!(two["version"], 2);
    assert_ne!(two["digest"], one["digest"]);
    // The times have one fixed form, so their text is in their order.
    assert!(two["createdAt"].as_str() >= one["createdAt"].as_str());
    // The bytes of an earlier version that is not the latest are a new version.
    let three = stored(&lab.store(&first).await, 201);
    assert_eq!(three["version"], 3);
    assert_eq!(three["digest"], one["digest"]);
    assert_eq!(lab.counts().await, ("3".to_owned(), "3".to_owned()));

    // Each version is read as it was sent, by an operator who is no administrator.
    for (version, body) in [(1, &first), (2, &second), (3, &first)] {
        let r = lab
            .get(Some(&lab.worker), &version_path("com.example.a", version))
            .await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(&r.body, body);
    }
    let audit = lab
        .u
        .w
        .sql(&format!(
            "SELECT count(*) FROM audit_log WHERE action = 'recordTemplateStored' \
             AND operator_id = '{}' AND detail = jsonb_build_object('templateId', \
             'com.example.a', 'version', 2, 'digest', '{}')",
            lab.admin.id(),
            two["digest"].as_str().unwrap()
        ))
        .await;
    assert_eq!(audit, "1");
    lab.u.finish().await;
}

#[tokio::test]
async fn only_an_unscoped_administrator_stores_and_only_the_signed_in_read() {
    let lab = Lab::new().await;
    let body = template("t", 1);
    let tenant = lab.admin.tenant().to_owned();
    let scoped = person(&lab.u, &tenant, "sam", &[("admin", r#"{"oem":["X"]}"#)]).await;
    for (who, what) in [(&lab.worker, "a worker"), (&scoped, "a scoped admin")] {
        let r = lab.post(Some(who), "application/json", &body).await;
        problem(&r, 403, None, what);
    }
    // A body over the limit is announced and never sent: the permission is judged first.
    let addr = lab.u.s.addr;
    let head = format!(
        "POST {PATH} HTTP/1.1\r\n{}\r\nConnection: close\r\nOrigin: {}\r\nCookie: {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        host_header(addr),
        pinned_origin(addr.port()),
        scoped.cookie,
        MAX_BODY + 1
    );
    let r = exchange_bytes(addr, &head, b"", false).await;
    problem(&r, 403, None, "a scoped admin's oversized body");
    assert_eq!(r.header("connection"), Some("close"));
    let r = lab.post(None, "application/json", &body).await;
    problem(&r, 401, None, "no session");
    for path in [PATH.to_owned(), version_path("t", 1)] {
        problem(&lab.get(None, &path).await, 401, None, &path);
    }
    assert_eq!(lab.counts().await, ("0".to_owned(), "0".to_owned()));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_body_that_is_no_template_stores_nothing() {
    let lab = Lab::new().await;
    let with = |items: Value| json!({ "schemaVersion": 1, "id": "t", "items": items }).to_string();
    let item = json!({ "id": "a", "type": "text" });
    let invalid = Some("INVALID_RECORD_TEMPLATE");
    for (what, body) in [
        ("not JSON", "{".to_owned()),
        (
            "an unknown member",
            json!({ "schemaVersion": 1, "id": "t", "items": [item], "x": 1 }).to_string(),
        ),
        (
            "another schema version",
            json!({ "schemaVersion": 2, "id": "t", "items": [item] }).to_string(),
        ),
        (
            "an unknown type",
            with(json!([{ "id": "a", "type": "date" }])),
        ),
        (
            "a choice without choices",
            with(json!([{ "id": "a", "type": "choice" }])),
        ),
        ("no items", with(json!([]))),
        ("a repeated item ID", with(json!([item, item]))),
        (
            "an ID that is no path segment",
            json!({ "schemaVersion": 1, "id": "a/b", "items": [item] }).to_string(),
        ),
        (
            "a fraction for the schema version",
            r#"{"schemaVersion":1.0,"id":"t","items":[{"id":"a","type":"text"}]}"#.to_owned(),
        ),
        (
            "a fraction for a label ID",
            r#"{"schemaVersion":1,"id":"t","items":[{"id":"a","type":"text","labelId":1002.0}]}"#
                .to_owned(),
        ),
    ] {
        problem(&lab.store(&body).await, 400, invalid, what);
    }
    let r = lab
        .post(Some(&lab.admin), "text/plain", &template("t", 1))
        .await;
    problem(&r, 400, None, "another content type");

    // The limit: exactly `MAX_BODY` bytes pass, one more is refused.
    let padded = |len: usize| {
        let body = template("t", 1);
        format!("{body}{}", " ".repeat(len - body.len()))
    };
    let r = lab.store(&padded(MAX_BODY + 1)).await;
    problem(&r, 413, None, "a body over the limit");
    assert_eq!(lab.counts().await, ("0".to_owned(), "0".to_owned()));
    stored(&lab.store(&padded(MAX_BODY)).await, 201);
    lab.u.finish().await;
}

#[tokio::test]
async fn concurrent_stores_of_one_id_take_distinct_versions() {
    let lab = Lab::new().await;
    let bodies: Vec<String> = (0..8).map(|label| template("t", label)).collect();
    let mut replies = futures_util::future::join_all(bodies.iter().map(|body| lab.store(body)))
        .await
        .iter()
        .map(|r| {
            let value = stored(r, 201);
            (
                value["version"].as_i64().unwrap(),
                value["createdAt"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    replies.sort_unstable();
    let versions: Vec<i64> = replies.iter().map(|(version, _)| *version).collect();
    assert_eq!(versions, (1..=8).collect::<Vec<i64>>());
    // A later version has no earlier time, however long its store waited for its turn.
    assert!(replies.is_sorted_by_key(|(_, at)| at), "{replies:?}");

    // The same bytes many times at once are one version.
    let same = template("u", 1);
    let replies = futures_util::future::join_all((0..8).map(|_| lab.store(&same))).await;
    assert_eq!(replies.iter().filter(|r| r.status == 201).count(), 1);
    assert_eq!(replies.iter().filter(|r| r.status == 200).count(), 7);
    assert!(replies.iter().all(|r| json(r)["version"] == 1));
    assert_eq!(lab.counts().await, ("9".to_owned(), "9".to_owned()));
    lab.u.finish().await;
}

#[tokio::test]
async fn the_list_holds_the_latest_version_of_each_template_of_the_tenant() {
    let lab = Lab::new().await;
    for body in [
        template("b", 1),
        template("a", 1),
        template("b", 2),
        template("C", 1),
    ] {
        stored(&lab.store(&body).await, 201);
    }
    other_tenant(&lab.u).await;
    let other = person(&lab.u, OTHER_TENANT, "olga", &[("admin", "{}")]).await;
    let theirs = template("b", 9);
    let r = lab.post(Some(&other), "application/json", &theirs).await;
    // The other tenant's own first version.
    assert_eq!(stored(&r, 201)["version"], 1);

    let listed = async |who: &Operator| {
        let r = lab.get(Some(who), PATH).await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        json(&r)["templates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert!(t["createdAt"].as_str().unwrap().ends_with('Z'), "{t}");
                assert_eq!(t["digest"].as_str().unwrap().len(), 64);
                format!("{}@{}", t["id"].as_str().unwrap(), t["version"])
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&lab.worker).await, ["C@1", "a@1", "b@2"]);
    assert_eq!(listed(&other).await, ["b@1"]);

    // Another tenant's templates and versions are not there.
    let r = lab.get(Some(&other), &version_path("a", 1)).await;
    problem(&r, 404, None, "another tenant's template");
    let r = lab.get(Some(&other), &version_path("b", 1)).await;
    assert_eq!(r.body, theirs);
    for path in [
        version_path("b", 3),
        version_path("none", 1),
        version_path("b", 0),
        version_path("b", -1),
        version_path("b", i64::from(i32::MAX) + 1),
        format!("{PATH}/b/versions/01"),
        format!("{PATH}/b/versions/+1"),
        format!("{PATH}/b/versions/x"),
        format!("{PATH}/.b/versions/1"),
        format!("{PATH}/a%2Fb/versions/1"),
        format!("{PATH}/%FF/versions/1"),
    ] {
        problem(&lab.get(Some(&lab.worker), &path).await, 404, None, &path);
    }
    lab.u.finish().await;
}
