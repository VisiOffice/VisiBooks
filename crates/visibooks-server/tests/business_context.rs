mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::Duration;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn parse_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got: {res}");
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .expect("error content text");
    serde_json::from_str(text).expect("tool error JSON")
}

fn sample_question() -> Value {
    json!({
        "context_key": "merchant:home-depot:purpose",
        "question": "Was this Home Depot purchase for repairs, an improvement, or personal use?",
        "why_it_matters": "The answer changes the entity allocation and whether the cost is expensed or capitalized.",
        "options": ["Repair expense", "Capital improvement", "Personal"],
        "resources": [{ "type": "transaction", "id": 42, "label": "HOME DEPOT #104" }]
    })
}

// ── Ported from spec/requests/api/v1/books/agent_business_context_spec.rb ────

#[tokio::test]
async fn queues_one_owner_question_per_context_key_and_exposes_it_in_review() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let first = TestApp::ok(app.run(&agent, c, "business_context.ask", sample_question()).await);
    assert_eq!(first["created"], true);
    assert_eq!(first["status"], "pending");
    let context_id = first["context_id"].as_str().unwrap().to_owned();

    // Asking again with the same key deduplicates and returns the existing pending row.
    let second = TestApp::ok(app.run(&agent, c, "business_context.ask", sample_question()).await);
    assert_eq!(second["created"], false);
    assert_eq!(second["deduplicated"], true);
    assert_eq!(second["context_id"], context_id);
    assert_eq!(second["status"], "pending");

    // Also via MCP ask_owner with legacy `entity` parameter.
    let mcp_dup = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "ask_owner",
                "arguments": {
                    "entity": "Context Test LLC",
                    "context_key": "MERCHANT:HOME-DEPOT:PURPOSE",
                    "question": "Was this Home Depot purchase for repairs, an improvement, or personal use?",
                    "why_it_matters": "The answer changes the entity allocation and whether the cost is expensed or capitalized."
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_dup["result"]["structuredContent"]["context_id"], context_id);
    assert_eq!(mcp_dup["result"]["structuredContent"]["deduplicated"], true);

    // Owner sees exactly one pending question in Review.
    let listed = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "pending" }))
            .await,
    );
    let contexts = listed["contexts"].as_array().unwrap();
    assert_eq!(contexts.len(), 1);
    assert!(contexts[0]["question"].as_str().unwrap().contains("Home Depot"));
    assert_eq!(contexts[0]["api_key_name"], "test agent");

    // Event log recorded exactly one `agent.owner_question_asked` event.
    let evs = TestApp::ok(
        app.run(&owner, c, "event.list", json!({ "kind": "agent.owner_question_asked" }))
            .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn keeps_short_title_alongside_full_question() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let mut q = sample_question();
    q["title"] = json!("Was this Home Depot purchase a repair?");

    let created = TestApp::ok(app.run(&agent, c, "business_context.ask", q).await);
    assert_eq!(created["context"]["title"], "Was this Home Depot purchase a repair?");

    let listed = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "pending" }))
            .await,
    );
    let ctx = &listed["contexts"][0];
    assert_eq!(ctx["title"], "Was this Home Depot purchase a repair?");
    assert!(
        ctx["question"]
            .as_str()
            .unwrap()
            .contains("repairs, an improvement, or personal use")
    );
}

