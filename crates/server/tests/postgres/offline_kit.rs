//! The offline-kit marks (design 5.7.2, ADR-612): the three routes over real TCP against a
//! throwaway PostgreSQL and the real pinned RustFS (`NGR_TEST_RUSTFS_BIN`), which holds the
//! documents the mark reads. Documents are stored through the server's own route.

use diag_ir::declaration::{EcuDocumentT, EcuVariantT, ProtocolT, encode_ecu_document};
use diag_ir::plan::{IdentificationPlan, PLAN_SCHEMA_VERSION, PlanDefinition, Selection};
use diag_ir::{IR_SCHEMA_VERSION, Op, Program};
use ngr_local_guard::pinned_origin;
use ngr_server_harness::http::{Reply, document_name, exchange, exchange_bytes, host_header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::comm_log_uploads::raw_get;
use crate::documents::{Operator, operator_at};
use crate::job_read::{OTHER_TENANT, other_tenant};
use crate::redeem::json as body_of;
use crate::retention_settings::request;
use crate::uploads::{Fx, With};

const PATH: &str = "/api/v1/offline-kit/documents";

/// A program whose instructions are `code`, with a UDS read request as its one constant.
fn program(code: Vec<Op>) -> Program {
    Program {
        schema_version: IR_SCHEMA_VERSION,
        code,
        constants: vec![vec![0x22, 0xF1, 0x90]],
        sections: Vec::new(),
        source_map: Vec::new(),
        identity: Default::default(),
        preconditions: Default::default(),
        flash: Vec::new(),
        targets: Vec::new(),
        actuator_test: false,
    }
}

fn reads() -> Program {
    program(vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }])
}

/// A document of the variant `name` with `links` protocols, each UDS on CAN, whose procedure is
/// `program`. A job has a link only when there is exactly one.
fn document(name: &str, links: usize, program: Option<&Program>) -> Vec<u8> {
    let mut protocol = ProtocolT::default();
    protocol.short_name = Some("ISO15765".to_owned());
    protocol.application_layer = Some("UDS".to_owned());
    protocol.baud_rate = 500_000;
    protocol.tx_id = 0x7E0;
    protocol.rx_id = 0x7E8;
    let mut variant = EcuVariantT::default();
    variant.short_name = Some(name.to_owned());
    variant.protocols = Some(vec![protocol; links]);
    let mut document = EcuDocumentT::default();
    document.schema_version = IR_SCHEMA_VERSION;
    document.source_format = Some("odx".to_owned());
    document.source_digest = Some("cd".repeat(32));
    document.variant = Some(Box::new(variant));
    document.procedure = program.map(|program| postcard::to_allocvec(program).unwrap());
    encode_ecu_document(&document)
}

fn plan(tag: &str, named: &[u8]) -> Vec<u8> {
    IdentificationPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        selection: Selection::EveryEcu,
        candidates: Vec::new(),
        definitions: vec![PlanDefinition {
            id: format!("ecu-{tag}"),
            documents: vec![Sha256::digest(named).into()],
        }],
    }
    .encode()
    .expect("the plan encodes")
}

struct Lab {
    fx: Fx,
    tenant: String,
    admin: Operator,
    worker: Operator,
}

impl Lab {
    async fn new() -> Lab {
        let fx = Fx::tuned(With::Real, |backend| backend).await;
        let tenant = fx
            .sql(&format!(
                "SELECT tenant_id::text FROM agents WHERE id = '{}'",
                fx.u.id
            ))
            .await;
        let admin = operator(&fx, &tenant, "ada", &[("admin", "{}")]).await;
        let worker = operator(&fx, &tenant, "wanda", &[("worker", "{}")]).await;
        Lab {
            fx,
            tenant,
            admin,
            worker,
        }
    }

    /// Stores `bytes` as `who` through the document route; the name they are stored under.
    async fn store_as(&self, who: &Operator, bytes: &[u8], query: &str) -> String {
        let addr = self.fx.u.s.addr;
        let name = document_name(bytes);
        let head = format!(
            "PUT /api/v1/documents/{name}{query} HTTP/1.1\r\n{}\r\nOrigin: {}\r\nCookie: {}\r\n\
             Content-Type: application/octet-stream\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            host_header(addr),
            pinned_origin(addr.port()),
            who.cookie,
            bytes.len()
        );
        let r = exchange_bytes(addr, &head, bytes, false).await;
        assert_eq!(r.status, 201, "{} {}", r.head, r.body);
        name
    }

    async fn store(&self, bytes: &[u8]) -> String {
        self.store_as(&self.worker, bytes, "").await
    }

