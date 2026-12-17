mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::agent_session::{
    DEFAULT_LIST_LIMIT, EXTERNAL_SESSION_ID_MAX, INDEX_LINE_MAX, MAX_DECISIONS, MAX_LIST_LIMIT, MAX_OPEN_ITEMS,
    SUMMARY_MAX,
};
use visibooks_domain::permissions::{Permission, Role};

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn rest_with_key(app: &TestApp, key: &str, company_id: Uuid, name: &str, input: Value) -> (StatusCode, Value) {
    let req = Request::post(format!("/api/companies/{company_id}/commands/{name}"))
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": input }).to_string()))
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

/// Ports Rails `spec/requests/api/books/agent_sessions_spec.rb`:
/// opens a session, checkpoints it with all fields and `ended: true`, verifies
/// `index_line` and serialized fields, and lists sessions newest first.
#[tokio::test]
async fn opens_session_checkpoints_and_lists_newest_first() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice Owner").await;
    let company = app.company(&alice).await;

    let opened = TestApp::ok(
        app.run(
            &alice,
            company,
            "agent_session.open",
            json!({
                "agent": "claude",
                "client": "desktop",
                "external_session_id": "sess-1"
            }),
        )
        .await,
    );
    let session_id = opened["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(opened["session"]["agent"], "claude");
    assert_eq!(opened["session"]["client"], "desktop");
    assert_eq!(opened["session"]["status"], "open");
    assert_eq!(opened["session"]["external_session_id"], "sess-1");
    assert_eq!(opened["session"]["user"], "Alice Owner");
    assert!(opened["session"]["ended_at"].is_null());
    assert_eq!(opened["session"]["index_line"], "");
    assert_eq!(opened["session"]["decisions"], json!([]));
    assert_eq!(opened["session"]["open_items"], json!([]));
    assert_eq!(opened["session"]["change_summary"], json!({}));
    assert_eq!(opened["session"]["turns"], 0);
    assert_eq!(opened["session"]["tool_calls"], 0);

    // Advance clock before ending so ended_at > started_at.
    let end_time = app.now() + Duration::minutes(15);
    app.set_now(end_time);

    let checkpointed = TestApp::ok(
        app.run(
            &alice,
            company,
            "agent_session.checkpoint",
            json!({
                "id": session_id,
                "summary": "Categorized 12 Acme Office rows to Supplies. Two Beacon Supply rows still need a receipt.",
                "decisions": ["Acme Office orders for Warehouse B belong to Supplies"],
                "open_items": ["Beacon Supply rows: check receipt"],
                "change_summary": { "categorized": 12 },
                "turns": 3,
                "tool_calls": 9,
                "ended": true
            }),
        )
        .await,
    );
    let session = &checkpointed["session"];
    assert_eq!(session["status"], "ended");
    assert_eq!(session["ended_at"], json!(end_time));
    assert_eq!(session["index_line"], "Categorized 12 Acme Office rows to Supplies.");
    assert_eq!(
        session["decisions"],
        json!(["Acme Office orders for Warehouse B belong to Supplies"])
    );
    assert_eq!(session["open_items"], json!(["Beacon Supply rows: check receipt"]));
    assert_eq!(session["change_summary"], json!({ "categorized": 12 }));
    assert_eq!(session["turns"], 3);
    assert_eq!(session["tool_calls"], 9);

    // Create an older session (started 2 days earlier) and verify list order is newest first.
    let two_days_ago = app.now() - Duration::days(2);
    let older = TestApp::ok(
        app.run(
            &alice,
            company,
            "agent_session.open",
            json!({
                "agent": "codex",
                "started_at": two_days_ago.to_rfc3339()
            }),
        )
        .await,
    );
    let older_id = older["session"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &alice,
            company,
            "agent_session.checkpoint",
            json!({ "id": older_id, "summary": "Old", "ended": true }),
        )
        .await,
    );

    let listed = TestApp::ok(app.run(&alice, company, "agent_session.list", empty()).await);
    let ids: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![session_id.as_str(), older_id.as_str()]);

    let fetched = TestApp::ok(
        app.run(&alice, company, "agent_session.get", json!({ "id": session_id }))
            .await,
    );
    assert_eq!(fetched["session"]["id"], session_id);
    assert_eq!(fetched["session"]["status"], "ended");
}

