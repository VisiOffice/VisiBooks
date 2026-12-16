mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Role;
use visibooks_server::Actor;
use visibooks_store::mutation_decisions;

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected Actor::Person"),
    }
}

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn rest_with_key(
    app: &TestApp,
    key: &str,
    company_id: Uuid,
    name: &str,
    input: Value,
    preview: bool,
) -> (StatusCode, Value) {
    let req = Request::post(format!("/api/companies/{company_id}/commands/{name}"))
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": input, "preview": preview }).to_string()))
        .unwrap();
    send(app, req).await
}

async fn mcp_call(app: &TestApp, key: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

fn parse_mcp_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got {res}");
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .expect("MCP error content text");
    serde_json::from_str(text).expect("MCP error JSON")
}

async fn create_two_accounts(app: &TestApp, owner: &Actor, company: Uuid) -> (Uuid, Uuid) {
    let cash = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "number": "1000",
                "name": "Operating Cash",
                "account_type": "asset",
                "sub_type": "bank",
                "normal_balance": "debit"
            }),
        )
        .await,
    );
    let exp = TestApp::ok(
        app.run(
            owner,
            company,
            "account.create",
            json!({
                "number": "5000",
                "name": "Office Supplies",
                "account_type": "expense",
                "sub_type": "other_expense",
                "normal_balance": "debit"
            }),
        )
        .await,
    );
    (
        cash["account"]["id"].as_str().unwrap().parse().unwrap(),
        exp["account"]["id"].as_str().unwrap().parse().unwrap(),
    )
}

