//! Work records (design 4.3.1, ADR-585) over real TCP against a throwaway PostgreSQL. A dataset
//! is a row made by SQL of a job created through the Web API, and a record template a row made by
//! SQL.

use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, exchange, exchange_bytes, host_header};
use serde_json::{Value, json};
use server::work_records::MAX_BODY;
use server::work_records::item::MAX_ITEM_BODY;

use crate::comm_log_uploads::{Who, alice, raw_get, who};
use crate::job_read::{OTHER_TENANT, allow, create, created_id, exec, headers, other_tenant};
use crate::jobs::{wait_for_lock, wait_for_locks};
use crate::redeem::json;
use crate::session::Up;
use crate::support::post_with;
use crate::work_record_items::{RECORD_LOCK, history_path, item_body, item_path};

pub(crate) const EXAMPLE: &str = include_str!("../../../../schemas/record-template.example.json");
/// The example template's ID.
pub(crate) const TEMPLATE: &str = "com.example.record.reprogram-check";
pub(crate) const UNKNOWN: &str = "00000000-0000-7000-8000-000000000000";
/// The statement that the creating transaction reads and locks the dataset with.
const DATASET_LOCK: &str = "SELECT job_id::text FROM datasets";
const INSERT: &str = "INSERT INTO work_records";

/// A record ID, a UUIDv7; `n` tells two apart.
pub(crate) fn record_id(n: u32) -> String {
    format!("01890a5d-ac96-774b-8bcc-{n:012x}")
}

pub(crate) fn records_path(dataset: &str) -> String {
    format!("/api/v1/datasets/{dataset}/records")
}

pub(crate) fn record_path(record: &str) -> String {
    format!("/api/v1/records/{record}")
}

pub(crate) fn request_body(record: &str, template: &str, version: i64) -> String {
    json!({ "recordId": record, "templateId": template, "templateVersion": version }).to_string()
}

pub(crate) struct Lab {
    pub(crate) u: Up,
    /// A worker with an empty scope on the agent's allow-list, who created `job`.
    pub(crate) alice: Who,
    pub(crate) job: String,
}

impl Lab {
    /// With the example template stored as version 1.
    pub(crate) async fn new() -> Lab {
        let u = Up::new().await;
        let alice = alice(&u).await;
        let job = created_id(&create(&u, &alice).await);
        exec(
            &u,
            format!("UPDATE jobs SET vin = 'WVWZZZ1JZXW000001' WHERE id = '{job}'"),
        )
        .await;
        let lab = Lab { u, alice, job };
        lab.template(TEMPLATE, 1).await;
        lab
    }

    /// Stores a version of a template with the example's items.
    pub(crate) async fn template(&self, id: &str, version: i32) {
        self.template_of(id, version, EXAMPLE).await;
    }

    /// Stores a version of a template with this body.
    pub(crate) async fn template_of(&self, id: &str, version: i32, body: &str) {
        sqlx::query(
            "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             SELECT tenant_id, $2, $3, $4, 'digest', $5::uuid FROM agents WHERE id = $1::uuid",
        )
        .bind(&self.u.id)
        .bind(id)
        .bind(version)
        .bind(body)
        .bind(&self.alice.id)
        .execute(&self.u.w.pool)
        .await
        .unwrap();
    }

