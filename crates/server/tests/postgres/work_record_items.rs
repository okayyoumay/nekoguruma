//! The item writes and the history of work records (design 4.3.1, ADR-585), over real TCP
//! against a throwaway PostgreSQL.

use ngr_server_harness::http::{Reply, exchange, exchange_bytes};
use serde_json::{Value, json};
use server::work_records::item::MAX_ITEM_BODY;

use crate::comm_log_uploads::Who;
use crate::job_read::exec;
use crate::jobs::{wait_for_lock, wait_for_locks};
use crate::work_records::{Lab, made, problem, read_of, record_id, record_path, request_body};

/// The statement that the writing transaction reads and locks the record with.
pub(crate) const RECORD_LOCK: &str = "SELECT dataset_id::text FROM work_records%FOR UPDATE";
/// A template with an item of each kind, two numbers with a bound and one item that is filled
/// automatically.
pub(crate) const ITEMS: &str = r#"{"schemaVersion":1,"id":"items","items":[
    {"id":"volts","type":"number","required":true,
     "criteria":{"min":0,"max":20,"pass":{"min":12.5}}},
    {"id":"amps","type":"number"},
    {"id":"cleared","type":"boolean","required":true},
    {"id":"verdict","type":"choice","choices":[{"value":"ok"},{"value":"ng"}]},
    {"id":"note","type":"text","criteria":{"maxLength":5}},
    {"id":"photo","type":"attachment"},
    {"id":"swVersion","type":"text","autoFill":{"source":"vehicleMeta","metaKey":"swVersion"}}
]}"#;

pub(crate) fn item_path(record: &str, item: &str) -> String {
    format!("/api/v1/records/{record}/items/{item}")
}

pub(crate) fn history_path(record: &str) -> String {
    format!("/api/v1/records/{record}/history")
}

pub(crate) fn item_body(base_version: i64, value: &Value) -> String {
    json!({ "baseVersion": base_version, "value": value }).to_string()
}

fn reasoned(base_version: i64, value: &Value, reason: &str) -> String {
    json!({ "baseVersion": base_version, "value": value, "reason": reason }).to_string()
}

/// The `WorkRecordItem` of a 200.
fn item_of(r: &Reply) -> Value {
    read_of(r)
}

/// A lab with the record 1 of the template [`ITEMS`].
pub(crate) async fn lab() -> (Lab, String, String) {
    let lab = Lab::new().await;
    lab.template_of("items", 1, ITEMS).await;
    let dataset = lab.dataset().await;
    let record = record_id(1);
    let body = request_body(&record, "items", 1);
    made(&lab.post(&lab.alice, &dataset, &body).await, 201);
    (lab, dataset, record)
}

impl Lab {
    pub(crate) fn raw_put(
        &self,
        who: Option<&Who>,
        path: &str,
        content_type: &str,
        body: &str,
    ) -> String {
        let addr = self.u.s.addr;
        let mut lines = vec![format!(
            "Origin: {}",
            ngr_local_guard::pinned_origin(addr.port())
        )];
        lines.extend(who.map(|who| format!("Cookie: {}", who.cookie)));
        let raw = crate::support::post_with(
            &ngr_server_harness::http::host_header(addr),
            path,
            Some(content_type),
            &lines,
            body,
        );
        raw.replacen("POST ", "PUT ", 1)
    }

    pub(crate) async fn put(&self, who: Option<&Who>, path: &str, body: &str) -> Reply {
        let raw = self.raw_put(who, path, "application/json", body);
        exchange(self.u.s.addr, &raw).await
    }

    /// Alice writes the item.
    pub(crate) async fn write(&self, record: &str, item: &str, body: &str) -> Reply {
        self.put(Some(&self.alice), &item_path(record, item), body)
            .await
    }

    async fn history(&self, record: &str) -> Vec<Value> {
        let r = self.get(Some(&self.alice), &history_path(record)).await;
        read_of(&r)["history"].as_array().unwrap().clone()
    }