#[tokio::test]
async fn lets_owner_answer_once_or_create_reusable_entity_memory() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let asked = TestApp::ok(app.run(&agent, c, "business_context.ask", sample_question()).await);
    let context_id = asked["context_id"].as_str().unwrap().to_owned();

    let answered = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": context_id,
                "answer": "These are repair materials for the Oak Street rental.",
                "memory_scope": "entity"
            }),
        )
        .await,
    );
    assert_eq!(answered["context"]["status"], "answered");
    assert_eq!(answered["context"]["memory_scope"], "entity");
    assert_eq!(answered["context"]["answer_source"], "owner_review");
    assert_eq!(answered["context"]["answered_by"], "Alice Owner");

    // Agent polls get_context by context_key and gets the answered entity memory.
    let read = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.get_context",
            json!({ "context_key": "merchant:home-depot:purpose" }),
        )
        .await,
    );
    let memory = &read["contexts"][0];
    assert_eq!(memory["status"], "answered");
    assert_eq!(memory["memory_scope"], "entity");
    assert_eq!(memory["answer_source"], "owner_review");
    assert!(memory["answer"].as_str().unwrap().contains("Oak Street"));

    // Asking the same key again returns the remembered context instead of creating a new pending row.
    let reused = TestApp::ok(app.run(&agent, c, "business_context.ask", sample_question()).await);
    assert_eq!(reused["created"], false);
    assert_eq!(reused["reused"], true);
    assert!(reused["context"]["answer"].as_str().unwrap().contains("Oak Street"));
    assert!(
        reused["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("reuse")
    );
    assert!(
        reused["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("instead of asking")
    );

    let pending = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "pending" }))
            .await,
    );
    assert!(pending["contexts"].as_array().unwrap().is_empty());

    // Default memory_scope on `answer` is `once`.
    let once_q = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.ask",
            json!({
                "context_key": "txn:one-off-check",
                "question": "Who was check #1042 written to?",
                "why_it_matters": "Determines vendor attribution and expense category."
            }),
        )
        .await,
    );
    let once_ans = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": once_q["context_id"],
                "answer": "Landscaping cleanup for the spring storm."
            }),
        )
        .await,
    );
    assert_eq!(once_ans["context"]["memory_scope"], "once");
    assert_eq!(once_ans["context"]["answer_source"], "owner_review");
}

#[tokio::test]
async fn records_decision_received_in_agent_chat_with_visible_provenance() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "record_owner_decision",
                "arguments": {
                    "context_key": "merchant:figma:category",
                    "question": "How should monthly Figma charges be categorized?",
                    "why_it_matters": "Determines operating expense account.",
                    "answer": "Always code the monthly Figma charge to Software.",
                    "source_note": "Owner stated this in the current Claude conversation on 2026-08-24.",
                    "resources": [{ "type": "transaction", "id": 42, "label": "FIGMA" }]
                }
            }
        }),
    )
    .await;
    let sc = &res["result"]["structuredContent"];
    assert_eq!(sc["context"]["status"], "answered");
    assert_eq!(sc["context"]["memory_scope"], "entity");
    assert_eq!(sc["context"]["answer_source"], "agent_reported");
    assert!(sc["context"]["answered_by"].is_null());
    assert_eq!(
        sc["context"]["source_note"],
        "Owner stated this in the current Claude conversation on 2026-08-24."
    );

    let evs = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "agent.owner_decision_recorded" }),
        )
        .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
    let _ = agent;
}

#[tokio::test]
async fn excludes_once_only_answers_from_broad_reusable_context_reads() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.record_decision",
            json!({
                "context_key": "merchant:home-depot:purpose",
                "question": "Was this Home Depot purchase for repairs, an improvement, or personal use?",
                "why_it_matters": "Changes whether the cost is expensed or owner draw.",
                "answer": "This single charge was personal.",
                "memory_scope": "once",
                "source_note": "Owner answered in the current ChatGPT conversation."
            }),
        )
        .await,
    );

    // Broad read without context_key returns only answered entity memory -> empty.
    let broad = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "get_business_context", "arguments": {} }
        }),
    )
    .await;
    assert!(
        broad["result"]["structuredContent"]["contexts"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Keyed read returns the once-only answered row.
    let keyed = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_business_context",
                "arguments": { "context_key": "merchant:home-depot:purpose" }
            }
        }),
    )
    .await;
    assert_eq!(
        keyed["result"]["structuredContent"]["contexts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn requires_prepare_scope_for_agent_writes_and_exposes_rails_verbs_in_mcp() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (read_agent, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Read-only scope agent is rejected on ask and record_decision.
    assert_eq!(
        code(app.run(&read_agent, c, "business_context.ask", sample_question()).await),
        "mutation_not_authorized"
    );
    assert_eq!(
        code(
            app.run(
                &read_agent,
                c,
                "business_context.record_decision",
                json!({
                    "context_key": "a:b",
                    "question": "Valid question text?",
                    "answer": "Yes",
                    "source_note": "Owner said so in chat"
                }),
            )
            .await
        ),
        "mutation_not_authorized"
    );

    // Via MCP: read-only scope sees get_business_context, not ask_owner / record_owner_decision.
    let read_tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let read_names: Vec<&str> = read_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(read_names.contains(&"get_business_context"));
    assert!(!read_names.contains(&"ask_owner"));
    assert!(!read_names.contains(&"record_owner_decision"));

    // Calling ask_owner with read-only key via MCP returns mutation_not_authorized error.
    let forbidden_call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "ask_owner", "arguments": sample_question() }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&forbidden_call)["code"], "mutation_not_authorized");

    // Prepare scope sees all three Rails verbs in tools/list.
    let prep_tools = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    )
    .await;
    let prep_names: Vec<&str> = prep_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for verb in ["get_business_context", "ask_owner", "record_owner_decision"] {
        assert!(prep_names.contains(&verb), "missing verb {verb}");
    }
    // Person-only commands are never exposed to agents.
    for hidden in [
        "business_context_answer",
        "business_context_dismiss",
        "business_context_create",
    ] {
        assert!(!prep_names.contains(&hidden), "person-only {hidden} should be hidden");
    }
}