#[tokio::test]
async fn agent_key_expiry_refused_at_auth_and_updatable() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let t0 = app.now();

    // Past and equal expires_at refused at creation.
    for bad_exp in [t0 - Duration::seconds(1), t0] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    c,
                    "agent_key.create",
                    json!({
                        "name": "Already Expired",
                        "scopes": ["read"],
                        "expires_at": bad_exp,
                    }),
                )
                .await
            ),
            "invalid_input"
        );
    }

    // Create a key expiring in 2 hours.
    let exp_at = t0 + Duration::hours(2);
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.create",
            json!({
                "name": "Short-Lived Reader",
                "scopes": ["read"],
                "expires_at": exp_at,
            }),
        )
        .await,
    );
    let raw_key = created["raw_key"].as_str().unwrap().to_owned();
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();
    let stored_exp: DateTime<Utc> = serde_json::from_value(created["agent_key"]["expires_at"].clone()).unwrap();
    assert_eq!(stored_exp, exp_at);
    assert!(created["agent_key"]["last_used_at"].is_null());

    // Works before expiry and records last_used_at.
    let t_use = t0 + Duration::minutes(30);
    app.set_now(t_use);
    let (s, _) = rest_with_key(&app, &raw_key, c, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::OK);

    let listed = TestApp::ok(app.run(&owner, c, "agent_key.list", empty()).await);
    let last_used: DateTime<Utc> = serde_json::from_value(listed["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(last_used, t_use);

    // At exact expiry timestamp (expires_at <= now), refused on REST and MCP with stable code.
    app.set_now(exp_at);
    let (s, body) = rest_with_key(&app, &raw_key, c, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_expired");

    let (s, body) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_expired");

    // Failed auth does NOT advance last_used_at.
    let listed = TestApp::ok(app.run(&owner, c, "agent_key.list", empty()).await);
    let last_used_after: DateTime<Utc> =
        serde_json::from_value(listed["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(last_used_after, t_use);

    // Extending expiry (or clearing it with null) restores auth.
    let t_later = exp_at + Duration::hours(1);
    app.set_now(t_later);
    let new_exp = t_later + Duration::hours(24);
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.update",
            json!({ "key_id": key_id, "expires_at": new_exp }),
        )
        .await,
    );
    let updated_exp: DateTime<Utc> = serde_json::from_value(updated["agent_key"]["expires_at"].clone()).unwrap();
    assert_eq!(updated_exp, new_exp);

    let (s, _) = rest_with_key(&app, &raw_key, c, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::OK);

    // Clearing expiry with null removes expiration permanently.
    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.update",
            json!({ "key_id": key_id, "expires_at": null }),
        )
        .await,
    );
    assert!(cleared["agent_key"]["expires_at"].is_null());

    app.set_now(new_exp + Duration::days(365));
    let (s, _) = rest_with_key(&app, &raw_key, c, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn agent_key_pause_resume_revoke_lifecycle_and_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let accountant = app.person("Accountant").await;
    let viewer = app.person("Viewer").await;
    let c_a = app.company(&owner).await;
    let c_b = app.company(&owner).await;
    app.grant(c_a, &accountant, Role::Accountant).await;
    app.grant(c_a, &viewer, Role::Viewer).await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c_a,
            "agent_key.create",
            json!({ "name": "Ops Bot", "scopes": ["read", "prepare"] }),
        )
        .await,
    );
    let raw_key = created["raw_key"].as_str().unwrap().to_owned();
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    // Non-admins cannot pause, resume, or update keys.
    for non_admin in [&viewer, &accountant] {
        for (cmd, input) in [
            ("agent_key.pause", json!({ "key_id": key_id })),
            ("agent_key.resume", json!({ "key_id": key_id })),
            ("agent_key.update", json!({ "key_id": key_id, "name": "Nope" })),
        ] {
            assert_eq!(code(app.run(non_admin, c_a, cmd, input).await), "forbidden");
        }
    }

    // Cross-company pause/resume/update returns not_found.
    for (cmd, input) in [
        ("agent_key.pause", json!({ "key_id": key_id })),
        ("agent_key.resume", json!({ "key_id": key_id })),
        ("agent_key.update", json!({ "key_id": key_id, "name": "Other" })),
    ] {
        assert_eq!(code(app.run(&owner, c_b, cmd, input).await), "not_found");
    }

    // Resuming a non-paused key is no_change.
    assert_eq!(
        code(
            app.run(&owner, c_a, "agent_key.resume", json!({ "key_id": key_id }))
                .await
        ),
        "no_change"
    );

    // Previewing pause does not pause the key.
    let preview = TestApp::ok(
        app.preview(&owner, c_a, "agent_key.pause", json!({ "key_id": key_id }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    let (s, _) = rest_with_key(&app, &raw_key, c_a, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::OK);

    // Pause the key.
    let t_pause = app.now() + Duration::minutes(10);
    app.set_now(t_pause);
    let paused = TestApp::ok(
        app.run(&owner, c_a, "agent_key.pause", json!({ "key_id": key_id }))
            .await,
    );
    let paused_at: DateTime<Utc> = serde_json::from_value(paused["agent_key"]["paused_at"].clone()).unwrap();
    assert_eq!(paused_at, t_pause);
    assert_eq!(paused["agent_key"]["paused_by"], person_id(&owner).to_string());

    // Pausing again is no_change.
    assert_eq!(
        code(
            app.run(&owner, c_a, "agent_key.pause", json!({ "key_id": key_id }))
                .await
        ),
        "no_change"
    );

    // Paused key is refused at auth on REST and MCP with `agent_key_paused`.
    let t_blocked = t_pause + Duration::minutes(5);
    app.set_now(t_blocked);
    let (s, body) = rest_with_key(&app, &raw_key, c_a, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_paused");

    let (s, body) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_paused");

    // Resume the key.
    let t_resume = t_blocked + Duration::minutes(5);
    app.set_now(t_resume);
    let resumed = TestApp::ok(
        app.run(&owner, c_a, "agent_key.resume", json!({ "key_id": key_id }))
            .await,
    );
    assert!(resumed["agent_key"]["paused_at"].is_null());
    assert!(resumed["agent_key"]["paused_by"].is_null());

    // Resumed key works again and records last_used_at via MCP too.
    let (s, _) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let listed = TestApp::ok(app.run(&owner, c_a, "agent_key.list", empty()).await);
    let last_used: DateTime<Utc> = serde_json::from_value(listed["agent_keys"][0]["last_used_at"].clone()).unwrap();
    assert_eq!(last_used, t_resume);

    // Pause, then revoke -> revoked succeeds and takes precedence over paused.
    TestApp::ok(
        app.run(&owner, c_a, "agent_key.pause", json!({ "key_id": key_id }))
            .await,
    );
    let t_revoke = t_resume + Duration::minutes(5);
    app.set_now(t_revoke);
    let revoked = TestApp::ok(
        app.run(&owner, c_a, "agent_key.revoke", json!({ "key_id": key_id }))
            .await,
    );
    assert_eq!(revoked["agent_key"]["revoked_by"], person_id(&owner).to_string());

    let (s, body) = rest_with_key(&app, &raw_key, c_a, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "agent_key_revoked");

    // Cannot pause, resume, or update a revoked key.
    assert_eq!(
        code(
            app.run(&owner, c_a, "agent_key.pause", json!({ "key_id": key_id }))
                .await
        ),
        "agent_key_revoked"
    );
    assert_eq!(
        code(
            app.run(&owner, c_a, "agent_key.resume", json!({ "key_id": key_id }))
                .await
        ),
        "agent_key_revoked"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c_a,
                "agent_key.update",
                json!({ "key_id": key_id, "name": "Too Late" }),
            )
            .await
        ),
        "agent_key_revoked"
    );

    // Event log recorded created, paused, resumed, paused, revoked (and never the raw key).
    let events = TestApp::ok(app.run(&owner, c_a, "event.list", empty()).await);
    assert!(!events.to_string().contains(&raw_key));
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "agent_key.revoked",
            "agent_key.paused",
            "agent_key.resumed",
            "agent_key.paused",
            "agent_key.created",
        ]
    );
}

