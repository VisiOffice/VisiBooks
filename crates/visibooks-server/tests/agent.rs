mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::commands::{CommandSpec, NO_INPUT, RiskTier};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::mutation_decisions;

const SYNTHETIC_CONFIRMED_AGENT_SPEC: CommandSpec = CommandSpec {
    name: "test_agent.confirmed_op",
    summary: "Synthetic confirmed agent command to verify pause refusal across all risk tiers.",
    tier: RiskTier::Confirmed,
    person_only: false,
    permission: Permission::Prepare,
    input_schema: NO_INPUT,
};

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
                "number": "1010",
                "name": "Checking",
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
                "number": "5010",
                "name": "Repairs",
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

/// Ports Rails `settings_spec.rb` (pauses and resumes every agent with an audit trail)
/// and `portfolio_key_spec.rb` (rejects agent requests while the entity emergency stop
/// is active), plus verifies every agent command across Read/Routine/Confirmed, preview
/// and commit, read-only keys, missing scopes, REST, and MCP `tools/call`.
#[tokio::test]
async fn company_wide_pause_refuses_every_agent_command_on_rest_and_mcp_and_logs_person() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let admin = app.person("Bob Admin").await;
    let accountant = app.person("Carol Accountant").await;
    let viewer = app.person("Dave Viewer").await;
    let owner_id = person_id(&owner);
    let accountant_id = person_id(&accountant);

    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.open_books(&owner, company_a, "2026-01-01").await;
    app.open_books(&owner, company_b, "2026-01-01").await;
    app.grant(company_a, &admin, Role::Admin).await;
    app.grant(company_a, &accountant, Role::Accountant).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    let (cash_a, exp_a) = create_two_accounts(&app, &owner, company_a).await;

    // Create three distinct agent keys on company A (full, read-only, prepare-only)
    // and one agent key on company B.
    let full_created = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "agent_key.create",
            json!({ "name": "Full Bot", "scopes": ["read", "prepare", "post"] }),
        )
        .await,
    );
    let full_key = full_created["raw_key"].as_str().unwrap().to_owned();
    let full_key_id: Uuid = full_created["agent_key"]["id"].as_str().unwrap().parse().unwrap();
    let full_actor = Actor::Agent {
        key_id: full_key_id,
        company_id: company_a,
        scopes: vec![Permission::Read, Permission::Prepare, Permission::Post],
        read_only: false,
    };

    let ro_created = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "agent_key.create",
            json!({ "name": "ReadOnly Bot", "scopes": ["read", "prepare"], "read_only": true }),
        )
        .await,
    );
    let ro_key = ro_created["raw_key"].as_str().unwrap().to_owned();

    let prep_created = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "agent_key.create",
            json!({ "name": "PrepareOnly Bot", "scopes": ["prepare"] }),
        )
        .await,
    );
    let prep_key = prep_created["raw_key"].as_str().unwrap().to_owned();

    let (_, other_key) = app
        .agent(company_b, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    let draft_input = json!({
        "entry_date": "2026-01-15",
        "memo": "Agent draft",
        "lines": [
            { "account_id": exp_a, "side": "debit", "amount": 2500 },
            { "account_id": cash_a, "side": "credit", "amount": 2500 }
        ]
    });
    let proposal_input = json!({
        "kind": "journal_entry",
        "rationale": "Draft accrual for repairs invoice.",
        "payload": draft_input,
    });

    // Before pause, agent reads succeed over REST and MCP.
    let (s, _) = rest_with_key(&app, &full_key, company_a, "report.snapshot", empty(), false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, snap_mcp) = mcp_call(
        &app,
        &full_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "report_snapshot", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(snap_mcp["result"]["isError"].is_null());

    // Accountant pulls the company-wide emergency stop.
    let pause_time = Utc.with_ymd_and_hms(2026, 2, 10, 14, 15, 0).unwrap();
    app.set_now(pause_time);
    let paused = TestApp::ok(app.run(&accountant, company_a, "agents.pause", empty()).await);
    assert_eq!(paused["settings"]["agents_paused"], true);
    assert_eq!(paused["settings"]["agents_paused_by"], accountant_id.to_string());
    assert_eq!(paused["settings"]["agents_paused_by_name"], "Carol Accountant");
    assert_eq!(
        paused["settings"]["agents_paused_at"],
        serde_json::to_value(pause_time).unwrap()
    );

    let events_while_paused_before = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    // Every agent command on company A (Read, Routine commit & preview, person-only)
    // is refused with one distinct code `agents_paused` via REST.
    for (key, cmd, input, preview) in [
        (&full_key, "report.snapshot", empty(), false),
        (&full_key, "company.get", empty(), false),
        (&full_key, "settings.get", empty(), false),
        (&full_key, "account.list", empty(), false),
        (&full_key, "event.list", empty(), false),
        (&full_key, "agent.activity", empty(), false),
        (&full_key, "journal.create", draft_input.clone(), false),
        (&full_key, "journal.create", draft_input.clone(), true),
        (&full_key, "proposal.create", proposal_input.clone(), false),
        (&full_key, "proposal.create", proposal_input.clone(), true),
        (&full_key, "agents.resume", empty(), false),
        (&full_key, "settings.update", json!({ "ai_enabled": true }), false),
        (&ro_key, "report.snapshot", empty(), false),
        (&ro_key, "journal.create", draft_input.clone(), false),
        (&prep_key, "report.snapshot", empty(), false),
        (&prep_key, "proposal.create", proposal_input.clone(), false),
    ] {
        let (status, body) = rest_with_key(&app, key, company_a, cmd, input, preview).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for paused REST {cmd} (preview={preview})"
        );
        assert_eq!(
            body["error"]["code"], "agents_paused",
            "expected agents_paused for REST {cmd} (preview={preview}), got {body}"
        );
    }

    // Confirmed agent commands (both preview and commit) are also refused with `agents_paused`.
    for mode in [Mode::Preview, Mode::Commit { confirm_token: None }] {
        let err = commands::run_spec(
            &app.state,
            &full_actor,
            company_a,
            &SYNTHETIC_CONFIRMED_AGENT_SPEC,
            empty(),
            mode,
            |_cx, _input| Box::pin(async { Err(CommandError::Unknown("must_not_run".into())) }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "agents_paused");
    }

    // MCP `tools/call` refuses Read, Write (commit & preview), and person-only tools with `agents_paused`.
    for (key, tool, args) in [
        (&full_key, "report_snapshot", empty()),
        (&full_key, "company_get", empty()),
        (&full_key, "agent_activity", empty()),
        (&full_key, "journal_create", draft_input.clone()),
        (
            &full_key,
            "proposal_create",
            json!({
                "kind": "journal_entry",
                "rationale": "Preview while paused should still be blocked.",
                "payload": draft_input,
                "preview": true
            }),
        ),
        (&full_key, "agents_resume", empty()),
        (&ro_key, "report_snapshot", empty()),
    ] {
        let (status, mcp_res) = mcp_call(
            &app,
            key,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "MCP transport stays 200 for {tool}");
        let err = parse_mcp_tool_error(&mcp_res);
        assert_eq!(
            err["code"], "agents_paused",
            "expected agents_paused for MCP {tool}, got {err}"
        );
    }

    // Zero events and zero mutation decisions were recorded for the refused agent calls.
    let events_while_paused_after = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_while_paused_after, events_while_paused_before);
    let mut tx = app.store.begin(company_a).await.unwrap();
    assert!(mutation_decisions::list(&mut tx, None, 50).await.unwrap().is_empty());
    tx.rollback().await.unwrap();

    // People on company A (including Viewer) are unaffected while agents are paused.
    for person in [&owner, &admin, &accountant, &viewer] {
        TestApp::ok(app.run(person, company_a, "report.snapshot", empty()).await);
        TestApp::ok(app.run(person, company_a, "agent.activity", empty()).await);
    }

    // Agents on company B are unaffected by company A's pause.
    let (s, _) = rest_with_key(&app, &other_key, company_b, "report.snapshot", empty(), false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, other_mcp) = mcp_call(
        &app,
        &other_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "report_snapshot", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(other_mcp["result"]["isError"].is_null());

    // Owner resumes agents on company A.
    let resume_time = pause_time + Duration::minutes(30);
    app.set_now(resume_time);
    let resumed = TestApp::ok(app.run(&owner, company_a, "agents.resume", empty()).await);
    assert_eq!(resumed["settings"]["agents_paused"], false);
    assert!(resumed["settings"]["agents_paused_by"].is_null());
    assert!(resumed["settings"]["agents_paused_by_name"].is_null());
    assert!(resumed["settings"]["agents_paused_at"].is_null());

    // Both REST and MCP (Read and Write) succeed immediately after resume.
    let (s, _) = rest_with_key(&app, &full_key, company_a, "report.snapshot", empty(), false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = rest_with_key(
        &app,
        &full_key,
        company_a,
        "proposal.create",
        proposal_input.clone(),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, resumed_mcp) = mcp_call(
        &app,
        &full_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "report_snapshot", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(resumed_mcp["result"]["isError"].is_null());

    // Verify `agent.all_paused` and `agent.all_resumed` events carry the person actor and payloads.
    let all_events = TestApp::ok(app.run(&owner, company_a, "event.list", empty()).await);
    let evs = all_events["events"].as_array().unwrap();

    let pause_ev = evs
        .iter()
        .find(|e| e["kind"] == "agent.all_paused")
        .expect("agent.all_paused event");
    assert_eq!(pause_ev["actor_kind"], "person");
    assert_eq!(pause_ev["actor_id"], accountant_id.to_string());
    assert_eq!(pause_ev["actor_name"], "Carol Accountant");
    assert_eq!(pause_ev["command"], "agents.pause");
    assert_eq!(pause_ev["payload"]["paused"], true);
    assert_eq!(pause_ev["payload"]["paused_by"], accountant_id.to_string());

    let resume_ev = evs
        .iter()
        .find(|e| e["kind"] == "agent.all_resumed")
        .expect("agent.all_resumed event");
    assert_eq!(resume_ev["actor_kind"], "person");
    assert_eq!(resume_ev["actor_id"], owner_id.to_string());
    assert_eq!(resume_ev["actor_name"], "Alice Owner");
    assert_eq!(resume_ev["command"], "agents.resume");
    assert_eq!(resume_ev["payload"]["paused"], false);
    assert_eq!(resume_ev["payload"]["resumed_by"], owner_id.to_string());
}

/// Ports Rails `agent_p2_spec.rb` (activity) and verifies the rebuild's actor-based
/// filtering rule (no event-type prefix matching), key id + name resolution (including
/// revoked keys), `mutation_decision_id`, `since`, `agent_key_id`, pagination, limits,
/// permissions, RLS, REST, and MCP.
#[tokio::test]
async fn agent_activity_filters_by_agent_actor_not_prefix_with_key_and_decision_ids() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let viewer = app.person("Dave Viewer").await;
    let stranger = app.person("Stranger").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    app.open_books(&owner, c2, "2026-01-01").await;
    app.grant(c1, &viewer, Role::Viewer).await;
    let (cash_1, exp_1) = create_two_accounts(&app, &owner, c1).await;

    let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 10, 0, 0).unwrap();
    app.set_now(t0);

    // Create two named agent keys on c1 and one on c2.
    let bot_a_created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "agent_key.create",
            json!({ "name": "Bookkeeper Bot", "scopes": ["read", "prepare"] }),
        )
        .await,
    );
    let bot_a_id: Uuid = bot_a_created["agent_key"]["id"].as_str().unwrap().parse().unwrap();
    let bot_a_key = bot_a_created["raw_key"].as_str().unwrap().to_owned();

    let bot_b_created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "agent_key.create",
            json!({ "name": "Review Bot", "scopes": ["read", "prepare"] }),
        )
        .await,
    );
    let bot_b_id: Uuid = bot_b_created["agent_key"]["id"].as_str().unwrap().parse().unwrap();
    let bot_b_key = bot_b_created["raw_key"].as_str().unwrap().to_owned();

    let (prep_only_agent, _) = app.agent(c1, &owner, &[Permission::Prepare]).await;
    let (other_company_agent, _) = app.agent(c2, &owner, &[Permission::Read]).await;

    // 1. Person-triggered events whose kind starts with `agent.` or `agent_key.` MUST NOT
    //    appear in `agent.activity` (no prefix matching).
    app.set_now(t0 + Duration::minutes(10));
    TestApp::ok(app.run(&owner, c1, "agents.pause", empty()).await);
    TestApp::ok(app.run(&owner, c1, "agents.resume", empty()).await);
    TestApp::ok(
        app.run(&owner, c1, "agent_key.pause", json!({ "key_id": bot_b_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, c1, "agent_key.resume", json!({ "key_id": bot_b_id }))
            .await,
    );

    // System event whose kind starts with `agent.` MUST NOT appear in `agent.activity`.
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        events::append(
            &mut tx,
            NewEvent {
                company_id: c1,
                kind: "agent.system_synthetic",
                entity_id: None,
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({ "from": "system" }),
                at: t0 + Duration::minutes(15),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Before any agent has acted, `agent.activity` is empty even though `event.list` has
    // `agent.all_paused`, `agent.all_resumed`, `agent_key.*`, and `agent.system_synthetic`.
    let empty_activity = TestApp::ok(app.run(&owner, c1, "agent.activity", empty()).await);
    assert_eq!(empty_activity["events"].as_array().unwrap().len(), 0);
    assert_eq!(empty_activity["has_more"], false);
    assert!(empty_activity["next_before"].is_null());

    // 2. Bot A creates a proposal (kind = "proposal.created", does NOT start with "agent.",
    //    carries a real `mutation_decision_id`).
    let t1 = t0 + Duration::hours(1);
    app.set_now(t1);
    let (s, prop_res) = rest_with_key(
        &app,
        &bot_a_key,
        c1,
        "proposal.create",
        json!({
            "kind": "journal_entry",
            "rationale": "Receipt supports categorizing this transaction as repairs.",
            "payload": {
                "entry_date": "2026-01-15",
                "memo": "Repairs invoice",
                "lines": [
                    { "account_id": exp_1, "side": "debit", "amount": 1000 },
                    { "account_id": cash_1, "side": "credit", "amount": 1000 }
                ]
            }
        }),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let prop_decision_id = prop_res["mutation_decision_id"]
        .as_str()
        .expect("proposal.create records mutation_decision_id")
        .to_owned();
    let prop_id = prop_res["proposal"]["id"].as_str().unwrap().to_owned();

    // Person approves the proposal -> `proposal.approved` is a PERSON event, NOT agent activity.
    app.set_now(t0 + Duration::hours(2));
    TestApp::ok(app.run(&owner, c1, "proposal.approve", json!({ "id": prop_id })).await);

    // 3. Bot B creates a draft journal entry (kind = "journal.created", carries a decision id).
    let t2 = t0 + Duration::hours(3);
    app.set_now(t2);
    let (s, draft_res) = rest_with_key(
        &app,
        &bot_b_key,
        c1,
        "journal.create",
        json!({
            "entry_date": "2026-01-20",
            "memo": "Draft accrual from Review Bot",
            "lines": [
                { "account_id": exp_1, "side": "debit", "amount": 3500 },
                { "account_id": cash_1, "side": "credit", "amount": 3500 }
            ]
        }),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let draft_decision_id = draft_res["mutation_decision_id"]
        .as_str()
        .expect("journal.create records mutation_decision_id")
        .to_owned();

    // 4. Direct agent event without a mutation_decision_id (e.g. imported historical agent event).
    let t3 = t0 + Duration::hours(4);
    {
        let mut tx = app.store.begin(c1).await.unwrap();
        events::append(
            &mut tx,
            NewEvent {
                company_id: c1,
                kind: "custom.agent_note",
                entity_id: None,
                actor_kind: ActorKind::Agent,
                actor_id: Some(bot_a_id),
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({ "note": "without decision" }),
                at: t3,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Revoking Bot B later must NOT erase its name from historical agent activity.
    TestApp::ok(
        app.run(&owner, c1, "agent_key.revoke", json!({ "key_id": bot_b_id }))
            .await,
    );

    // Query full agent.activity: newest first, exactly the 3 agent-authored events.
    let res = TestApp::ok(app.run(&owner, c1, "agent.activity", empty()).await);
    let evs = res["events"].as_array().unwrap();
    assert_eq!(evs.len(), 3, "only actor_kind = agent events belong in agent.activity");
    assert_eq!(res["has_more"], false);
    assert!(res["next_before"].is_null());

    // Newest first (t3 -> t2 -> t1).
    let ids: Vec<i64> = evs.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]));

    // Item 0: custom.agent_note (no mutation_decision_id)
    assert_eq!(evs[0]["kind"], "custom.agent_note");
    assert_eq!(evs[0]["at"], serde_json::to_value(t3).unwrap());
    assert!(evs[0]["command"].is_null());
    assert_eq!(evs[0]["agent_key_id"], bot_a_id.to_string());
    assert_eq!(evs[0]["agent_key_name"], "Bookkeeper Bot");
    assert!(evs[0]["mutation_decision_id"].is_null());
    assert_eq!(evs[0]["payload"], json!({ "note": "without decision" }));

    // Item 1: journal_entry.created by now-revoked Review Bot
    assert_eq!(evs[1]["kind"], "journal.created");
    assert_eq!(evs[1]["at"], serde_json::to_value(t2).unwrap());
    assert_eq!(evs[1]["command"], "journal.create");
    assert_eq!(evs[1]["agent_key_id"], bot_b_id.to_string());
    assert_eq!(evs[1]["agent_key_name"], "Review Bot");
    assert_eq!(evs[1]["mutation_decision_id"], draft_decision_id);
    assert!(evs[1]["payload"].is_object());

    // Item 2: proposal.created by Bookkeeper Bot
    assert_eq!(evs[2]["kind"], "proposal.created");
    assert_eq!(evs[2]["at"], serde_json::to_value(t1).unwrap());
    assert_eq!(evs[2]["command"], "proposal.create");
    assert_eq!(evs[2]["agent_key_id"], bot_a_id.to_string());
    assert_eq!(evs[2]["agent_key_name"], "Bookkeeper Bot");
    assert_eq!(evs[2]["mutation_decision_id"], prop_decision_id);
    assert_eq!(evs[2]["entity_id"], prop_id);
    assert_eq!(evs[2]["payload"]["kind"], "journal_entry");

    // Filter by `agent_key_id`.
    let bot_a_only = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "agent_key_id": bot_a_id }))
            .await,
    );
    let bot_a_kinds: Vec<&str> = bot_a_only["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(bot_a_kinds, vec!["custom.agent_note", "proposal.created"]);

    let bot_b_only = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "agent_key_id": bot_b_id }))
            .await,
    );
    assert_eq!(bot_b_only["events"].as_array().unwrap().len(), 1);
    assert_eq!(bot_b_only["events"][0]["kind"], "journal.created");

    // Unknown agent_key_id returns empty list.
    let unknown_key = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "agent_key_id": Uuid::now_v7() }))
            .await,
    );
    assert!(unknown_key["events"].as_array().unwrap().is_empty());

    // Filter by `since` (RFC 3339 inclusive and plain YYYY-MM-DD date).
    let since_t2 = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "since": t2.to_rfc3339() }))
            .await,
    );
    let since_kinds: Vec<&str> = since_t2["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(since_kinds, vec!["custom.agent_note", "journal.created"]);

    let since_date = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "since": "2026-02-01" }))
            .await,
    );
    assert_eq!(since_date["events"].as_array().unwrap().len(), 3);

    let since_future = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "since": "2026-02-02" }))
            .await,
    );
    assert!(since_future["events"].as_array().unwrap().is_empty());

    // Combined filter: `since` + `agent_key_id`.
    let combined = TestApp::ok(
        app.run(
            &owner,
            c1,
            "agent.activity",
            json!({ "since": t2.to_rfc3339(), "agent_key_id": bot_a_id }),
        )
        .await,
    );
    assert_eq!(combined["events"].as_array().unwrap().len(), 1);
    assert_eq!(combined["events"][0]["kind"], "custom.agent_note");

    // Cursor pagination with `before` and `limit` = 2 across 3 items (2 + 1).
    let p1 = TestApp::ok(app.run(&owner, c1, "agent.activity", json!({ "limit": 2 })).await);
    assert_eq!(p1["events"].as_array().unwrap().len(), 2);
    assert_eq!(p1["has_more"], true);
    let cursor = p1["next_before"].as_i64().unwrap();
    assert_eq!(cursor, p1["events"][1]["id"].as_i64().unwrap());

    let p2 = TestApp::ok(
        app.run(&owner, c1, "agent.activity", json!({ "before": cursor, "limit": 2 }))
            .await,
    );
    assert_eq!(p2["events"].as_array().unwrap().len(), 1);
    assert_eq!(p2["has_more"], false);
    assert!(p2["next_before"].is_null());
    assert_eq!(p2["events"][0]["kind"], "proposal.created");

    // Validation errors.
    for bad in [
        json!({ "since": "not-a-timestamp" }),
        json!({ "since": "" }),
        json!({ "before": 0 }),
        json!({ "agent_key_id": "not-a-uuid" }),
        json!({ "unknown": true }),
    ] {
        assert_eq!(code(app.run(&owner, c1, "agent.activity", bad).await), "invalid_input");
    }

    // Permissions & RLS isolation.
    let viewer_res = TestApp::ok(app.run(&viewer, c1, "agent.activity", empty()).await);
    assert_eq!(viewer_res["events"].as_array().unwrap().len(), 3);
    assert_eq!(
        code(app.run(&stranger, c1, "agent.activity", empty()).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&prep_only_agent, c1, "agent.activity", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&other_company_agent, c1, "agent.activity", empty()).await),
        "forbidden"
    );
    let c2_res = TestApp::ok(app.run(&owner, c2, "agent.activity", empty()).await);
    assert!(c2_res["events"].as_array().unwrap().is_empty());

    // REST + MCP (agent with Read scope can read agent.activity; exposed as agent_activity
    // with readOnlyHint: true).
    let events_before_reads = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    let (s, rest_body) = rest_with_key(&app, &bot_a_key, c1, "agent.activity", json!({ "limit": 10 }), false).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rest_body["events"].as_array().unwrap().len(), 3);

    let (s, list_res) = mcp_call(
        &app,
        &bot_a_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let tool = list_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "agent_activity")
        .expect("agent_activity tool present in MCP tools/list");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let (s, call_res) = mcp_call(
        &app,
        &bot_a_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "agent_activity",
                "arguments": { "agent_key_id": bot_a_id, "limit": 10 }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let mcp_events = call_res["result"]["structuredContent"]["events"].as_array().unwrap();
    assert_eq!(mcp_events.len(), 2);
    assert_eq!(mcp_events[0]["agent_key_name"], "Bookkeeper Bot");

    // Read command must emit zero events.
    let events_after_reads = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after_reads, events_before_reads);
}