    /// Runs an insert and answers the text it returns.
    async fn inserted(&self, sql: String) -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&self.u.w.pool)
            .await
            .unwrap()
    }

    /// The `procedure` dataset of another job of the agent like the first.
    pub(crate) async fn dataset(&self) -> String {
        let job = self
            .inserted(format!(
                "INSERT INTO jobs SELECT n.* FROM (SELECT gen_random_uuid() AS id) g, jobs j, \
                     LATERAL jsonb_populate_record(NULL::jobs, to_jsonb(j) || \
                         jsonb_build_object('id', g.id, 'idempotency_key', g.id)) n \
                 WHERE j.id = '{}' RETURNING id::text",
                self.job
            ))
            .await;
        self.dataset_row("tenant_id", &format!("'{job}'"), "procedure", &job)
            .await
    }

    /// A dataset row of the tenant, job and kind, made from the job `like`.
    pub(crate) async fn dataset_row(
        &self,
        tenant: &str,
        job: &str,
        kind: &str,
        like: &str,
    ) -> String {
        self.inserted(format!(
            "INSERT INTO datasets (tenant_id, id, job_id, kind, vin, captured_at) \
                 SELECT {tenant}, gen_random_uuid(), {job}, '{kind}', vin, now() \
                 FROM jobs WHERE id = '{like}' RETURNING id::text"
        ))
        .await
    }

    /// An operator on the agent's allow-list with `roles`, each with no scope.
    pub(crate) async fn member(&self, name: &str, roles: &[&str]) -> Who {
        let member = who(&self.u, name, roles).await;
        allow(&self.u, &member).await;
        member
    }

    /// A POST of `body` to `path` with the pinned Origin and `who`'s session.
    pub(crate) fn raw_post(
        &self,
        who: Option<&Who>,
        path: &str,
        content_type: &str,
        body: &str,
    ) -> String {
        let addr = self.u.s.addr;
        let mut lines = vec![format!("Origin: {}", pinned_origin(addr.port()))];
        lines.extend(who.map(|who| format!("Cookie: {}", who.cookie)));
        post_with(&host_header(addr), path, Some(content_type), &lines, body)
    }

    pub(crate) fn raw(
        &self,
        who: Option<&Who>,
        dataset: &str,
        content_type: &str,
        body: &str,
    ) -> String {
        self.raw_post(who, &records_path(dataset), content_type, body)
    }

    pub(crate) async fn post(&self, who: &Who, dataset: &str, body: &str) -> Reply {
        let raw = self.raw(Some(who), dataset, "application/json", body);
        exchange(self.u.s.addr, &raw).await
    }

    /// `who` creates the record `n` of `template` version 1 for the dataset.
    pub(crate) async fn create(&self, who: &Who, dataset: &str, n: u32) -> Reply {
        self.post(who, dataset, &request_body(&record_id(n), TEMPLATE, 1))
            .await
    }

    pub(crate) async fn get(&self, who: Option<&Who>, path: &str) -> Reply {
        let addr = self.u.s.addr;
        let cookie = who.map(|who| who.cookie.as_str());
        exchange(addr, &raw_get(addr, path, cookie)).await
    }

    pub(crate) async fn count(&self, table: &str) -> String {
        self.u.w.sql(&format!("SELECT count(*) FROM {table}")).await
    }

    /// The records and the audit rows of their creations.
    pub(crate) async fn counts(&self) -> (String, String) {
        let audits = self
            .count("audit_log WHERE action = 'workRecordCreated'")
            .await;
        (self.count("work_records").await, audits)
    }

    /// An item of the record and the history row of its first write, as a later writer stores
    /// them.
    pub(crate) async fn write_item(&self, record: &str, item: &str, value: &str) {
        exec(
            &self.u,
            format!(
                "WITH i AS (INSERT INTO work_record_items (tenant_id, record_id, item_id, value, \
                     origin, updated_by) \
                 SELECT tenant_id, id, '{item}', {value}, 'manual', created_by \
                 FROM work_records WHERE id = '{record}' RETURNING *) \
                 INSERT INTO work_record_history (tenant_id, record_id, item_id, version, \
                     new_value, editor_id) \
                 SELECT tenant_id, record_id, item_id, version, value, updated_by FROM i"
            ),
        )
        .await;
    }
}

pub(crate) fn expect_counts(records: u32, audits: u32) -> (String, String) {
    (records.to_string(), audits.to_string())
}

