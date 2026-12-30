//! The verdicts and the completeness of work records (design 4.3.1, ADR-602), over real TCP
//! against a throwaway PostgreSQL.

use serde_json::{Value, json};

use crate::job_read::{OTHER_TENANT, exec, other_tenant};
use crate::work_record_items::{history_path, item_body, item_path};
use crate::work_records::{
    Lab, made, problem, read_of, record_id, record_path, records_path, request_body,
};

/// A required number with a pass, a required text, a required boolean without a pass, a text
/// with a pass and a number without one.
const JUDGED: &str = r#"{"schemaVersion":1,"id":"judged","items":[
    {"id":"volts","type":"number","required":true,"criteria":{"pass":{"min":12.5,"max":14}}},
    {"id":"note","type":"text","required":true},
    {"id":"cleared","type":"boolean","required":true},
    {"id":"result","type":"text","criteria":{"pass":{"equals":"done"}}},
    {"id":"amps","type":"number"}
]}"#;

/// A lab with the record 1 of the template [`JUDGED`].
async fn lab() -> (Lab, String, String) {
    let lab = Lab::new().await;
    lab.template_of("judged", 1, JUDGED).await;
    let dataset = lab.dataset().await;
    let record = record_id(1);
    let body = request_body(&record, "judged", 1);
    let created = made(&lab.post(&lab.alice, &dataset, &body).await, 201);
    assert_eq!(
        summary(&created),
        json!([false, ["volts", "note", "cleared"], []])
    );
    (lab, dataset, record)
}

/// `complete`, `missingRequired` and `failed` of a `WorkRecord`.
fn summary(record: &Value) -> Value {
    json!([
        record["complete"],
        record["missingRequired"],
        record["failed"]
    ])
}

impl Lab {
    /// The verdict the write of the item answers.
    async fn judged(&self, record: &str, item: &str, base: i64, value: Value) -> Value {
        let mut body: Value = serde_json::from_str(&item_body(base, &value)).unwrap();
        body["reason"] = json!("checked");
        let r = self.write(record, item, &body.to_string()).await;
        read_of(&r)["verdict"].clone()
    }

    async fn record(&self, record: &str) -> Value {
        read_of(&self.get(Some(&self.alice), &record_path(record)).await)
    }

    async fn listed(&self, dataset: &str) -> Vec<Value> {
        let r = self.get(Some(&self.alice), &records_path(dataset)).await;
        read_of(&r)["records"].as_array().unwrap().clone()
    }

    async fn history_verdicts(&self, record: &str) -> Value {
        let r = self.get(Some(&self.alice), &history_path(record)).await;
        let edits = read_of(&r)["history"].as_array().unwrap().clone();
        edits.iter().map(|edit| edit["verdict"].clone()).collect()
    }

    /// The numbers of records, audit records and change-feed rows.
    async fn creations(&self) -> String {
        self.u
            .w
            .sql(
                "SELECT concat_ws(',', (SELECT count(*) FROM work_records), \
                 (SELECT count(*) FROM audit_log), (SELECT count(*) FROM change_feed))",
            )
            .await
    }

    /// The stored verdicts of the items, in the order of their IDs.
    async fn stored_verdicts(&self) -> String {
        self.u
            .w
            .sql(
                "SELECT string_agg(item_id || '=' || coalesce(verdict, '-'), ',' ORDER BY item_id) \
                 FROM work_record_items",
            )
            .await
    }
}

#[tokio::test]
async fn a_value_is_judged_at_its_write_and_a_failing_one_is_stored() {
    let (lab, dataset, record) = lab().await;

    assert_eq!(lab.judged(&record, "volts", 0, json!(3)).await, "ng");
    assert_eq!(lab.judged(&record, "result", 0, json!("done")).await, "ok");
    assert_eq!(
        lab.judged(&record, "amps", 0, json!(3)).await,
        Value::Null,
        "no pass"
    );
    assert_eq!(lab.stored_verdicts().await, "amps=-,result=ok,volts=ng");
    let read = lab.record(&record).await;
    assert_eq!(
        summary(&read),
        json!([false, ["note", "cleared"], ["volts"]])
    );
    assert_eq!(read["items"][2]["value"], 3, "the failing value is kept");
    assert_eq!(read["items"][2]["verdict"], "ng");
    let listed = lab.listed(&dataset).await;
    assert_eq!(
        (&listed[0]["complete"], &listed[0]["failedCount"]),
        (&json!(false), &json!(1))
    );
    assert_eq!(listed[0].get("items"), None);

    // White space is no value; false is one.
    lab.judged(&record, "note", 0, json!(" \n")).await;
    lab.judged(&record, "cleared", 0, json!(false)).await;
    assert_eq!(summary(&lab.record(&record).await)[1], json!(["note"]));
    lab.judged(&record, "note", 1, json!("seen")).await;
    assert_eq!(lab.judged(&record, "volts", 1, json!(12.5)).await, "ok");
    assert_eq!(summary(&lab.record(&record).await), json!([true, [], []]));
    let listed = lab.listed(&dataset).await;
    assert_eq!(
        (&listed[0]["complete"], &listed[0]["failedCount"]),
        (&json!(true), &json!(0))
    );

    // Clearing a required item is accepted, has no verdict and leaves the record incomplete.
    assert_eq!(
        lab.judged(&record, "volts", 2, Value::Null).await,
        Value::Null
    );
    assert_eq!(
        summary(&lab.record(&record).await),
        json!([false, ["volts"], []])
    );
    // In the order of the writes.
    assert_eq!(
        lab.history_verdicts(&record).await,
        json!(["ng", "ok", null, null, null, null, "ok", null])
    );
    lab.u.finish().await;
}