    async fn store_plan(&self, tag: &str, named: &[u8]) -> String {
        self.store_as(&self.worker, &plan(tag, named), "?kind=identificationPlan")
            .await
    }

    async fn send(&self, method: &str, path: &str, who: Option<&Operator>, origin: bool) -> Reply {
        let addr = self.fx.u.s.addr;
        let pinned = pinned_origin(addr.port());
        let raw = request(
            addr,
            method,
            path,
            who,
            origin.then_some(pinned.as_str()),
            None,
            "",
        );
        exchange(addr, &raw).await
    }

    async fn mark(&self, who: &Operator, name: &str) -> Reply {
        self.send("PUT", &format!("{PATH}/{name}"), Some(who), true)
            .await
    }

    async fn unmark(&self, who: &Operator, name: &str) -> Reply {
        self.send("DELETE", &format!("{PATH}/{name}"), Some(who), true)
            .await
    }

    async fn list_as(&self, who: Option<&Operator>) -> Reply {
        let addr = self.fx.u.s.addr;
        exchange(
            addr,
            &raw_get(addr, PATH, who.map(|who| who.cookie.as_str())),
        )
        .await
    }

    async fn listed(&self, who: &Operator) -> Value {
        let r = self.list_as(Some(who)).await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        body_of(&r)["documents"].take()
    }

    /// The names of the marked rows of every tenant.
    async fn marked(&self) -> String {
        self.fx
            .sql(
                "SELECT coalesce(string_agg(digest, ',' ORDER BY digest), '') \
                 FROM ir_documents WHERE offline_kit",
            )
            .await
    }

    /// The marking and unmarking audit rows, oldest first, as JSON.
    async fn audits(&self) -> Value {
        let rows = self
            .fx
            .sql(
                "SELECT coalesce(json_agg(json_build_array(action, tenant_id, operator_id, detail) \
                 ORDER BY id), '[]')::text FROM audit_log WHERE action LIKE 'offlineKit%'",
            )
            .await;
        serde_json::from_str(&rows).unwrap()
    }

    fn audit(&self, action: &str, detail: &Value) -> Value {
        json!([action, self.tenant, self.admin.id(), detail])
    }
}