#[tokio::test]
async fn agent_key_update_rename_read_only_expiry_and_scopes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.create",
            json!({ "name": "Original", "scopes": ["read"] }),
        )
        .await,
    );
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    // Validation errors on update.
    for bad in [
        json!({ "key_id": key_id, "name": "   " }),
        json!({ "key_id": key_id, "name": "x".repeat(121) }),
        json!({ "key_id": key_id, "expires_at": app.now() }),
        json!({ "key_id": key_id, "scopes": ["admin"] }),
        json!({ "key_id": key_id, "scopes": ["control"] }),
        json!({ "key_id": key_id, "scopes": [] }),
        json!({ "key_id": key_id, "unknown": 1 }),
    ] {
        assert_eq!(code(app.run(&owner, c, "agent_key.update", bad).await), "invalid_input");
    }

    // Empty / identical update returns no_change.
    assert_eq!(
        code(
            app.run(&owner, c, "agent_key.update", json!({ "key_id": key_id }))
                .await
        ),
        "no_change"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "agent_key.update",
                json!({ "key_id": key_id, "name": "Original", "read_only": false, "expires_at": null }),
            )
            .await
        ),
        "no_change"
    );

    // Update name, expiry, read_only, and scopes together.
    let exp = app.now() + Duration::days(30);
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.update",
            json!({
                "key_id": key_id,
                "name": "  Bookkeeper Bot  ",
                "expires_at": exp,
                "read_only": true,
                "scopes": ["prepare", "read", "prepare"],
            }),
        )
        .await,
    );
    assert_eq!(updated["agent_key"]["name"], "Bookkeeper Bot");
    assert_eq!(updated["agent_key"]["read_only"], true);
    assert_eq!(updated["agent_key"]["scopes"], json!(["read", "prepare"]));
    let got_exp: DateTime<Utc> = serde_json::from_value(updated["agent_key"]["expires_at"].clone()).unwrap();
    assert_eq!(got_exp, exp);

    // Event emitted with changes map.
    let events = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert_eq!(events["events"][0]["kind"], "agent_key.updated");
    assert_eq!(events["events"][0]["payload"]["changes"]["name"]["from"], "Original");
    assert_eq!(
        events["events"][0]["payload"]["changes"]["name"]["to"],
        "Bookkeeper Bot"
    );
    assert_eq!(events["events"][0]["payload"]["changes"]["read_only"]["to"], true);
}