/// The `WorkRecord` that a 201 or 200 names.
pub(crate) fn made(r: &Reply, status: u16) -> Value {
    assert_eq!(r.status, status, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let value = json(r);
    let location = record_path(value["recordId"].as_str().unwrap());
    assert_eq!(r.header("location"), Some(location.as_str()));
    value
}

pub(crate) fn read_of(r: &Reply) -> Value {
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    json(r)
}

pub(crate) fn problem(r: &Reply, status: u16, code: Option<&str>, what: &str) {
    assert_eq!(r.status, status, "{what}: {} {}", r.head, r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/problem+json"),
        "{what}"
    );
    assert_eq!(json(r)["code"].as_str(), code, "{what}");
}

// C14, C15, C24, C71, C72
#[tokio::test]
async fn a_record_is_created_once_per_id_and_a_repeat_answers_it() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    let id = record_id(1);

    let record = made(&lab.create(&lab.alice, &dataset, 1).await, 201);
    let created_at = record["createdAt"].as_str().unwrap();
    assert!(created_at.ends_with('Z'), "{created_at}");
    assert_eq!(
        record,
        json!({
            "recordId": id,
            "datasetId": dataset,
            "templateId": TEMPLATE,
            "templateVersion": 1,
            "version": 1,
            "createdAt": created_at,
            "createdBy": lab.alice.id,
            // The template's auto-filled items get no row.
            "items": [],
            "complete": false,
            "missingRequired": ["swVersionAfter", "batteryVoltage", "dtcCleared", "verdict"],
            "failed": [],
        })
    );
    assert_eq!(lab.count("work_record_items").await, "0");
    assert_eq!(lab.count("work_record_history").await, "0");
    let audit = lab
        .u
        .w
        .sql(&format!(
            "SELECT count(*) FROM audit_log a JOIN datasets d ON d.id = '{dataset}' \
             JOIN jobs j ON j.id = d.job_id \
             WHERE a.action = 'workRecordCreated' AND a.operator_id = '{}' \
             AND a.job_id = j.id AND a.agent_id = j.agent_id AND a.vin = j.vin \
             AND a.detail = jsonb_build_object('recordId', '{id}', 'datasetId', '{dataset}', \
                 'templateId', '{TEMPLATE}', 'templateVersion', 1)",
            lab.alice.id
        ))
        .await;
    assert_eq!(audit, "1");

    let again = made(&lab.create(&lab.alice, &dataset, 1).await, 200);
    assert_eq!(again, record);
    // Another worker who reads the dataset gets it too, with what was written since.
    lab.write_item(&id, "note", "'\"seen\"'").await;
    let bob = lab.member("bob", &["worker"]).await;
    let repeated = made(&lab.create(&bob, &dataset, 1).await, 200);
    assert_eq!(repeated["createdBy"], lab.alice.id.as_str());
    assert_eq!(repeated["items"][0]["value"], "seen");
    assert_eq!(lab.counts().await, expect_counts(1, 1));
    lab.u.finish().await;
}

// C16, C17, C18, C72
#[tokio::test]
async fn an_id_or_a_template_version_that_is_taken_creates_nothing() {
    let lab = Lab::new().await;
    let (first, second) = (lab.dataset().await, lab.dataset().await);
    lab.template(TEMPLATE, 2).await;
    lab.template("other", 1).await;
    made(&lab.create(&lab.alice, &first, 1).await, 201);
    made(&lab.create(&lab.alice, &second, 2).await, 201);
    // A record of a dataset the caller cannot read.
    let hidden = lab
        .dataset_row("tenant_id", "NULL", "procedure", &lab.job)
        .await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                 template_version, created_by) \
             SELECT tenant_id, '{}', '{hidden}', '{TEMPLATE}', 1, '{}' \
             FROM datasets WHERE id = '{hidden}'",
            record_id(3),
            lab.alice.id
        ),
    )
    .await;

    for (what, dataset, record, template, version) in [
        // `second` has a record of this template version too: the ID is judged first.
        ("another dataset", &second, 1, TEMPLATE, 1),
        ("another template", &first, 1, "other", 1),
        ("another version", &first, 1, TEMPLATE, 2),
        ("a record that is not the caller's", &first, 3, TEMPLATE, 1),
    ] {
        let body = request_body(&record_id(record), template, version);
        let r = lab.post(&lab.alice, dataset, &body).await;
        problem(&r, 422, Some("RECORD_ID_IN_USE"), what);
        assert!(!r.body.contains(&hidden), "{what}: {}", r.body);
    }
    let r = lab.create(&lab.alice, &first, 4).await;
    problem(&r, 409, Some("RECORD_EXISTS"), "a second record");
    assert_eq!(lab.counts().await, expect_counts(3, 2));

    for (record, template, version) in [(4, TEMPLATE, 2), (5, "other", 1)] {
        let body = request_body(&record_id(record), template, version);
        made(&lab.post(&lab.alice, &first, &body).await, 201);
    }

    // The same UUID as a record of another tenant.
    other_tenant(&lab.u).await;
    let theirs = lab
        .dataset_row(&format!("'{OTHER_TENANT}'"), "NULL", "procedure", &lab.job)
        .await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             VALUES ('{OTHER_TENANT}', '{TEMPLATE}', 1, '{{}}', 'digest', '{0}'); \
             INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                 template_version, created_by) \
             VALUES ('{OTHER_TENANT}', '{1}', '{theirs}', '{TEMPLATE}', 1, '{0}')",
            lab.alice.id,
            record_id(6)
        ),
    )
    .await;
    let third = lab.dataset().await;
    made(&lab.create(&lab.alice, &third, 6).await, 201);
    assert_eq!(lab.counts().await, expect_counts(7, 5));
    lab.u.finish().await;
}