/// Ports Rails `spec/requests/api/books/agent_sessions_spec.rb`:
/// rejects unknown agent and isolates sessions per company via RLS.
#[tokio::test]
async fn rejects_unknown_agent_and_scopes_sessions_to_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let alice = app.person("Alice Owner").await;
    let company_a = app.company(&alice).await;
    let company_b = app.company(&alice).await;

    assert_eq!(
        code(
            app.run(&alice, company_a, "agent_session.open", json!({ "agent": "skynet" }))
                .await
        ),
        "invalid_agent"
    );

    let foreign = TestApp::ok(
        app.run(&alice, company_b, "agent_session.open", json!({ "agent": "claude" }))
            .await,
    );
    let foreign_id = foreign["session"]["id"].as_str().unwrap().to_owned();

    // Company A cannot get, checkpoint, or list Company B's session.
    assert_eq!(
        code(
            app.run(&alice, company_a, "agent_session.get", json!({ "id": foreign_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                company_a,
                "agent_session.checkpoint",
                json!({ "id": foreign_id, "summary": "Cross-tenant attempt" })
            )
            .await
        ),
        "not_found"
    );
    let list_a = TestApp::ok(app.run(&alice, company_a, "agent_session.list", empty()).await);
    assert!(list_a["sessions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn defaults_on_open_and_all_agents_and_clients_supported() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    // Omitting all fields defaults agent=other, client=desktop, started_at=now.
    let default_open = TestApp::ok(app.run(&owner, company, "agent_session.open", empty()).await);
    assert_eq!(default_open["session"]["agent"], "other");
    assert_eq!(default_open["session"]["client"], "desktop");
    assert_eq!(default_open["session"]["status"], "open");
    assert_eq!(default_open["session"]["started_at"], json!(app.now()));
    assert!(default_open["session"]["external_session_id"].is_null());

    // Blank strings also fall back to defaults and null external_session_id.
    let blank_open = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.open",
            json!({
                "agent": "  ",
                "client": "",
                "external_session_id": "   ",
                "started_at": ""
            }),
        )
        .await,
    );
    assert_eq!(blank_open["session"]["agent"], "other");
    assert_eq!(blank_open["session"]["client"], "desktop");
    assert!(blank_open["session"]["external_session_id"].is_null());

    // All 6 agents and all 3 clients are accepted.
    for agent in ["claude", "codex", "gemini", "grok", "connector", "other"] {
        for client in ["desktop", "web", "connector"] {
            let res = TestApp::ok(
                app.run(
                    &owner,
                    company,
                    "agent_session.open",
                    json!({ "agent": agent, "client": client }),
                )
                .await,
            );
            assert_eq!(res["session"]["agent"], agent);
            assert_eq!(res["session"]["client"], client);
        }
    }

    // Invalid client and malformed started_at are rejected.
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.open", json!({ "client": "mobile" }))
                .await
        ),
        "invalid_client"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "agent_session.open",
                json!({ "started_at": "not-a-timestamp" })
            )
            .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn enforces_bookkeeper_role_and_agent_permissions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let bookkeeper = app.person("Bookkeeper").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let company = app.company(&owner).await;
    app.grant(company, &bookkeeper, Role::Accountant).await;
    app.grant(company, &viewer, Role::Viewer).await;

    // Bookkeeper (Accountant) can open, checkpoint, list, and get.
    let bk_open = TestApp::ok(
        app.run(&bookkeeper, company, "agent_session.open", json!({ "agent": "gemini" }))
            .await,
    );
    let sid = bk_open["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(bk_open["session"]["user"], "Bookkeeper");

    TestApp::ok(
        app.run(
            &bookkeeper,
            company,
            "agent_session.checkpoint",
            json!({ "id": sid, "summary": "Reviewed expenses." }),
        )
        .await,
    );

    // Viewer can list and get, but cannot open or checkpoint.
    let listed = TestApp::ok(app.run(&viewer, company, "agent_session.list", empty()).await);
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    TestApp::ok(
        app.run(&viewer, company, "agent_session.get", json!({ "id": sid }))
            .await,
    );
    assert_eq!(
        code(app.run(&viewer, company, "agent_session.open", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                company,
                "agent_session.checkpoint",
                json!({ "id": sid, "summary": "Nope" })
            )
            .await
        ),
        "forbidden"
    );

    // Stranger gets not_found.
    assert_eq!(
        code(app.run(&stranger, company, "agent_session.list", empty()).await),
        "not_found"
    );

    // Agent with Read + Prepare can open, checkpoint, list, and get (person_id/user are null).
    let (prep_agent, prep_key) = app
        .agent(company, &owner, &[Permission::Read, Permission::Prepare])
        .await;
    let agent_open = TestApp::ok(
        app.run(
            &prep_agent,
            company,
            "agent_session.open",
            json!({ "agent": "connector", "client": "connector" }),
        )
        .await,
    );
    let agent_sid = agent_open["session"]["id"].as_str().unwrap().to_owned();
    assert!(agent_open["session"]["person_id"].is_null());
    assert!(agent_open["session"]["user"].is_null());
    TestApp::ok(
        app.run(
            &prep_agent,
            company,
            "agent_session.checkpoint",
            json!({ "id": agent_sid, "turns": 2, "tool_calls": 4, "ended": true }),
        )
        .await,
    );

    // Read-only scope agent can read, cannot write.
    let (ro_scope_agent, _) = app.agent(company, &owner, &[Permission::Read]).await;
    TestApp::ok(app.run(&ro_scope_agent, company, "agent_session.list", empty()).await);
    assert_eq!(
        code(app.run(&ro_scope_agent, company, "agent_session.open", empty()).await),
        "mutation_not_authorized"
    );

    // Read-only flag key can read, refused with read_only_key on write.
    let ro_key = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_key.create",
            json!({ "name": "RO Key", "scopes": ["read", "prepare"], "read_only": true }),
        )
        .await,
    );
    let ro_raw = ro_key["raw_key"].as_str().unwrap();
    let (status, body) = rest_with_key(&app, ro_raw, company, "agent_session.open", empty()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "read_only_key");

    // REST and MCP endpoints both work with the same limits for a prepare agent key.
    let (rest_status, rest_body) = rest_with_key(
        &app,
        &prep_key,
        company,
        "agent_session.open",
        json!({ "agent": "codex", "client": "web" }),
    )
    .await;
    assert_eq!(rest_status, StatusCode::OK);
    let rest_sid = rest_body["session"]["id"].as_str().unwrap().to_owned();

    let (mcp_status, mcp_body) = mcp_call(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "agent_session_checkpoint",
                "arguments": {
                    "id": rest_sid,
                    "summary": "x".repeat(SUMMARY_MAX + 1)
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_status, StatusCode::OK);
    assert_eq!(mcp_body["result"]["isError"], true);
    let err_json: Value = serde_json::from_str(mcp_body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err_json["code"], "summary_too_long");
}