async fn operator(fx: &Fx, tenant: &str, name: &str, roles: &[(&str, &str)]) -> Operator {
    operator_at(&fx.u.w.pool, &fx.u.operator_sessions, tenant, name, roles).await
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_administrator_with_no_scope_marks_unmarks_and_lists() {
    let lab = Lab::new().await;
    let name = lab.store(&document("v", 1, Some(&reads()))).await;
    let scoped = operator(
        &lab.fx,
        &lab.tenant,
        "sam",
        &[("admin", r#"{"agent":"x"}"#)],
    )
    .await;
    for who in [&lab.worker, &scoped] {
        assert_eq!(lab.mark(who, &name).await.status, 403);
        assert_eq!(lab.unmark(who, &name).await.status, 403);
        assert_eq!(lab.list_as(Some(who)).await.status, 403);
    }
    let path = format!("{PATH}/{name}");
    assert_eq!(lab.send("PUT", &path, None, true).await.status, 401);
    assert_eq!(lab.list_as(None).await.status, 401);
    assert_eq!(
        lab.send("PUT", &path, Some(&lab.admin), false).await.status,
        403,
        "no Origin"
    );
    assert_eq!(lab.marked().await, "");
    assert_eq!(lab.audits().await, json!([]));
    lab.fx.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_the_tenant_does_not_hold_is_not_found() {
    let lab = Lab::new().await;
    let name = lab.store(&document("v", 1, Some(&reads()))).await;
    assert_eq!(lab.mark(&lab.admin, &name).await.status, 200);
    other_tenant(&lab.fx.u).await;
    let other = operator(&lab.fx, OTHER_TENANT, "omar", &[("admin", "{}")]).await;
    let absent = document_name(b"nothing stored");
    for (who, target) in [(&other, &name), (&lab.admin, &absent)] {
        assert_eq!(lab.mark(who, target).await.status, 404);
        assert_eq!(lab.unmark(who, target).await.status, 404);
    }
    assert_eq!(lab.listed(&other).await, json!([]));
    assert_eq!(lab.mark(&lab.admin, "abc").await.status, 400);
    // The other tenant's requests left the first tenant's mark alone.
    assert_eq!(lab.marked().await, name);
    assert_eq!(lab.audits().await.as_array().unwrap().len(), 1);
    lab.fx.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_an_agent_would_refuse_is_not_marked() {
    let lab = Lab::new().await;
    let mut actuator = reads();
    actuator.actuator_test = true;
    let mut hmi = program(vec![Op::HmiRequest { form: 0 }]);
    hmi.constants = vec![
        diag_ir::hmi::encode_template(&diag_ir::hmi::HmiTemplate {
            id: "confirm".to_owned(),
            params: Vec::new(),
        })
        .unwrap(),
    ];
    let writes = program(vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x2E }]);
    for (name, links, procedure, why) in [
        ("Writer", 1, Some(&writes), "instruction 1 is refused"),
        ("Asker", 1, Some(&hmi), "needs the server"),
        ("Mover", 1, Some(&actuator), "actuator test"),
        ("Unlinked", 2, Some(&reads()), "no usable link"),
        ("Bare", 1, None, "no procedure"),
    ] {
        let digest = lab.store(&document(name, links, procedure)).await;
        let r = lab.mark(&lab.admin, &digest).await;
        assert_eq!(r.status, 422, "{name}: {} {}", r.head, r.body);
        let problem = body_of(&r);
        assert_eq!(problem["code"], "OFFLINE_KIT_DOCUMENT_REFUSED", "{name}");
        let detail = problem["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("variant {name}:")) && detail.contains(why),
            "{detail}"
        );
    }
    assert_eq!(lab.marked().await, "");
    assert_eq!(lab.audits().await, json!([]));
    lab.fx.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn marking_and_unmarking_are_idempotent_and_audited_once() {
    let lab = Lab::new().await;
    let name = lab.store(&document("Reader", 1, Some(&reads()))).await;
    for _ in 0..2 {
        let r = lab.mark(&lab.admin, &name).await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        assert_eq!(body_of(&r), json!({"sha256": name, "kind": "ecuDocument"}));
    }
    assert_eq!(
        lab.listed(&lab.admin).await,
        json!([{"sha256": name, "kind": "ecuDocument", "variantName": "Reader"}])
    );
    for _ in 0..2 {
        assert_eq!(lab.unmark(&lab.admin, &name).await.status, 204);
    }
    assert_eq!(lab.listed(&lab.admin).await, json!([]));
    let detail = json!({"digest": name, "kind": "ecuDocument"});
    assert_eq!(
        lab.audits().await,
        json!([
            lab.audit("offlineKitDocumentMarked", &detail),
            lab.audit("offlineKitDocumentUnmarked", &detail),
        ])
    );
    lab.fx.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_plan_replaces_the_first() {
    let lab = Lab::new().await;
    let named = document("Reader", 1, Some(&reads()));
    let document_name = lab.store(&named).await;
    let first = lab.store_plan("a", &named).await;
    let second = lab.store_plan("b", &named).await;
    assert_eq!(lab.mark(&lab.admin, &document_name).await.status, 200);
    assert_eq!(lab.mark(&lab.admin, &first).await.status, 200);
    assert_eq!(lab.mark(&lab.admin, &second).await.status, 200);
    // The ECU document keeps its mark; only the earlier plan lost its own.
    let mut want = [document_name, second.clone()];
    want.sort_unstable();
    assert_eq!(lab.marked().await, want.join(","));
    assert_eq!(
        lab.audits().await[2],
        lab.audit(
            "offlineKitDocumentMarked",
            &json!({"digest": second, "kind": "identificationPlan", "replaced": first})
        )
    );
    // The database itself refuses a second marked plan.
    let both = sqlx::query("UPDATE ir_documents SET offline_kit = true WHERE digest = $1")
        .bind(&first)
        .execute(&lab.fx.u.w.pool)
        .await;
    assert_eq!(
        both.unwrap_err()
            .as_database_error()
            .and_then(|e| e.constraint()),
        Some("ir_documents_one_offline_kit_plan")
    );
    lab.fx.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plans_marked_at_once_leave_one_marked() {
    let lab = Lab::new().await;
    let named = document("Reader", 1, Some(&reads()));
    lab.store(&named).await;
    let mut plans = Vec::new();
    for tag in ["a", "b", "c", "d"] {
        plans.push(lab.store_plan(tag, &named).await);
    }
    let (a, b, c, d) = tokio::join!(
        lab.mark(&lab.admin, &plans[0]),
        lab.mark(&lab.admin, &plans[1]),
        lab.mark(&lab.admin, &plans[2]),
        lab.mark(&lab.admin, &plans[3]),
    );
    for r in [a, b, c, d] {
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    }
    assert_eq!(lab.listed(&lab.admin).await.as_array().unwrap().len(), 1);
    lab.fx.finish().await;
}