// C19, C20, C21, C22
#[tokio::test]
async fn a_body_that_names_no_uuidv7_or_no_stored_template_version_creates_nothing() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    lab.template(TEMPLATE, 2).await;
    let id = record_id(1);
    let good = request_body(&id, TEMPLATE, 1);
    let with_id = |id: &str| request_body(id, TEMPLATE, 1);
    let with_version = |version: &str| {
        format!(r#"{{"recordId":"{id}","templateId":"{TEMPLATE}","templateVersion":{version}}}"#)
    };

    let mut invalid = vec![
        ("not JSON", "{".to_owned()),
        ("trailing text", format!("{good} x")),
        ("an array", json!([id, TEMPLATE, 1]).to_string()),
        (
            "an unknown member",
            good.replacen('{', r#"{"datasetId":"d","#, 1),
        ),
        (
            "a repeated member",
            good.replacen('{', &format!(r#"{{"templateId":"{TEMPLATE}","#), 1),
        ),
        (
            "a missing member",
            json!({ "recordId": id, "templateId": TEMPLATE }).to_string(),
        ),
        ("no template ID", request_body(&id, "a/b", 1)),
        ("version 4", with_id("01890a5d-ac96-474b-8bcc-b302099a8057")),
        ("nil", with_id("00000000-0000-0000-0000-000000000000")),
        ("variant", with_id("01890a5d-ac96-774b-cbcc-b302099a8057")),
        ("upper case", with_id(&id.to_uppercase())),
    ];
    for version in ["0", "-1", "1.0", "\"1\"", "null", "2147483648"] {
        invalid.push(("a template version", with_version(version)));
    }
    for (what, body) in &invalid {
        let r = lab.post(&lab.alice, &dataset, body).await;
        problem(&r, 400, None, &format!("{what}: {body}"));
    }
    let raw = lab.raw(Some(&lab.alice), &dataset, "text/plain", &good);
    let r = exchange(lab.u.s.addr, &raw).await;
    problem(&r, 400, None, "another Content-Type");
    let padded = |length: usize| format!("{good}{}", " ".repeat(length - good.len()));
    let r = lab.post(&lab.alice, &dataset, &padded(MAX_BODY + 1)).await;
    problem(&r, 413, None, "a body over the bound");
    // A body that is announced and never completed.
    let raw = lab.raw(Some(&lab.alice), &dataset, "application/json", &good);
    let r = exchange_bytes(lab.u.s.addr, &raw[..raw.len() - 1], b"", false).await;
    problem(&r, 408, None, "a slow body");

    other_tenant(&lab.u).await;
    exec(
        &lab.u,
        format!(
            "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             VALUES ('{OTHER_TENANT}', 'theirs', 1, '{{}}', 'digest', '{}')",
            lab.alice.id
        ),
    )
    .await;
    for (template, version) in [("unknown", 1), (TEMPLATE, 3), ("theirs", 1)] {
        let body = request_body(&id, template, version);
        let r = lab.post(&lab.alice, &dataset, &body).await;
        problem(&r, 422, Some("RECORD_TEMPLATE_NOT_STORED"), template);
    }
    assert_eq!(lab.counts().await, expect_counts(0, 0));

    // A version older than the latest, in a body of exactly the bound.
    let record = made(
        &lab.post(&lab.alice, &dataset, &padded(MAX_BODY)).await,
        201,
    );
    assert_eq!(record["templateVersion"], 1);
    // A template that is not stored is judged before the record ID that is taken.
    let r = lab
        .post(&lab.alice, &dataset, &request_body(&id, "unknown", 1))
        .await;
    problem(&r, 422, Some("RECORD_TEMPLATE_NOT_STORED"), "a taken ID");
    lab.u.finish().await;
}

// C25, C27, C29
#[tokio::test]
async fn a_record_reads_with_the_items_that_were_written() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    lab.template("other", 1).await;
    let rita = lab.member("rita", &[]).await;
    let list = records_path(&dataset);
    assert_eq!(
        read_of(&lab.get(Some(&rita), &list).await),
        json!({ "records": [] })
    );

    let newer = made(&lab.create(&lab.alice, &dataset, 2).await, 201);
    let body = request_body(&record_id(1), "other", 1);
    let older = made(&lab.post(&lab.alice, &dataset, &body).await, 201);
    let mut without_items = [newer.clone(), older.clone()];
    for record in &mut without_items {
        let members = record.as_object_mut().unwrap();
        for member in ["items", "missingRequired", "failed"] {
            members.remove(member);
        }
        members.insert("failedCount".to_owned(), json!(0));
    }
    let audits = lab.count("audit_log").await;
    // Oldest first, whatever the IDs.
    assert_eq!(
        read_of(&lab.get(Some(&rita), &list).await),
        json!({ "records": without_items })
    );
    let one = record_path(&record_id(2));
    assert_eq!(read_of(&lab.get(Some(&rita), &one).await), newer);

    // Records of one time are in the order of their IDs.
    exec(
        &lab.u,
        "UPDATE work_records SET created_at = '2026-01-01T00:00:00Z'".to_owned(),
    )
    .await;
    let listed = read_of(&lab.get(Some(&rita), &list).await);
    assert_eq!(listed["records"][0]["recordId"], record_id(1).as_str());
    assert_eq!(
        listed["records"][1]["createdAt"],
        "2026-01-01T00:00:00.000000Z"
    );

    lab.write_item(&record_id(2), "note", "'\"a note\"'").await;
    lab.write_item(&record_id(2), "batteryVoltage", "NULL")
        .await;
    let read = read_of(&lab.get(Some(&rita), &one).await);
    let items = read["items"].as_array().unwrap();
    let ids: Vec<&Value> = items.iter().map(|item| &item["itemId"]).collect();
    assert_eq!(ids, ["batteryVoltage", "note"]);
    let at = items[1]["updatedAt"].as_str().unwrap();
    assert!(at.ends_with('Z'), "{at}");
    assert_eq!(
        items[1],
        json!({
            "itemId": "note",
            "value": "a note",
            "version": 1,
            "origin": "manual",
            "verdict": null,
            "updatedBy": lab.alice.id,
            "updatedAt": at,
        })
    );
    assert_eq!(items[0]["value"], Value::Null);
    assert_eq!(lab.count("audit_log").await, audits);
    lab.u.finish().await;
}

// C6, C7, C10, C11
#[tokio::test]
async fn whoever_cannot_read_the_job_cannot_tell_a_record_from_none() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    made(&lab.create(&lab.alice, &dataset, 1).await, 201);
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
    for (tenant, dataset, record) in [
        (format!("'{OTHER_TENANT}'"), &theirs, 2),
        ("tenant_id".to_owned(), &no_job, 3),
        ("tenant_id".to_owned(), &snapshot, 4),
    ] {
        exec(
            &lab.u,
            format!(
                "INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
                 SELECT {tenant}, '{TEMPLATE}', 1, '{{}}', 'digest', '{0}' \
                 FROM datasets WHERE id = '{dataset}' ON CONFLICT DO NOTHING; \
                 INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                     template_version, created_by) \
                 SELECT {tenant}, '{1}', id, '{TEMPLATE}', 1, '{0}' \
                 FROM datasets WHERE id = '{dataset}'",
                lab.alice.id,
                record_id(record)
            ),
        )
        .await;
    }
    let counts = lab.counts().await;
    let outside = who(&lab.u, "mallory", &["worker", "admin"]).await;
    let stranger = who(&lab.u, "eve", &[]).await;

    let no_such_job = async |caller: &Who| {
        let r = lab
            .get(Some(caller), &format!("/api/v1/jobs/{UNKNOWN}"))
            .await;
        assert_eq!(r.status, 404, "{} {}", r.head, r.body);
        (headers(&r), r.body)
    };
    let upper = dataset.to_uppercase();
    let datasets = [UNKNOWN, &upper, "%ff", &theirs, &no_job, &snapshot];
    let record_ids = [2, 3, 4, 5].map(record_id);
    let upper_record = record_id(1).to_uppercase();
    let records = record_ids
        .iter()
        .map(String::as_str)
        .chain([upper_record.as_str(), "%ff"]);
    let mut hidden: Vec<(&Who, &str, String)> = Vec::new();
    for dataset in datasets {
        hidden.push((&lab.alice, "create", dataset.to_owned()));
        hidden.push((&lab.alice, "list", records_path(dataset)));
    }
    for record in records {
        hidden.push((&lab.alice, "read", record_path(record)));
        hidden.push((&lab.alice, "history", history_path(record)));
        hidden.push((&lab.alice, "write", item_path(record, "note")));
    }
    for caller in [&outside, &stranger] {
        hidden.push((caller, "create", dataset.clone()));
        hidden.push((caller, "list", records_path(&dataset)));
        hidden.push((caller, "read", record_path(&record_id(1))));
        hidden.push((caller, "history", history_path(&record_id(1))));
        hidden.push((caller, "write", item_path(&record_id(1), "note")));
        // A record's items are not told apart from those it lacks.
        hidden.push((caller, "write", item_path(&record_id(1), "nothing")));
    }
    for (caller, operation, target) in hidden {
        let r = match operation {
            "create" => lab.create(caller, &target, 9).await,
            "write" => {
                let body = item_body(0, &json!("x"));
                lab.put(Some(caller), &target, &body).await
            }
            _ => lab.get(Some(caller), &target).await,
        };
        assert_eq!(
            (headers(&r), r.body.clone()),
            no_such_job(caller).await,
            "{operation} {target}: {}",
            r.head
        );
        assert_eq!(r.status, 404);
    }
    let body = request_body(&record_id(9), TEMPLATE, 1);
    let raw = lab.raw(None, &dataset, "application/json", &body);
    let r = exchange(lab.u.s.addr, &raw).await;
    problem(&r, 401, None, "create without a session");
    for path in [
        records_path(&dataset),
        record_path(&record_id(1)),
        history_path(&record_id(1)),
    ] {
        problem(&lab.get(None, &path).await, 401, None, &path);
    }
    let write = item_path(&record_id(1), "note");
    let r = lab.put(None, &write, &item_body(0, &json!("x"))).await;
    problem(&r, 401, None, "write without a session");
    assert_eq!(lab.count("work_record_items").await, "0");
    assert_eq!(lab.counts().await, counts);

    // A revoked agent's records are read and made as before.
    exec(
        &lab.u,
        format!(
            "UPDATE agents SET revoked_at = now() WHERE id = '{}'",
            lab.u.id
        ),
    )
    .await;
    let one = record_path(&record_id(1));
    read_of(&lab.get(Some(&lab.alice), &one).await);
    read_of(
        &lab.get(Some(&lab.alice), &history_path(&record_id(1)))
            .await,
    );
    let r = lab
        .put(Some(&lab.alice), &write, &item_body(0, &json!("x")))
        .await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    let second = lab.dataset().await;
    made(&lab.create(&lab.alice, &second, 9).await, 201);
    lab.u.finish().await;
}