#[tokio::test]
async fn enforces_all_limits_uniformly_across_clients() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    for client in ["desktop", "web", "connector"] {
        let opened = TestApp::ok(
            app.run(&owner, company, "agent_session.open", json!({ "client": client }))
                .await,
        );
        let sid = opened["session"]["id"].as_str().unwrap().to_owned();

        // Exact limits succeed.
        let max_summary = "a".repeat(SUMMARY_MAX);
        let max_decisions: Vec<String> = (0..MAX_DECISIONS).map(|i| format!("d{i}")).collect();
        let max_open: Vec<String> = (0..MAX_OPEN_ITEMS).map(|i| format!("o{i}")).collect();
        let max_ext = "e".repeat(EXTERNAL_SESSION_ID_MAX);

        let ok = TestApp::ok(
            app.run(
                &owner,
                company,
                "agent_session.checkpoint",
                json!({
                    "id": sid,
                    "summary": max_summary,
                    "decisions": max_decisions,
                    "open_items": max_open,
                    "change_summary": { "posted": 0 },
                    "turns": 0,
                    "tool_calls": 0,
                    "external_session_id": max_ext
                }),
            )
            .await,
        );
        assert_eq!(
            ok["session"]["index_line"].as_str().unwrap().chars().count(),
            INDEX_LINE_MAX
        );
        assert_eq!(ok["session"]["decisions"].as_array().unwrap().len(), MAX_DECISIONS);
        assert_eq!(ok["session"]["open_items"].as_array().unwrap().len(), MAX_OPEN_ITEMS);

        // Over-limit values are refused for every client.
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "summary": "a".repeat(SUMMARY_MAX + 1) })
                )
                .await
            ),
            "summary_too_long"
        );
        let over_decisions: Vec<String> = (0..=MAX_DECISIONS).map(|i| format!("d{i}")).collect();
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "decisions": over_decisions })
                )
                .await
            ),
            "too_many_decisions"
        );
        let over_open: Vec<String> = (0..=MAX_OPEN_ITEMS).map(|i| format!("o{i}")).collect();
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "open_items": over_open })
                )
                .await
            ),
            "too_many_open_items"
        );
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "change_summary": [1, 2, 3] })
                )
                .await
            ),
            "invalid_change_summary"
        );
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "turns": -1 })
                )
                .await
            ),
            "invalid_turns"
        );
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "tool_calls": -1 })
                )
                .await
            ),
            "invalid_tool_calls"
        );
        assert_eq!(
            code(
                app.run(
                    &owner,
                    company,
                    "agent_session.checkpoint",
                    json!({ "id": sid, "external_session_id": "e".repeat(EXTERNAL_SESSION_ID_MAX + 1) })
                )
                .await
            ),
            "external_session_id_too_long"
        );
    }

    // Unknown field is rejected.
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.open", json!({ "bogus": 1 }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn checkpoint_partial_updates_ended_behavior_preview_and_no_change() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    // Preview open does not persist or append events.
    let previewed = TestApp::ok(
        app.preview(&owner, company, "agent_session.open", json!({ "agent": "grok" }))
            .await,
    );
    assert_eq!(previewed["preview"], true);
    let listed = TestApp::ok(app.run(&owner, company, "agent_session.list", empty()).await);
    assert!(listed["sessions"].as_array().unwrap().is_empty());

    // Open and checkpoint partially.
    let opened = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.open",
            json!({ "agent": "claude", "external_session_id": "ext-1" }),
        )
        .await,
    );
    let sid = opened["session"]["id"].as_str().unwrap().to_owned();

    // No-op checkpoint with no fields changed returns no_change.
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.checkpoint", json!({ "id": sid }))
                .await
        ),
        "no_change"
    );

    // First checkpoint sets summary and turns; untouched fields stay intact.
    let cp1 = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.checkpoint",
            json!({ "id": sid, "summary": "Turn 1 complete.", "turns": 1 }),
        )
        .await,
    );
    assert_eq!(cp1["session"]["external_session_id"], "ext-1");
    assert_eq!(cp1["session"]["status"], "open");
    assert_eq!(cp1["session"]["turns"], 1);
    assert!(cp1["event_ids"].as_array().unwrap().len() == 1);

    // Sending identical values again is refused with no_change.
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "agent_session.checkpoint",
                json!({ "id": sid, "summary": "Turn 1 complete.", "turns": 1 })
            )
            .await
        ),
        "no_change"
    );

    // Clearing optional fields via null works.
    let cleared = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.checkpoint",
            json!({ "id": sid, "external_session_id": null, "summary": null }),
        )
        .await,
    );
    assert!(cleared["session"]["external_session_id"].is_null());
    assert!(cleared["session"]["summary"].is_null());
    assert_eq!(cleared["session"]["index_line"], "");

    // End the session and stamp ended_at.
    let ended_at = app.now() + Duration::minutes(10);
    app.set_now(ended_at);
    let ended = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.checkpoint",
            json!({ "id": sid, "summary": "Finished closing prep.", "ended": true }),
        )
        .await,
    );
    assert_eq!(ended["session"]["status"], "ended");
    assert_eq!(ended["session"]["ended_at"], json!(ended_at));

    // Per Rails controller, further checkpoints on an ended session update fields
    // while preserving the original ended_at; re-ending with no field changes is no_change.
    app.set_now(ended_at + Duration::minutes(5));
    assert_eq!(
        code(
            app.run(
                &owner,
                company,
                "agent_session.checkpoint",
                json!({ "id": sid, "ended": true })
            )
            .await
        ),
        "no_change"
    );

    let post_end = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.checkpoint",
            json!({ "id": sid, "summary": "Final summary appended after end." }),
        )
        .await,
    );
    assert_eq!(post_end["session"]["status"], "ended");
    assert_eq!(post_end["session"]["ended_at"], json!(ended_at));
    assert_eq!(post_end["session"]["summary"], "Final summary appended after end.");

    // Verify events emitted in order.
    let events = TestApp::ok(app.run(&owner, company, "event.list", empty()).await);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"agent_session.opened"));
    assert!(kinds.contains(&"agent_session.checkpointed"));
    assert!(kinds.contains(&"agent_session.ended"));
}