#[tokio::test]
async fn read_only_key_refuses_all_non_read_commands_and_hides_them_in_mcp() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let (cash_id, exp_id) = create_two_accounts(&app, &owner, c).await;

    // Create a read-only key that still holds read/prepare/post scopes.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.create",
            json!({
                "name": "Auditor Bot",
                "scopes": ["read", "prepare", "post"],
                "read_only": true,
            }),
        )
        .await,
    );
    let raw_key = created["raw_key"].as_str().unwrap().to_owned();
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["agent_key"]["read_only"], true);

    // Read commands succeed, and company.get reports read_only: true.
    let (s, info) = rest_with_key(&app, &raw_key, c, "company.get", empty(), false).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(info["access"]["read_only"], true);

    let (s, _) = rest_with_key(&app, &raw_key, c, "account.list", empty(), false).await;
    assert_eq!(s, StatusCode::OK);

    // MCP tools/list exposes ONLY Read-tier tools (every tool has readOnlyHint: true).
    let (s, tools_res) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let tools = tools_res["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for t in tools {
        assert_eq!(
            t["annotations"]["readOnlyHint"], true,
            "read-only key must never see non-read tool {}",
            t["name"]
        );
    }
    assert!(tool_names.contains(&"list_entities"));
    assert!(tool_names.contains(&"account_list"));
    for blocked in [
        "journal_create",
        "proposal_create",
        "propose_journal_entry",
        "propose_reversal",
        "propose_closing_entry",
        "csv_import_preview",
        "attachment_create",
        "journal_set_contact",
    ] {
        assert!(!tool_names.contains(&blocked), "read-only key must not list {blocked}");
    }

    // Calling non-Read commands via REST (commit and preview) or MCP is refused with `read_only_key`.
    let draft_input = json!({
        "entry_date": "2026-01-15",
        "memo": "Should be blocked",
        "lines": [
            { "account_id": exp_id, "side": "debit", "amount": 5000 },
            { "account_id": cash_id, "side": "credit", "amount": 5000 }
        ]
    });
    let proposal_input = json!({
        "kind": "journal_entry",
        "rationale": "Read-only key must not be able to create proposals.",
        "payload": draft_input,
    });

    for (cmd, input) in [
        ("journal.create", draft_input.clone()),
        ("proposal.create", proposal_input.clone()),
    ] {
        let (s, body) = rest_with_key(&app, &raw_key, c, cmd, input.clone(), false).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "read_only_key");

        let (s, body) = rest_with_key(&app, &raw_key, c, cmd, input, true).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "read_only_key");
    }

    let (s, mcp_err_res) = mcp_call(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "proposal_create", "arguments": proposal_input }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(parse_mcp_tool_error(&mcp_err_res)["code"], "read_only_key");

    // No mutation decisions were recorded for read_only_key refusals.
    let mut tx = app.store.begin(c).await.unwrap();
    assert!(mutation_decisions::list(&mut tx, None, 50).await.unwrap().is_empty());
    tx.rollback().await.unwrap();

    // Flipping read_only -> false immediately enables writes and shows them in MCP tools/list.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.update",
            json!({ "key_id": key_id, "read_only": false }),
        )
        .await,
    );

    let (_, rw_tools_res) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    )
    .await;
    let rw_names: Vec<&str> = rw_tools_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(rw_names.contains(&"propose_journal_entry"));
    assert!(rw_names.contains(&"propose_reversal"));
    assert!(rw_names.contains(&"propose_closing_entry"));
    assert!(rw_names.contains(&"journal_create"));

    let (s, created_prop) = rest_with_key(&app, &raw_key, c, "proposal.create", proposal_input, false).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(created_prop["proposal"]["proposed_by"], key_id.to_string());
}