// C8, C9
#[tokio::test]
async fn reading_needs_no_role_and_writing_needs_an_unscoped_worker() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    made(&lab.create(&lab.alice, &dataset, 1).await, 201);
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
    let second = lab.dataset().await;
    for caller in [&viewer, &none, &scoped] {
        read_of(&lab.get(Some(caller), &records_path(&dataset)).await);
        read_of(&lab.get(Some(caller), &record_path(&record_id(1))).await);
        read_of(&lab.get(Some(caller), &history_path(&record_id(1))).await);
        let write = item_path(&record_id(1), "note");
        let r = lab
            .put(Some(caller), &write, &item_body(0, &json!("x")))
            .await;
        problem(&r, 403, None, "write");
        assert_eq!(json(&r)["title"], "Not permitted to write work records");
        // Also where nothing would be written.
        let r = lab
            .put(Some(caller), &write, &item_body(0, &Value::Null))
            .await;
        problem(&r, 403, None, "unchanged");
        let r = lab.create(caller, &second, 2).await;
        problem(&r, 403, None, "create");
        // Also for the repeat of a request that made a record.
        let r = lab.create(caller, &dataset, 1).await;
        problem(&r, 403, None, "repeat");
    }
    assert_eq!(lab.counts().await, expect_counts(1, 1));
    assert_eq!(lab.count("work_record_items").await, "0");
    lab.u.finish().await;
}