#[tokio::test]
async fn list_filters_since_agent_and_enforces_default_30_max_200() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    let base = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    // Create 35 sessions across different timestamps and agents.
    for i in 0..35i64 {
        let agent = if i % 2 == 0 { "claude" } else { "codex" };
        let started_at = base + Duration::hours(i);
        TestApp::ok(
            app.run(
                &owner,
                company,
                "agent_session.open",
                json!({
                    "agent": agent,
                    "started_at": started_at.to_rfc3339()
                }),
            )
            .await,
        );
    }

    // Default limit is 30, newest first.
    let default_list = TestApp::ok(app.run(&owner, company, "agent_session.list", empty()).await);
    let rows = default_list["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), DEFAULT_LIST_LIMIT as usize);
    assert_eq!(rows[0]["started_at"], json!(base + Duration::hours(34)));
    assert_eq!(rows[29]["started_at"], json!(base + Duration::hours(5)));

    // Explicit limit up to 200 returns all 35.
    let all_list = TestApp::ok(
        app.run(&owner, company, "agent_session.list", json!({ "limit": 100 }))
            .await,
    );
    assert_eq!(all_list["sessions"].as_array().unwrap().len(), 35);

    // Filter by agent.
    let codex_list = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.list",
            json!({ "agent": "codex", "limit": 50 }),
        )
        .await,
    );
    let codex_rows = codex_list["sessions"].as_array().unwrap();
    assert_eq!(codex_rows.len(), 17);
    assert!(codex_rows.iter().all(|s| s["agent"] == "codex"));

    // Filter by since (inclusive: started_at >= since).
    let since_ts = base + Duration::hours(30);
    let since_list = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.list",
            json!({ "since": since_ts.to_rfc3339() }),
        )
        .await,
    );
    assert_eq!(since_list["sessions"].as_array().unwrap().len(), 5);

    // Filter by since (YYYY-MM-DD date form) + agent combined.
    let date_list = TestApp::ok(
        app.run(
            &owner,
            company,
            "agent_session.list",
            json!({ "since": "2026-03-02", "agent": "claude" }),
        )
        .await,
    );
    // Hours 24, 26, 28, 30, 32, 34 -> 6 claude sessions on 2026-03-02.
    assert_eq!(date_list["sessions"].as_array().unwrap().len(), 6);

    // Limit > 200 is clamped to 200 (verify with 205 rows in a fresh company).
    let company2 = app.company(&owner).await;
    for i in 0..205i64 {
        let started_at = base + Duration::minutes(i);
        TestApp::ok(
            app.run(
                &owner,
                company2,
                "agent_session.open",
                json!({ "started_at": started_at.to_rfc3339() }),
            )
            .await,
        );
    }
    let clamped = TestApp::ok(
        app.run(&owner, company2, "agent_session.list", json!({ "limit": 500 }))
            .await,
    );
    assert_eq!(clamped["sessions"].as_array().unwrap().len(), MAX_LIST_LIMIT as usize);

    // Invalid limit, agent, and since are rejected.
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.list", json!({ "limit": 0 }))
                .await
        ),
        "invalid_limit"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.list", json!({ "agent": "skynet" }))
                .await
        ),
        "invalid_agent"
    );
    assert_eq!(
        code(
            app.run(&owner, company, "agent_session.list", json!({ "since": "bogus" }))
                .await
        ),
        "invalid_input"
    );
}
