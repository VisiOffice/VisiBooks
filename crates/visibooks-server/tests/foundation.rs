mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use visibooks_domain::permissions::{Permission, Role};

#[tokio::test]
async fn app_role_cannot_bypass_row_level_security() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let r = sqlx::query("SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user")
        .fetch_one(app.store.pool())
        .await
        .unwrap();
    assert!(!r.get::<bool, _>("rolsuper"), "tests must run as a non-superuser");
    assert!(!r.get::<bool, _>("rolbypassrls"));
}

/// Every table with a `company_id` (other than the access tables) must have
/// row-level security enabled and forced. Add RLS with
/// `SELECT visibooks_enable_rls('<table>')` in the migration.
#[tokio::test]
async fn every_company_table_has_forced_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let rows = sqlx::query(
        "SELECT c.relname, c.relrowsecurity, c.relforcerowsecurity
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind = 'r'
           AND EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'company_id' AND NOT a.attisdropped)
           AND c.relname NOT IN ('grants', 'agent_keys')",
    )
    .fetch_all(app.store.pool())
    .await
    .unwrap();
    assert!(!rows.is_empty());
    for r in rows {
        let t: String = r.get("relname");
        assert!(
            r.get::<bool, _>("relrowsecurity") && r.get::<bool, _>("relforcerowsecurity"),
            "{t} lacks forced RLS"
        );
    }
}

#[tokio::test]
async fn companies_cannot_see_each_other() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice").await;
    let a = app.company(&alice).await;
    let b = app.company(&alice).await;
    TestApp::ok(app.run(&alice, a, "company.rename", json!({ "name": "A Books" })).await);
    let in_b = TestApp::ok(app.run(&alice, b, "event.list", empty()).await);
    assert_eq!(in_b["events"].as_array().unwrap().len(), 0);
    let in_a = TestApp::ok(app.run(&alice, a, "event.list", empty()).await);
    assert_eq!(in_a["events"][0]["kind"], "company.renamed");

    // Unscoped, company tables are empty.
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM events")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(n, 0);
}

#[tokio::test]
async fn strangers_get_not_found_and_roles_are_enforced() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let stranger = app.person("Stranger").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    assert_eq!(code(app.run(&stranger, c, "company.get", empty()).await), "not_found");
    TestApp::ok(app.run(&viewer, c, "company.get", empty()).await);
    assert_eq!(
        code(app.run(&viewer, c, "company.rename", json!({ "name": "X" })).await),
        "forbidden"
    );
}

#[tokio::test]
async fn agents_cannot_run_person_only_commands() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    assert_eq!(
        code(app.run(&agent, c, "company.rename", json!({ "name": "X" })).await),
        "person_only"
    );
    TestApp::ok(app.run(&agent, c, "company.get", empty()).await);
    let other = app.company(&owner).await;
    assert_eq!(code(app.run(&agent, other, "company.get", empty()).await), "forbidden");
}

#[tokio::test]
async fn preview_changes_nothing_and_no_op_writes_are_refused() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let p = TestApp::ok(
        app.preview(&owner, c, "company.rename", json!({ "name": "Previewed" }))
            .await,
    );
    assert_eq!(p["preview"], true);
    assert_eq!(p["company"]["name"], "Previewed");
    let now = TestApp::ok(app.run(&owner, c, "company.get", empty()).await);
    assert_eq!(now["company"]["name"], "Test Company");
    assert_eq!(
        code(
            app.run(&owner, c, "company.rename", json!({ "name": "Test Company" }))
                .await
        ),
        "no_change"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "company.rename", json!({ "name": "X", "extra": 1 }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn events_are_append_only() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    TestApp::ok(app.run(&owner, c, "company.rename", json!({ "name": "Renamed" })).await);
    let mut tx = app.store.begin(c).await.unwrap();
    let err = sqlx::query("UPDATE events SET kind = 'x'")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("append-only"), "{err}");
}

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn mcp_lists_only_allowed_tools_and_runs_them() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (_, key) = app.agent(c, &owner, &[Permission::Read]).await;
    let list = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"list_entities"));
    assert!(
        !names.contains(&"company_rename"),
        "person-only tools are hidden from agents"
    );
    let call = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "company_get", "arguments": {} } })).await;
    assert_eq!(call["result"]["structuredContent"]["company"]["id"], c.to_string());
    let bad = mcp(
        &app,
        "vbk_nope",
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    )
    .await;
    assert_eq!(bad["error"]["code"], "forbidden");
}
