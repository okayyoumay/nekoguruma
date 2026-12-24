//! `GET /api/v1/agents` over real TCP against a throwaway PostgreSQL (design 6.6, 13.3,
//! ADR-463, ADR-469).

use std::time::Duration;

use futures_util::SinkExt;
use ngr_server_harness::http::{Reply, exchange};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::comm_log_uploads::{Who, raw_get, who};
use crate::control::{open_unreported, report, second_agent, token};
use crate::job_queue::settings;
use crate::redeem::json;
use crate::session::Up;
use crate::uploads::eventually;

const PATH: &str = "/api/v1/agents";

async fn get(u: &Up, cookie: Option<&str>) -> Reply {
    exchange(u.s.addr, &raw_get(u.s.addr, PATH, cookie)).await
}

/// The list `who` is answered with.
async fn list(u: &Up, who: &Who) -> Vec<Value> {
    let r = get(u, Some(&who.cookie)).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    json(&r).as_array().expect("an array").clone()
}

fn ids(listed: &[Value]) -> Vec<&str> {
    listed
        .iter()
        .map(|agent| agent["agentId"].as_str().unwrap())
        .collect()
}

/// The listed agent `id`.
async fn listed(u: &Up, who: &Who, id: &str) -> Value {
    list(u, who)
        .await
        .into_iter()
        .find(|agent| agent["agentId"] == id)
        .unwrap_or_else(|| panic!("{id} is not listed"))
}

async fn exec(u: &Up, sql: String) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&u.w.pool)
        .await
        .unwrap();
}

/// Puts `operator` on the allow-list of the agent `id`.
async fn allow(u: &Up, id: &str, operator: &str) {
    exec(
        u,
        format!(
            "INSERT INTO agent_allowed_operators (tenant_id, agent_id, operator_id) \
             SELECT tenant_id, id, '{operator}' FROM agents WHERE id = '{id}'"
        ),
    )
    .await;
}

#[tokio::test]
async fn an_operator_sees_the_agents_that_list_it_and_no_other() {
    let u = Up::new().await;
    let (second, _) = second_agent(&u).await;
    // No role: the allow-list is the authorization.
    let alice = who(&u, "alice", &[]).await;
    let bob = who(&u, "bob", &["worker", "admin"]).await;
    assert_eq!(list(&u, &bob).await, Vec::<Value>::new());

    // The second agent is taken from alice and given to bob.
    exec(
        &u,
        format!("DELETE FROM agent_allowed_operators WHERE agent_id = '{second}'"),
    )
    .await;
    allow(&u, &second, &bob.id).await;

    assert_eq!(ids(&list(&u, &alice).await), [u.id.as_str()]);
    assert_eq!(ids(&list(&u, &bob).await), [second.as_str()]);
    u.finish().await;
}

#[tokio::test]
async fn a_revoked_agent_is_not_listed() {
    let u = Up::new().await;
    let (second, _) = second_agent(&u).await;
    let alice = who(&u, "alice", &[]).await;
    assert_eq!(list(&u, &alice).await.len(), 2);
    exec(
        &u,
        format!("UPDATE agents SET revoked_at = now() WHERE id = '{}'", u.id),
    )
    .await;
    assert_eq!(ids(&list(&u, &alice).await), [second.as_str()]);
    u.finish().await;
}

#[tokio::test]
async fn a_request_without_a_live_session_is_refused_as_for_the_whoami_route() {
    let u = Up::new().await;
    let unknown = format!("ngr_session={}", "A".repeat(43));
    for (what, cookie) in [
        ("no cookie", None),
        ("an unknown session", Some(unknown.as_str())),
    ] {
        let r = get(&u, cookie).await;
        let me = exchange(u.s.addr, &raw_get(u.s.addr, "/api/v1/me", cookie)).await;
        assert_eq!(r.status, 401, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.body, me.body, "{what}");
        for header in ["www-authenticate", "set-cookie"] {
            assert_eq!(r.header(header), me.header(header), "{what}: {header}");
        }
    }
    u.finish().await;
}

#[tokio::test]
async fn an_agent_is_listed_with_its_row_in_order_of_display_name_then_id() {
    let u = Up::new().await;
    let (second, _) = second_agent(&u).await;
    let (third, _) = second_agent(&u).await;
    let alice = who(&u, "alice", &[]).await;
    exec(
        &u,
        format!(
            "UPDATE agents SET display_name = 'Bay 2' WHERE id = '{}'; \
             UPDATE agents SET display_name = 'Bay 1' WHERE id IN ('{second}', '{third}'); \
             UPDATE agents SET mode = 'device', preset = 'shared', allow_remote = true \
             WHERE id = '{}'",
            u.id, u.id
        ),
    )
    .await;
    let mut same_name = [second.as_str(), third.as_str()];
    same_name.sort_unstable();
    let agents = list(&u, &alice).await;
    assert_eq!(ids(&agents), [same_name[0], same_name[1], u.id.as_str()]);
    // The whole document: no capabilities property before a report has been stored.
    assert_eq!(
        agents[2],
        json!({
            "agentId": u.id,
            "displayName": "Bay 2",
            "online": false,
            "mode": "device",
            "allowRemote": true,
            "preset": "shared",
        })
    );
    u.finish().await;
}

#[tokio::test]
async fn an_agent_is_online_while_its_control_channel_is_open_and_shows_its_stored_report() {
    let u = Up::with_queue(2, Some(settings(Duration::from_secs(60)))).await;
    let (second, _) = second_agent(&u).await;
    let alice = who(&u, "alice", &[]).await;
    let before = listed(&u, &alice, &u.id).await;
    assert_eq!(before["online"], false);
    assert_eq!(before.get("capabilities"), None);

    let mut client = open_unreported(u.s.addr, &token(&u).await).await;
    assert_eq!(listed(&u, &alice, &u.id).await["online"], true);
    assert_eq!(listed(&u, &alice, &second).await["online"], false);

    let sent = report(&["vci-1"], &[1]);
    client
        .send(Message::Text(sent.clone().into()))
        .await
        .unwrap();
    eventually("the report to be listed", async || {
        listed(&u, &alice, &u.id)
            .await
            .get("capabilities")
            .is_some()
    })
    .await;
    let mut expected: Value = serde_json::from_str(&sent).unwrap();
    expected.as_object_mut().unwrap().remove("type");
    assert_eq!(listed(&u, &alice, &u.id).await["capabilities"], expected);

    client.close(None).await.unwrap();
    drop(client);
    eventually("the agent to be offline", async || {
        listed(&u, &alice, &u.id).await["online"] == false
    })
    .await;
    // The stored report outlives the connection.
    assert_eq!(listed(&u, &alice, &u.id).await["capabilities"], expected);
    u.finish().await;
}

#[tokio::test]
async fn a_failed_read_is_503_and_names_no_cause() {
    let u = Up::new().await;
    let alice = who(&u, "alice", &[]).await;
    // The session check does not read this table; the list does.
    exec(
        &u,
        "ALTER TABLE agent_allowed_operators RENAME TO gone".to_owned(),
    )
    .await;
    let r = get(&u, Some(&alice.cookie)).await;
    assert_eq!(r.status, 503, "{} {}", r.head, r.body);
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(json(&r)["title"], "Agents unavailable", "{}", r.body);
    assert!(!r.body.contains("gone"), "{}", r.body);
    u.finish().await;
}