    /// The items, history rows and record versions, as one text that changes with any write.
    async fn stored(&self) -> String {
        self.u
            .w
            .sql(
                "SELECT concat_ws('|', \
                     (SELECT string_agg(i::text, ',' ORDER BY i.item_id) FROM work_record_items i), \
                     (SELECT count(*) FROM work_record_history), \
                     (SELECT string_agg(version::text, ',' ORDER BY id) FROM work_records))",
            )
            .await
    }
}

// C26, C28, C30, C31, C32, C33, C73
#[tokio::test]
async fn an_item_is_written_changed_and_cleared_one_version_at_a_time() {
    let (lab, dataset, record) = lab().await;
    let audits = lab.count("audit_log").await;
    let bob = lab.member("bob", &["worker"]).await;
    assert_eq!(lab.history(&record).await, Vec::<Value>::new());

    let first = item_of(
        &lab.write(&record, "note", &item_body(0, &json!("one")))
            .await,
    );
    let at = first["updatedAt"].as_str().unwrap().to_owned();
    assert!(at.ends_with('Z'), "{at}");
    assert_eq!(
        first,
        json!({ "itemId": "note", "value": "one", "version": 1, "origin": "manual",
            "verdict": null, "updatedBy": lab.alice.id, "updatedAt": at })
    );
    let body = reasoned(1, &json!("two"), "typo");
    let path = item_path(&record, "note");
    let second = item_of(&lab.put(Some(&bob), &path, &body).await);
    assert_eq!(second["version"], 2);
    assert_eq!(second["updatedBy"], bob.id.as_str());
    let third = item_of(
        &lab.write(&record, "note", &item_body(2, &Value::Null))
            .await,
    );
    assert_eq!(
        (&third["version"], &third["value"]),
        (&json!(3), &Value::Null)
    );
    assert_eq!(
        lab.u
            .w
            .sql("SELECT value IS NULL FROM work_record_items")
            .await,
        "true"
    );
    let fourth = item_of(
        &lab.write(&record, "note", &item_body(3, &json!("four")))
            .await,
    );
    assert_eq!(fourth["version"], 4);
    // A required item is cleared as any other.
    item_of(
        &lab.write(&record, "cleared", &item_body(0, &json!(true)))
            .await,
    );
    item_of(
        &lab.write(&record, "cleared", &item_body(1, &Value::Null))
            .await,
    );

    let read = read_of(&lab.get(Some(&lab.alice), &record_path(&record)).await);
    assert_eq!(read["version"], 7);
    assert_eq!(read["datasetId"], dataset.as_str());
    let ids: Vec<&Value> = read["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["itemId"])
        .collect();
    assert_eq!(ids, ["cleared", "note"]);
    assert_eq!(read["items"][1], fourth);

    let history = lab.history(&record).await;
    let edits: Vec<Value> = history
        .iter()
        .map(|edit| {
            let mut edit = edit.clone();
            let at = edit.as_object_mut().unwrap().remove("editedAt").unwrap();
            assert!(at.as_str().unwrap().ends_with('Z'), "{at}");
            edit
        })
        .collect();
    let edit = |item: &str, version: i32, base: Value, new: Value, reason: Value, editor: &str| {
        json!({ "itemId": item, "version": version, "baseValue": base, "newValue": new,
            "verdict": null, "reason": reason, "editorId": editor })
    };
    let alice = lab.alice.id.as_str();
    let null = Value::Null;
    assert_eq!(
        edits,
        [
            edit("note", 1, null.clone(), json!("one"), null.clone(), alice),
            edit(
                "note",
                2,
                json!("one"),
                json!("two"),
                json!("typo"),
                &bob.id
            ),
            edit("note", 3, json!("two"), null.clone(), null.clone(), alice),
            edit("note", 4, null.clone(), json!("four"), null.clone(), alice),
            edit("cleared", 1, null.clone(), json!(true), null.clone(), alice),
            edit("cleared", 2, json!(true), null.clone(), null.clone(), alice),
        ]
    );
    assert_eq!(history[0]["editedAt"], at.as_str());
    assert_eq!(lab.count("audit_log").await, audits);
    lab.u.finish().await;
}

// C34, C35, C36
#[tokio::test]
async fn a_stale_item_version_is_refused_and_the_same_value_changes_nothing() {
    let (lab, _, record) = lab().await;
    // Nothing written yet: clearing writes nothing.
    for base in [0, 3] {
        let r = lab
            .write(&record, "note", &item_body(base, &Value::Null))
            .await;
        assert_eq!(
            item_of(&r),
            json!({ "itemId": "note", "value": null, "version": 0, "verdict": null }),
            "{base}"
        );
    }
    let r = lab.write(&record, "note", &item_body(1, &json!("a"))).await;
    problem(&r, 409, Some("STALE_ITEM_VERSION"), "no row yet");

    let volts = item_of(&lab.write(&record, "volts", &item_body(0, &json!(6))).await);
    let note = item_of(&lab.write(&record, "note", &item_body(0, &json!("a"))).await);
    // An item that has a row and is cleared already, cleared again with any base version.
    item_of(
        &lab.write(&record, "cleared", &item_body(0, &json!(true)))
            .await,
    );
    let cleared = item_of(
        &lab.write(&record, "cleared", &item_body(1, &Value::Null))
            .await,
    );
    let hundred = item_of(&lab.write(&record, "amps", &item_body(0, &json!(100))).await);
    let stored = lab.stored().await;
    for base in [0, 1, 2, 9] {
        let r = lab
            .write(&record, "cleared", &item_body(base, &Value::Null))
            .await;
        assert_eq!(item_of(&r), cleared, "{base}");
        let body = format!(r#"{{"baseVersion":{base},"value":1e2}}"#);
        assert_eq!(
            item_of(&lab.write(&record, "amps", &body).await),
            hundred,
            "{body}"
        );
    }
    for (item, value, base) in [
        ("volts", json!(7), 0),
        ("volts", json!(7), 2),
        ("volts", Value::Null, 0),
        ("note", json!("A"), 0),
        ("note", json!("a "), 2),
    ] {
        let r = lab
            .write(&record, item, &reasoned(base, &value, "why"))
            .await;
        problem(
            &r,
            409,
            Some("STALE_ITEM_VERSION"),
            &format!("{item} {value} {base}"),
        );
    }
    for base in [0, 1, 9] {
        // Numbers by value: 6 and 6.0 are one. A repeat needs no reason.
        for body in [
            item_body(base, &json!(6)),
            format!(r#"{{"baseVersion":{base},"value":6.0}}"#),
            reasoned(base, &json!(6), "ignored"),
        ] {
            assert_eq!(
                item_of(&lab.write(&record, "volts", &body).await),
                volts,
                "{body}"
            );
        }
        let r = lab
            .write(&record, "note", &item_body(base, &json!("a")))
            .await;
        assert_eq!(item_of(&r), note, "{base}");
    }
    assert_eq!(lab.stored().await, stored);
    // After another write, the first caller's repeat of its own is stale.
    item_of(&lab.write(&record, "note", &item_body(1, &json!("b"))).await);
    let r = lab.write(&record, "note", &item_body(0, &json!("a"))).await;
    problem(&r, 409, Some("STALE_ITEM_VERSION"), "a late repeat");
    lab.u.finish().await;
}

#[tokio::test]
async fn a_number_is_stored_as_sent_and_written_back_unchanged() {
    let (lab, _, record) = lab().await;
    // Texts of 16 or 17 significant digits, some of which a parser that is not round-trip reads
    // one unit in the last place off.
    let mut version = 0;
    for text in ["6.964326246628323e-9", "0.09033333333333333"] {
        let sent: f64 = text.parse().unwrap();
        let body = format!(r#"{{"baseVersion":{version},"value":{text},"reason":"measured"}}"#);
        let written = item_of(&lab.write(&record, "amps", &body).await);
        version += 1;
        assert_eq!(written["value"].as_f64(), Some(sent), "{text}");
        let history = lab.history(&record).await;
        assert_eq!(
            history.last().unwrap()["newValue"].as_f64(),
            Some(sent),
            "{text}"
        );

        let read = read_of(&lab.get(Some(&lab.alice), &record_path(&record)).await);
        let back = item_body(version, &read["items"][0]["value"]);
        let stored = lab.stored().await;
        assert_eq!(
            item_of(&lab.write(&record, "amps", &back).await),
            written,
            "{back}"
        );
        assert_eq!(lab.stored().await, stored);
    }
    lab.u.finish().await;
}

// C37, C60
#[tokio::test]
async fn a_body_that_is_no_item_write_writes_nothing() {
    let (lab, _, record) = lab().await;
    let stored = lab.stored().await;
    let good = item_body(0, &json!("a"));
    let mut invalid = vec![
        ("not JSON", "{".to_owned()),
        ("trailing text", format!("{good} x")),
        ("an array", json!([0, "a"]).to_string()),
        ("no base version", json!({ "value": "a" }).to_string()),
        ("no value", json!({ "baseVersion": 0 }).to_string()),
        (
            "a repeated member",
            r#"{"baseVersion":0,"value":"a","value":"b"}"#.to_owned(),
        ),
        (
            "a number the reader does not take",
            r#"{"baseVersion":0,"value":1e999}"#.to_owned(),
        ),
        (
            "a reason that is no text",
            reasoned(0, &json!("a"), "x").replace("\"x\"", "1"),
        ),
        (
            "a null reason",
            reasoned(0, &json!("a"), "x").replace("\"x\"", "null"),
        ),
        ("a long reason", reasoned(0, &json!("a"), &"é".repeat(1001))),
        ("a NUL in a reason", reasoned(0, &json!("a"), "a\u{0}")),
        ("a control in a reason", reasoned(0, &json!("a"), "a\u{7}")),
    ];
    for member in ["origin", "version", "itemId"] {
        let body = good.replacen('{', &format!(r#"{{"{member}":"manual","#), 1);
        invalid.push(("an unknown member", body));
    }
    for base in ["-1", "1.0", "\"1\"", "null", "2147483648"] {
        invalid.push((
            "a base version",
            format!(r#"{{"baseVersion":{base},"value":"a"}}"#),
        ));
    }
    for (what, body) in &invalid {
        let r = lab.write(&record, "note", body).await;
        problem(&r, 400, None, &format!("{what}: {body}"));
    }
    let path = item_path(&record, "note");
    let addr = lab.u.s.addr;
    let raw = lab.raw_put(Some(&lab.alice), &path, "text/plain", &good);
    problem(
        &exchange(addr, &raw).await,
        400,
        None,
        "another Content-Type",
    );
    let padded = |length: usize| format!("{good}{}", " ".repeat(length - good.len()));
    let r = lab.write(&record, "note", &padded(MAX_ITEM_BODY + 1)).await;
    problem(&r, 413, None, "a body over the bound");
    let raw = lab.raw_put(Some(&lab.alice), &path, "application/json", &good);
    let r = exchange_bytes(addr, &raw[..raw.len() - 1], b"", false).await;
    problem(&r, 408, None, "a slow body");
    assert_eq!(lab.stored().await, stored);

    // A body of exactly the bound, and a reason of exactly its bound.
    item_of(&lab.write(&record, "note", &padded(MAX_ITEM_BODY)).await);
    let reason = format!("\t\r\n{}", "é".repeat(997));
    item_of(
        &lab.write(&record, "note", &reasoned(1, &json!("b"), &reason))
            .await,
    );
    assert_eq!(lab.history(&record).await[1]["reason"], reason.as_str());
    lab.u.finish().await;
}

// C39 to C49, C51, C52, C62
#[tokio::test]
async fn a_value_the_template_version_refuses_is_not_written() {
    let (lab, dataset, record) = lab().await;
    // Version 2 takes another choice, a higher number and one more item; the record is of 1.
    let second = ITEMS
        .replace(r#"{"value":"ng"}"#, r#"{"value":"ng"},{"value":"later"}"#)
        .replace(r#""max":20"#, r#""max":30"#)
        .replace(
            r#"{"id":"amps""#,
            r#"{"id":"added","type":"text"},{"id":"amps""#,
        );
    lab.template_of("items", 2, &second).await;
    let stored = lab.stored().await;

    for item in ["nothing", "added", "a%20b", "-a"] {
        let r = lab.write(&record, item, &item_body(0, &json!("a"))).await;
        problem(&r, 404, Some("NO_SUCH_ITEM"), item);
    }
    let r = lab.write(&record, "%ff", &item_body(0, &json!("a"))).await;
    problem(&r, 404, None, "a path that is not UTF-8");
    for (item, value) in [
        ("photo", json!("a")),
        ("photo", Value::Null),
        ("swVersion", json!("1.0")),
        ("swVersion", Value::Null),
    ] {
        let r = lab.write(&record, item, &item_body(0, &value)).await;
        problem(
            &r,
            422,
            Some("ITEM_NOT_WRITABLE"),
            &format!("{item} {value}"),
        );
    }
    for (item, value) in [
        ("volts", json!(-1)),
        ("volts", json!(25)),
        ("volts", json!("12.5")),
        ("volts", json!([1])),
        ("cleared", json!("true")),
        ("cleared", json!(1)),
        ("verdict", json!("later")),
        ("verdict", json!(1)),
        ("note", json!("abcdef")),
        ("note", json!("a\u{0}")),
        ("note", json!("a\u{7}")),
    ] {
        // Judged before the stored version, which is 0.
        for base in [0, 4] {
            let r = lab.write(&record, item, &item_body(base, &value)).await;
            problem(
                &r,
                422,
                Some("INVALID_ITEM_VALUE"),
                &format!("{item} {value}"),
            );
        }
    }
    assert_eq!(lab.stored().await, stored);
    // Inside the bounds and failing `pass`, at a bound, and the longest text.
    for (item, value) in [
        ("volts", json!(3)),
        ("amps", json!(-1e9)),
        ("verdict", json!("ng")),
        ("note", json!("é\n\té")),
        ("cleared", json!(false)),
    ] {
        let r = lab.write(&record, item, &item_body(0, &value)).await;
        assert_eq!(item_of(&r)["value"], value, "{item}");
    }
    // A record of version 2 takes what version 1 refused.
    let body = request_body(&record_id(2), "items", 2);
    made(&lab.post(&lab.alice, &dataset, &body).await, 201);
    for (item, value) in [("verdict", json!("later")), ("volts", json!(25))] {
        item_of(&lab.write(&record_id(2), item, &item_body(0, &value)).await);
    }

    // An item that was filled from the vehicle, also for the value it holds.
    exec(
        &lab.u,
        format!(
            "UPDATE work_record_items SET origin = 'autoFilled' \
             WHERE record_id = '{record}' AND item_id = 'volts'"
        ),
    )
    .await;
    let stored = lab.stored().await;
    for value in [json!(3), json!(4)] {
        let r = lab
            .write(&record, "volts", &reasoned(1, &value, "why"))
            .await;
        problem(
            &r,
            422,
            Some("ITEM_NOT_WRITABLE"),
            "filled from the vehicle",
        );
    }

    exec(
        &lab.u,
        "UPDATE record_templates SET body = '{}' WHERE id = 'items' AND version = 1".to_owned(),
    )
    .await;
    let r = lab.write(&record, "note", &item_body(1, &json!("b"))).await;
    problem(&r, 500, None, "a template that does not read back");
    assert_eq!(lab.stored().await, stored);
    lab.u.finish().await;
}

// C54 to C59, C61
#[tokio::test]
async fn changing_a_number_that_exists_needs_a_reason() {
    let (lab, _, record) = lab().await;
    // A first write and a write after a clear need none.
    item_of(&lab.write(&record, "volts", &item_body(0, &json!(12))).await);
    let stored = lab.stored().await;
    for value in [json!(13), Value::Null] {
        let mut bodies = vec![item_body(1, &value)];
        for empty in ["", "  \t\r\n"] {
            bodies.push(reasoned(1, &value, empty));
        }
        for body in bodies {
            let r = lab.write(&record, "volts", &body).await;
            problem(&r, 422, Some("REASON_REQUIRED"), &body);
        }
    }
    // The version is judged before the reason.
    let r = lab.write(&record, "volts", &item_body(0, &json!(13))).await;
    problem(
        &r,
        409,
        Some("STALE_ITEM_VERSION"),
        "stale without a reason",
    );
    item_of(&lab.write(&record, "volts", &item_body(1, &json!(12))).await);
    assert_eq!(lab.stored().await, stored);

    item_of(
        &lab.write(&record, "volts", &reasoned(1, &json!(13), " remeasured "))
            .await,
    );
    item_of(
        &lab.write(&record, "volts", &reasoned(2, &Value::Null, "no probe"))
            .await,
    );
    item_of(&lab.write(&record, "volts", &item_body(3, &json!(14))).await);
    for (item, one, other) in [
        ("note", json!("a"), json!("b")),
        ("verdict", json!("ok"), json!("ng")),
        ("cleared", json!(true), json!(false)),
    ] {
        item_of(&lab.write(&record, item, &item_body(0, &one)).await);
        item_of(&lab.write(&record, item, &item_body(1, &other)).await);
        item_of(&lab.write(&record, item, &item_body(2, &Value::Null)).await);
    }
    // A reason where none is needed is kept; an empty one is none.
    item_of(
        &lab.write(&record, "amps", &reasoned(0, &json!(1), "first"))
            .await,
    );
    item_of(
        &lab.write(&record, "note", &reasoned(3, &json!("c"), "  "))
            .await,
    );
    let history = lab.history(&record).await;
    let reasons: Vec<(&str, i64, Option<&str>)> = history
        .iter()
        .map(|edit| {
            (
                edit["itemId"].as_str().unwrap(),
                edit["version"].as_i64().unwrap(),
                edit["reason"].as_str(),
            )
        })
        .filter(|(item, _, reason)| *item == "volts" || reason.is_some())
        .collect();
    assert_eq!(
        reasons,
        [
            ("volts", 1, None),
            ("volts", 2, Some(" remeasured ")),
            ("volts", 3, Some("no probe")),
            ("volts", 4, None),
            ("amps", 1, Some("first")),
        ]
    );
    lab.u.finish().await;
}

// C38
#[tokio::test]
async fn the_history_replays_to_the_items() {
    let (lab, _, record) = lab().await;
    let writes = [
        ("volts", 0, json!(1)),
        ("note", 0, Value::Null),
        ("note", 0, json!("a")),
        ("volts", 1, json!(2)),
        ("volts", 1, json!(3)),
        ("amps", 0, json!(5.5)),
        ("note", 1, json!("a")),
        ("note", 1, Value::Null),
        ("volts", 2, json!(99)),
        ("note", 2, json!("b")),
        ("volts", 2, Value::Null),
        ("volts", 3, json!(4)),
        ("amps", 0, json!(5.5)),
    ];
    let mut statuses = Vec::new();
    for (item, base, value) in writes {
        let body = reasoned(base, &value, "why");
        statuses.push(lab.write(&record, item, &body).await.status);
    }
    assert_eq!(
        statuses,
        [
            200, 200, 200, 200, 409, 200, 200, 200, 422, 200, 200, 200, 200
        ]
    );
    let history = lab.history(&record).await;
    let read = read_of(&lab.get(Some(&lab.alice), &record_path(&record)).await);
    assert_eq!(read["version"], 1 + history.len());
    for item in read["items"].as_array().unwrap() {
        let mut last = (0, Value::Null);
        for edit in history
            .iter()
            .filter(|edit| edit["itemId"] == item["itemId"])
        {
            assert_eq!(edit["version"], last.0 + 1, "{edit}");
            assert_eq!(edit["baseValue"], last.1, "{edit}");
            last = (last.0 + 1, edit["newValue"].clone());
        }
        assert_eq!(item["version"], last.0, "{item}");
        assert_eq!(item["value"], last.1, "{item}");
    }
    assert_eq!(read["items"].as_array().unwrap().len(), 3);
    lab.u.finish().await;
}

// C66, C67, C68
#[tokio::test]
async fn concurrent_writes_of_one_item_take_one_version() {
    let (lab, _, record) = lab().await;
    let mut history = 0;
    // (the two writes, their statuses in order, the history rows they add)
    for (first, second, statuses, added) in [
        (("note", 0, "a"), ("note", 0, "b"), [200, 409], 1),
        (("note", 1, "c"), ("note", 1, "d"), [200, 409], 1),
        (("verdict", 0, "ok"), ("verdict", 0, "ok"), [200, 200], 1),
        (("note", 2, "e"), ("verdict", 1, "ng"), [200, 200], 2),
    ] {
        // Both writes wait for the record's row, then run one after the other.
        let mut hold = lab.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM work_records FOR UPDATE")
            .execute(&mut *hold)
            .await
            .unwrap();
        let bodies = [first, second].map(|(_, base, value)| item_body(base, &json!(value)));
        let (a, b, ()) = tokio::join!(
            lab.write(&record, first.0, &bodies[0]),
            lab.write(&record, second.0, &bodies[1]),
            async {
                wait_for_locks(&lab.u.w, RECORD_LOCK, 2).await;
                hold.commit().await.unwrap();
            }
        );
        let mut got = [a.status, b.status];
        got.sort_unstable();
        assert_eq!(got, statuses, "{} {}", a.body, b.body);
        for r in [&a, &b] {
            if r.status == 409 {
                problem(r, 409, Some("STALE_ITEM_VERSION"), "the second write");
            }
        }
        history += added;
        assert_eq!(lab.history(&record).await.len(), history);
        let read = read_of(&lab.get(Some(&lab.alice), &record_path(&record)).await);
        assert_eq!(read["version"], 1 + history);
    }
    lab.u.finish().await;
}

// C69
#[tokio::test]
async fn a_write_that_races_the_datasets_removal_is_404_or_goes_with_it() {
    let (lab, dataset, record) = lab().await;
    let delete = format!("DELETE FROM datasets WHERE id = '{dataset}'");
    let body = item_body(0, &json!("a"));

    // The write commits first, the removal waiting for it.
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE work_record_items IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let (r, ()) = tokio::join!(lab.write(&record, "note", &body), async {
        wait_for_lock(&lab.u.w, "WITH old AS").await;
        tokio::join!(exec(&lab.u, delete), async {
            wait_for_lock(&lab.u.w, "DELETE FROM datasets").await;
            hold.commit().await.unwrap();
        });
    });
    assert_eq!(item_of(&r)["version"], 1);
    for table in ["work_records", "work_record_items", "work_record_history"] {
        assert_eq!(lab.count(table).await, "0", "{table}");
    }

    // The removal commits first.
    let dataset = lab.dataset().await;
    let body_of_record = request_body(&record, "items", 1);
    made(&lab.post(&lab.alice, &dataset, &body_of_record).await, 201);
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM datasets WHERE id = $1::uuid")
        .bind(&dataset)
        .execute(&mut *hold)
        .await
        .unwrap();
    let (r, ()) = tokio::join!(lab.write(&record, "note", &body), async {
        wait_for_lock(&lab.u.w, RECORD_LOCK).await;
        hold.commit().await.unwrap();
    });
    problem(&r, 404, None, "removed first");
    assert_eq!(lab.count("work_record_items").await, "0");
    lab.u.finish().await;
}

// C70
#[tokio::test]
async fn a_write_that_waits_for_a_held_record_is_unavailable() {
    let (lab, _, record) = lab().await;
    let stored = lab.stored().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM work_records FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let r = lab.write(&record, "note", &item_body(0, &json!("a"))).await;
    problem(&r, 503, None, "a held record");
    assert_eq!(crate::redeem::json(&r)["title"], "Work records unavailable");
    hold.rollback().await.unwrap();
    assert_eq!(lab.stored().await, stored);
    lab.u.finish().await;
}