#[tokio::test]
async fn a_value_stored_without_a_verdict_is_judged_when_it_is_read() {
    let (lab, dataset, record) = lab().await;
    // As a row written before the verdicts were stored.
    lab.write_item(&record, "volts", "'3'").await;
    lab.write_item(&record, "result", "'\"done\"'").await;

    let read = lab.record(&record).await;
    assert_eq!(read["items"][0]["verdict"], "ok");
    assert_eq!(read["items"][1]["verdict"], "ng");
    assert_eq!(
        summary(&read),
        json!([false, ["note", "cleared"], ["volts"]])
    );
    assert_eq!(lab.listed(&dataset).await[0]["failedCount"], 1);
    // A write of the value held changes nothing and answers the same verdict.
    let r = lab
        .put(
            Some(&lab.alice),
            &item_path(&record, "volts"),
            &item_body(1, &json!(3)),
        )
        .await;
    assert_eq!(read_of(&r)["verdict"], "ng");
    assert_eq!(lab.stored_verdicts().await, "result=-,volts=-");
    assert_eq!(lab.history_verdicts(&record).await, json!([null, null]));

    let refused = sqlx::query("UPDATE work_record_items SET verdict = 'maybe'")
        .execute(&lab.u.w.pool)
        .await;
    assert!(refused.is_err(), "a verdict is ok or ng");
    lab.u.finish().await;
}

#[tokio::test]
async fn a_number_is_judged_as_the_database_stores_it() {
    let (lab, dataset, _) = lab().await;
    // The float nearest to 1.0000000000000001e18 is 1000000000000000128, above the bound; the
    // database keeps the digits of the text it was given, 1000000000000000100, below it.
    let template = r#"{"schemaVersion":1,"id":"large","items":[
        {"id":"written","type":"number","criteria":{"pass":{"max":1000000000000000110}}},
        {"id":"legacy","type":"number","criteria":{"pass":{"max":1000000000000000110}}}
    ]}"#;
    lab.template_of("large", 1, template).await;
    let record = record_id(2);
    let body = request_body(&record, "large", 1);
    made(&lab.post(&lab.alice, &dataset, &body).await, 201);
    let float = json!(1.000_000_000_000_000_1e18);
    let digits = json!(1_000_000_000_000_000_100_u64);

    let written = lab.judged(&record, "written", 0, float).await;
    // As a row written before the verdicts were stored.
    lab.write_item(&record, "legacy", "'1.0000000000000001e+18'")
        .await;

    let read = lab.record(&record).await;
    for item in read["items"].as_array().unwrap() {
        assert_eq!(item["value"], digits, "{item}");
        assert_eq!(item["verdict"], "ok", "{item}");
    }
    assert_eq!(written, "ok");
    // The stored digits are the value held, so writing them changes nothing.
    assert_eq!(lab.judged(&record, "written", 0, digits).await, "ok");
    assert_eq!(lab.stored_verdicts().await, "legacy=-,written=ok");
    assert_eq!(lab.history_verdicts(&record).await, json!(["ok", null]));
    lab.u.finish().await;
}

#[tokio::test]
async fn a_record_is_judged_against_its_tenants_template_and_a_damaged_one_fails_the_reads() {
    let (lab, dataset, record) = lab().await;
    // The same template ID and version of another tenant, with nothing required.
    other_tenant(&lab.u).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             VALUES ('{OTHER_TENANT}', 'judged', 1, \
                 '{{\"schemaVersion\":1,\"id\":\"judged\",\"items\":[{{\"id\":\"a\",\"type\":\"text\"}}]}}', \
                 'digest', '{}')",
            lab.alice.id
        ),
    )
    .await;
    let listed = lab.listed(&dataset).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["complete"], false);
    assert_eq!(summary(&lab.record(&record).await)[0], false);

    exec(
        &lab.u,
        "UPDATE record_templates SET body = '{}' WHERE id = 'judged'".to_owned(),
    )
    .await;
    for path in [record_path(&record), records_path(&dataset)] {
        let r = lab.get(Some(&lab.alice), &path).await;
        problem(&r, 500, None, &path);
    }
    lab.u.finish().await;
}

#[tokio::test]
async fn a_creation_from_a_template_that_does_not_read_back_stores_nothing() {
    let (lab, _, _) = lab().await;
    exec(
        &lab.u,
        "UPDATE record_templates SET body = '{}' WHERE id = 'judged'".to_owned(),
    )
    .await;
    let dataset = lab.dataset().await;
    let stored = lab.creations().await;

    let body = request_body(&record_id(2), "judged", 1);
    let r = lab.post(&lab.alice, &dataset, &body).await;

    problem(&r, 500, None, "a template that does not read back");
    assert_eq!(lab.creations().await, stored);
    lab.u.finish().await;
}