// C12
#[tokio::test]
async fn a_caller_without_access_is_answered_before_the_body_is_read() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    made(&lab.create(&lab.alice, &dataset, 1).await, 201);
    let outside = who(&lab.u, "mallory", &["worker"]).await;
    let none = lab.member("rita", &[]).await;
    let addr = lab.u.s.addr;
    let item = item_path(&record_id(1), "note");
    for (caller, status) in [(&outside, 404), (&none, 403)] {
        for (method, path, bound) in [
            ("POST", records_path(&dataset), MAX_BODY),
            ("PUT", item.clone(), MAX_ITEM_BODY),
        ] {
            let announced = format!(
                "{method} {path} HTTP/1.1\r\n{}\r\nOrigin: {}\r\nCookie: {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                host_header(addr),
                pinned_origin(addr.port()),
                caller.cookie,
                bound + 1
            );
            let r = exchange_bytes(addr, &announced, b"", false).await;
            problem(&r, status, None, "a body over the bound");
            // The request asks to keep the connection: the server ends it, the body unread.
            assert_eq!(r.header("connection"), Some("close"), "{status}");
        }
        for (content_type, body) in [("application/json", "{"), ("text/plain", "x")] {
            let raw = lab.raw(Some(caller), &dataset, content_type, body);
            problem(&exchange(addr, &raw).await, status, None, body);
            let raw = lab.raw_put(Some(caller), &item, content_type, body);
            problem(&exchange(addr, &raw).await, status, None, body);
        }
    }
    assert_eq!(lab.counts().await, expect_counts(1, 1));
    assert_eq!(lab.count("work_record_items").await, "0");
    lab.u.finish().await;
}