#[tokio::test]
async fn agent_activity_enforces_default_limit_50_and_clamps_to_1_200() {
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
            json!({ "name": "Bulk Bot", "scopes": ["read"] }),
        )
        .await,
    );
    let key_id: Uuid = created["agent_key"]["id"].as_str().unwrap().parse().unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    for i in 0..205_i64 {
        events::append(
            &mut tx,
            NewEvent {
                company_id: c,
                kind: "bulk.seeded",
                entity_id: None,
                actor_kind: ActorKind::Agent,
                actor_id: Some(key_id),
                command: Some("test.bulk"),
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({ "seq": i }),
                at: app.now() + Duration::seconds(i),
            },
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    // Default limit is 50.
    let default_page = TestApp::ok(app.run(&owner, c, "agent.activity", empty()).await);
    assert_eq!(default_page["events"].as_array().unwrap().len(), 50);
    assert_eq!(default_page["has_more"], true);
    assert!(default_page["next_before"].is_i64());

    // Limit > 200 clamps to 200.
    let max_page = TestApp::ok(app.run(&owner, c, "agent.activity", json!({ "limit": 500 })).await);
    assert_eq!(max_page["events"].as_array().unwrap().len(), 200);
    assert_eq!(max_page["has_more"], true);

    // Limit < 1 clamps to 1.
    let min_page = TestApp::ok(app.run(&owner, c, "agent.activity", json!({ "limit": 0 })).await);
    assert_eq!(min_page["events"].as_array().unwrap().len(), 1);
    assert_eq!(min_page["has_more"], true);
}