#[tokio::test]
async fn agent_keys_never_reach_person_only_commands() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let (cash_id, exp_id) = create_two_accounts(&app, &owner, c).await;

    // Full-scope non-read-only agent key.
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "agent_key.create",
            json!({ "name": "Full Bot", "scopes": ["read", "prepare", "post"] }),
        )
        .await,
    );
    let raw_key = created["raw_key"].as_str().unwrap().to_owned();
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    // Create a pending proposal and a draft entry so IDs are real.
    let (_, prop_res) = rest_with_key(
        &app,
        &raw_key,
        c,
        "proposal.create",
        json!({
            "kind": "journal_entry",
            "rationale": "Draft accrual awaiting human sign-off.",
            "payload": {
                "entry_date": "2026-01-15",
                "lines": [
                    { "account_id": exp_id, "side": "debit", "amount": 1000 },
                    { "account_id": cash_id, "side": "credit", "amount": 1000 }
                ]
            }
        }),
        false,
    )
    .await;
    let proposal_id = prop_res["proposal"]["id"].as_str().unwrap().to_owned();

    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let period_id = periods["periods"][0]["id"].as_str().unwrap().to_owned();

    let person_only_cases: Vec<(&str, Value)> = vec![
        ("proposal.approve", json!({ "id": proposal_id })),
        ("proposal.reject", json!({ "id": proposal_id })),
        ("period.close", json!({ "id": period_id })),
        ("period.reopen", json!({ "id": period_id, "reason": "agent attempt" })),
        (
            "opening_balance.save",
            json!({ "ledger_start_date": "2026-01-01", "lines": [] }),
        ),
        ("journal.post", json!({ "id": Uuid::new_v4() })),
        (
            "journal.reverse",
            json!({ "id": Uuid::new_v4(), "reversal_date": "2026-01-20" }),
        ),
        ("company.rename", json!({ "name": "Hijacked" })),
        ("settings.update", json!({ "ai_enabled": false })),
        ("agents.pause", empty()),
        ("agents.resume", empty()),
        ("grant.set", json!({ "person_id": person_id(&owner), "role": "viewer" })),
        ("agent_key.create", json!({ "name": "Clone", "scopes": ["read"] })),
        ("agent_key.update", json!({ "key_id": key_id, "name": "Renamed" })),
        ("agent_key.pause", json!({ "key_id": key_id })),
        ("agent_key.resume", json!({ "key_id": key_id })),
        ("agent_key.revoke", json!({ "key_id": key_id })),
    ];

    // None of them appear in MCP tools/list.
    let (_, tools_res) = mcp_call(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool_names: Vec<&str> = tools_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();

    for (cmd, input) in &person_only_cases {
        let mcp_name = cmd.replace('.', "_");
        assert!(
            !tool_names.contains(&mcp_name.as_str()),
            "person_only command {cmd} must never appear in MCP tools/list"
        );

        let (s, body) = rest_with_key(&app, &raw_key, c, cmd, input.clone(), false).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{cmd} must be 403 via REST");
        assert_eq!(body["error"]["code"], "person_only", "{cmd} must fail as person_only");

        let (s, mcp_res) = mcp_call(
            &app,
            &raw_key,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": mcp_name, "arguments": input }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            parse_mcp_tool_error(&mcp_res)["code"],
            "person_only",
            "{cmd} must fail as person_only via MCP"
        );
    }

    // Revoking a key that already has proposal history preserves its audit identity.
    TestApp::ok(
        app.run(&owner, c, "agent_key.revoke", json!({ "key_id": key_id }))
            .await,
    );
    let prop_after = TestApp::ok(app.run(&owner, c, "proposal.get", json!({ "id": proposal_id })).await);
    assert_eq!(prop_after["proposal"]["proposed_by"], key_id.to_string());
    assert_eq!(prop_after["proposal"]["proposed_by_name"], "Full Bot");
}