// ── Ported from spec/requests/api/books/business_contexts_create_spec.rb ─────

#[tokio::test]
async fn create_records_ruling_confirmed_at_desktop_as_entity_memory_attributed_to_person() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Morgan Taylor").await;
    let c = app.company(&owner).await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.create",
            json!({
                "context_key": "supply-orders",
                "question": "Which company do retail supply orders belong to?",
                "answer": "Ship-to Maple Ave is Northside LLC; ship-to Cedar St is Southside Co.",
                "client": "desktop"
            }),
        )
        .await,
    );
    let ctx = &created["context"];
    assert_eq!(ctx["context_key"], "supply-orders");
    assert_eq!(ctx["status"], "answered");
    assert_eq!(ctx["memory_scope"], "entity");
    assert_eq!(ctx["answer_source"], "owner_review");
    assert_eq!(ctx["answered_by"], "Morgan Taylor");
    assert!(ctx["source_note"].as_str().unwrap().contains("Morgan Taylor"));
    assert!(ctx["source_note"].as_str().unwrap().contains("desktop"));

    let listed = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "answered" }))
            .await,
    );
    let keys: Vec<&str> = listed["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["context_key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"supply-orders"));

    let evs = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "agent.owner_question_answered" }),
        )
        .await,
    );
    assert_eq!(evs["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn entity_memory_supersedes_previous_entity_answers_across_create_answer_and_record_decision() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Alice Owner").await;
    let c = app.company(&owner).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 1. Two `create` calls for the same key: second supersedes first.
    let c0 = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.create",
            json!({
                "context_key": "target-orders",
                "question": "Which company do Target orders belong to?",
                "answer": "Answer 0"
            }),
        )
        .await,
    );
    assert_eq!(c0["superseded_count"], 0);

    app.set_now(app.now() + Duration::seconds(5));
    let c1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.create",
            json!({
                "context_key": "target-orders",
                "question": "Which company do Target orders belong to?",
                "answer": "Answer 1"
            }),
        )
        .await,
    );
    assert_eq!(c1["superseded_count"], 1);

    let answered = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "answered" }))
            .await,
    );
    assert_eq!(answered["contexts"].as_array().unwrap().len(), 1);
    assert_eq!(answered["contexts"][0]["answer"], "Answer 1");

    let superseded = TestApp::ok(
        app.run(&owner, c, "business_context.list", json!({ "status": "superseded" }))
            .await,
    );
    assert_eq!(superseded["contexts"].as_array().unwrap().len(), 1);
    assert_eq!(superseded["contexts"][0]["answer"], "Answer 0");

    // 2. Agent `record_decision` (entity) supersedes Answer 1 while keeping `agent_reported` provenance.
    app.set_now(app.now() + Duration::seconds(5));
    let r2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.record_decision",
            json!({
                "context_key": "target-orders",
                "question": "Which company do Target orders belong to?",
                "answer": "Answer 2 from chat",
                "source_note": "Owner confirmed in Slack on 2026-01-15."
            }),
        )
        .await,
    );
    assert_eq!(r2["superseded_count"], 1);
    assert_eq!(r2["context"]["answer_source"], "agent_reported");

    // 3. A pending question answered with `memory_scope: "entity"` supersedes Answer 2.
    app.set_now(app.now() + Duration::seconds(5));
    // First ask a brand-new key, answer as entity, then record_decision on another key:
    // For target-orders, verify an owner-entered `create` supersedes the agent_reported row.
    let c3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.create",
            json!({
                "context_key": "target-orders",
                "question": "Which company do Target orders belong to?",
                "answer": "Answer 3 owner confirmed"
            }),
        )
        .await,
    );
    assert_eq!(c3["superseded_count"], 1);
    assert_eq!(c3["context"]["answer_source"], "owner_review");

    let active_entity = TestApp::ok(app.run(&agent, c, "business_context.get_context", empty()).await);
    let rows = active_entity["contexts"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["answer"], "Answer 3 owner confirmed");
    assert_eq!(rows[0]["answer_source"], "owner_review");

    // 4. Verify `business_context.answer` with `memory_scope: "entity"` supersedes earlier entity row
    //    when a pending row existed before an agent_reported decision was recorded.
    let q_pending = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.ask",
            json!({
                "context_key": "vendor:acme:treatment",
                "question": "Is Acme Corp retainer prepaid or monthly expense?",
                "why_it_matters": "Controls prepaid amortization vs immediate expense."
            }),
        )
        .await,
    );
    let pending_id = q_pending["context_id"].as_str().unwrap().to_owned();

    // Agent records an entity decision while the question is pending.
    TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.record_decision",
            json!({
                "context_key": "vendor:acme:treatment",
                "question": "Is Acme Corp retainer prepaid or monthly expense?",
                "answer": "Agent heard monthly expense",
                "source_note": "Owner mentioned briefly in call."
            }),
        )
        .await,
    );

    // Owner answers the pending question as entity -> supersedes the agent_reported one in one tx.
    let owner_ans = TestApp::ok(
        app.run(
            &owner,
            c,
            "business_context.answer",
            json!({
                "id": pending_id,
                "answer": "Prepaid annual retainer, amortize over 12 months.",
                "memory_scope": "entity"
            }),
        )
        .await,
    );
    assert_eq!(owner_ans["superseded_count"], 1);
    assert_eq!(owner_ans["context"]["answer_source"], "owner_review");

    let acme_mem = TestApp::ok(
        app.run(
            &agent,
            c,
            "business_context.get_context",
            json!({ "context_key": "vendor:acme:treatment" }),
        )
        .await,
    );
    assert_eq!(acme_mem["contexts"].as_array().unwrap().len(), 1);
    assert_eq!(
        acme_mem["contexts"][0]["answer"],
        "Prepaid annual retainer, amortize over 12 months."
    );
}