// C13
#[tokio::test]
async fn access_lost_while_the_body_arrives_writes_nothing() {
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
        let (r, ()) = tokio::join!(lab.create(caller, &dataset, 1), async {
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
    assert_eq!(lab.counts().await, expect_counts(0, 0));
    lab.u.finish().await;
}

// C13
#[tokio::test]
async fn access_lost_while_an_item_write_arrives_writes_nothing() {
    let lab = Lab::new().await;
    let dataset = lab.dataset().await;
    made(&lab.create(&lab.alice, &dataset, 1).await, 201);
    let bob = lab.member("bob", &["worker"]).await;
    let item = item_path(&record_id(1), "note");
    for (caller, table, status) in [
        (&bob, "operator_roles", 403),
        (&lab.alice, "agent_allowed_operators", 404),
    ] {
        // The writing transaction waits for the record's row, after the check that precedes
        // the body.
        let mut hold = lab.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM work_records FOR UPDATE")
            .execute(&mut *hold)
            .await
            .unwrap();
        let body = item_body(0, &json!("x"));
        let (r, ()) = tokio::join!(lab.put(Some(caller), &item, &body), async {
            wait_for_lock(&lab.u.w, RECORD_LOCK).await;
            exec(
                &lab.u,
                format!("DELETE FROM {table} WHERE operator_id = '{}'", caller.id),
            )
            .await;
            hold.commit().await.unwrap();
        });
        problem(&r, status, None, table);
    }
    assert_eq!(lab.count("work_record_items").await, "0");
    lab.u.finish().await;
}

/// Has each insert into `table` remove the rows of the dataset `gone` after it has met them, as
/// the removal of that dataset by another transaction would: a statement trigger runs after an
/// insert that made no row too.
pub(crate) async fn free_ids_after_an_insert(lab: &Lab, table: &str, gone: &str) {
    exec(
        &lab.u,
        format!(
            "CREATE FUNCTION free_id() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 DELETE FROM {table} WHERE dataset_id = '{gone}'; RETURN NULL; END $$; \
             CREATE TRIGGER free_id AFTER INSERT ON {table} \
                 FOR EACH STATEMENT EXECUTE FUNCTION free_id()"
        ),
    )
    .await;
}

#[tokio::test]
async fn an_id_that_is_freed_while_the_record_is_made_is_used() {
    let lab = Lab::new().await;
    let gone = lab.dataset().await;
    made(&lab.create(&lab.alice, &gone, 1).await, 201);
    let dataset = lab.dataset().await;
    free_ids_after_an_insert(&lab, "work_records", &gone).await;
    let record = made(&lab.create(&lab.alice, &dataset, 1).await, 201);
    assert_eq!(record["datasetId"], dataset.as_str());
    assert_eq!(lab.count("work_records").await, "1");
    lab.u.finish().await;
}

// C63, C64
#[tokio::test]
async fn concurrent_creates_of_one_record_make_one() {
    let lab = Lab::new().await;
    for (first, second, statuses, what) in [
        (1, 1, [200, 201], "one ID"),
        (2, 3, [201, 409], "two IDs for one place"),
    ] {
        let dataset = lab.dataset().await;
        // Both inserts wait, then run at once.
        let mut hold = lab.u.w.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE work_records IN EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await
            .unwrap();
        let (a, b, ()) = tokio::join!(
            lab.create(&lab.alice, &dataset, first),
            lab.create(&lab.alice, &dataset, second),
            async {
                wait_for_locks(&lab.u.w, INSERT, 2).await;
                hold.commit().await.unwrap();
            }
        );
        let mut got = [a.status, b.status];
        got.sort_unstable();
        assert_eq!(got, statuses, "{what}: {} {}", a.body, b.body);
        for r in [&a, &b] {
            if r.status == 409 {
                problem(r, 409, Some("RECORD_EXISTS"), what);
            }
        }
    }
    assert_eq!(lab.counts().await, expect_counts(2, 2));
    lab.u.finish().await;
}

// C65
#[tokio::test]
async fn a_create_that_races_the_datasets_removal_is_404_or_goes_with_it() {
    let lab = Lab::new().await;

    // The removal commits first.
    let dataset = lab.dataset().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM datasets WHERE id = $1::uuid")
        .bind(&dataset)
        .execute(&mut *hold)
        .await
        .unwrap();
    let (r, ()) = tokio::join!(lab.create(&lab.alice, &dataset, 1), async {
        wait_for_lock(&lab.u.w, DATASET_LOCK).await;
        hold.commit().await.unwrap();
    });
    problem(&r, 404, None, "removed first");
    assert_eq!(lab.counts().await, expect_counts(0, 0));

    // The creation commits first, the removal waiting for it.
    let dataset = lab.dataset().await;
    let mut hold = lab.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE work_records IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let delete = format!("DELETE FROM datasets WHERE id = '{dataset}'");
    let (r, ()) = tokio::join!(lab.create(&lab.alice, &dataset, 2), async {
        wait_for_lock(&lab.u.w, INSERT).await;
        tokio::join!(exec(&lab.u, delete), async {
            wait_for_lock(&lab.u.w, "DELETE FROM datasets").await;
            hold.commit().await.unwrap();
        });
    });
    made(&r, 201);
    assert_eq!(lab.counts().await, expect_counts(0, 1));
    lab.u.finish().await;
}

// C2
#[tokio::test]
async fn removing_a_dataset_removes_its_records_items_and_history_and_nothing_else() {
    let lab = Lab::new().await;
    lab.template("other", 1).await;
    let (removed, kept) = (lab.dataset().await, lab.dataset().await);
    made(&lab.create(&lab.alice, &removed, 1).await, 201);
    let body = request_body(&record_id(2), "other", 1);
    made(&lab.post(&lab.alice, &removed, &body).await, 201);
    made(&lab.create(&lab.alice, &kept, 3).await, 201);
    for record in [1, 2, 3] {
        lab.write_item(&record_id(record), "note", "'\"x\"'").await;
    }

    exec(
        &lab.u,
        format!("DELETE FROM datasets WHERE id = '{removed}'"),
    )
    .await;

    for table in ["work_records", "work_record_items", "work_record_history"] {
        let column = if table == "work_records" {
            "id"
        } else {
            "record_id"
        };
        let left = lab
            .u
            .w
            .sql(&format!(
                "SELECT string_agg({column}::text, ',') FROM {table}"
            ))
            .await;
        assert_eq!(left, record_id(3), "{table}");
    }
    assert_eq!(lab.count("record_templates").await, "2");
    assert_eq!(lab.counts().await, expect_counts(1, 3));
    lab.u.finish().await;
}