#[tokio::test]
async fn validation_rules_roles_dismiss_search_and_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    app.grant(company_a, &viewer, Role::Viewer).await;
    app.grant(company_a, &accountant, Role::Accountant).await;

    let (agent_a, key_a) = app
        .agent(company_a, &owner, &[Permission::Read, Permission::Prepare])
        .await;

    // `ask` requires why_it_matters >= 5 chars -> WHY_REQUIRED.
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.ask",
                json!({
                    "context_key": "test-key",
                    "question": "Valid question?",
                    "why_it_matters": "1234"
                }),
            )
            .await
        ),
        "WHY_REQUIRED"
    );
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.ask",
                json!({
                    "context_key": "test-key",
                    "question": "Valid question?"
                }),
            )
            .await
        ),
        "WHY_REQUIRED"
    );

    // `record_decision` requires source_note >= 5 chars (SOURCE_REQUIRED) and answer (ANSWER_REQUIRED).
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.record_decision",
                json!({
                    "context_key": "test-key",
                    "question": "Valid question?",
                    "answer": "Yes",
                    "source_note": "chat"
                }),
            )
            .await
        ),
        "SOURCE_REQUIRED"
    );
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.record_decision",
                json!({
                    "context_key": "test-key",
                    "question": "Valid question?",
                    "answer": "   ",
                    "source_note": "Owner said so today"
                }),
            )
            .await
        ),
        "ANSWER_REQUIRED"
    );

    // `create` requires answer (ported from business_contexts_create_spec.rb).
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "business_context.create",
                json!({
                    "context_key": "x-y",
                    "question": "Anything?"
                }),
            )
            .await
        ),
        "ANSWER_REQUIRED"
    );

    // Domain limits rejected: bad key, >6 options, >20 resources.
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.ask",
                json!({
                    "context_key": "-bad-key",
                    "question": "Valid question?",
                    "why_it_matters": "Affects tax treatment"
                }),
            )
            .await
        ),
        "invalid_context_key"
    );
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.ask",
                json!({
                    "context_key": "good-key",
                    "question": "Valid question?",
                    "why_it_matters": "Affects tax treatment",
                    "options": ["1", "2", "3", "4", "5", "6", "7"]
                }),
            )
            .await
        ),
        "too_many_options"
    );
    let too_many_res: Vec<Value> = (1..=21).map(|i| json!({ "type": "transaction", "id": i })).collect();
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.ask",
                json!({
                    "context_key": "good-key",
                    "question": "Valid question?",
                    "why_it_matters": "Affects tax treatment",
                    "resources": too_many_res
                }),
            )
            .await
        ),
        "too_many_resources"
    );

    // Queue a pending question to test permissions, dismissal, and re-asking.
    let q = TestApp::ok(
        app.run(
            &agent_a,
            company_a,
            "business_context.ask",
            json!({
                "context_key": "dismissable:key",
                "question": "Should 100%_test fee be capitalized?",
                "why_it_matters": "Changes depreciation schedule."
            }),
        )
        .await,
    );
    let q_id = Uuid::parse_str(q["context_id"].as_str().unwrap()).unwrap();

    // Agent gets person_only on answer, dismiss, create.
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.answer",
                json!({ "id": q_id, "answer": "No" })
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent_a, company_a, "business_context.dismiss", json!({ "id": q_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent_a,
                company_a,
                "business_context.create",
                json!({ "context_key": "k-1", "question": "Question?", "answer": "Yes" })
            )
            .await
        ),
        "person_only"
    );

    // Viewer is forbidden on answer/dismiss/create, allowed on list/get_context.
    assert_eq!(
        code(
            app.run(&viewer, company_a, "business_context.dismiss", json!({ "id": q_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                company_a,
                "business_context.create",
                json!({ "context_key": "k-1", "question": "Question?", "answer": "Yes" })
            )
            .await
        ),
        "forbidden"
    );
    TestApp::ok(app.run(&viewer, company_a, "business_context.list", empty()).await);

    // Company B cannot see or dismiss Company A's context (forced RLS).
    assert_eq!(
        code(
            app.run(&owner, company_b, "business_context.dismiss", json!({ "id": q_id }))
                .await
        ),
        "not_found"
    );
    let b_list = TestApp::ok(app.run(&owner, company_b, "business_context.list", empty()).await);
    assert!(b_list["contexts"].as_array().unwrap().is_empty());

    // Accountant can dismiss the pending question; emits agent.owner_question_dismissed.
    let dismissed = TestApp::ok(
        app.run(
            &accountant,
            company_a,
            "business_context.dismiss",
            json!({ "id": q_id }),
        )
        .await,
    );
    assert_eq!(dismissed["context"]["status"], "dismissed");
    assert_eq!(dismissed["context"]["dismissed_by"], "Accountant");
    assert!(dismissed["context"]["dismissed_at"].is_string());

    // Dismissing or answering a non-pending row fails cleanly.
    assert_eq!(
        code(
            app.run(&owner, company_a, "business_context.dismiss", json!({ "id": q_id }))
                .await
        ),
        "business_context_not_pending"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                company_a,
                "business_context.answer",
                json!({ "id": q_id, "answer": "Too late" })
            )
            .await
        ),
        "business_context_not_pending"
    );

    let dismissed_evs = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "event.list",
            json!({ "kind": "agent.owner_question_dismissed" }),
        )
        .await,
    );
    assert_eq!(dismissed_evs["events"].as_array().unwrap().len(), 1);

    // Search `q` with literal `%` and `_` matches only literal `100%_test` (not arbitrary rows).
    let search_dismissed = mcp(
        &app,
        &key_a,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "get_business_context",
                "arguments": { "status": "dismissed", "q": "100%_test" }
            }
        }),
    )
    .await;
    assert_eq!(
        search_dismissed["result"]["structuredContent"]["contexts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // After dismissal, a new pending question for the same key is allowed (partial unique index).
    let reasked = TestApp::ok(
        app.run(
            &agent_a,
            company_a,
            "business_context.ask",
            json!({
                "context_key": "dismissable:key",
                "question": "Following up with new context: should this be capitalized?",
                "why_it_matters": "New invoice exceeds capitalization threshold."
            }),
        )
        .await,
    );
    assert_eq!(reasked["created"], true);
    assert_ne!(reasked["context_id"], q["context_id"]);
}
