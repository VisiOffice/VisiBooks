mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_domain::verb_map::{self, VerbStatus};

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

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn post_simple_entry(
    app: &TestApp,
    owner: &visibooks_server::Actor,
    company: Uuid,
    date: &str,
    memo: &str,
    (debit_acct, credit_acct): (Uuid, Uuid),
    amount: i64,
) -> Uuid {
    let draft = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(draft["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": id })).await);
    id
}

#[tokio::test]
async fn mcp_tools_list_uses_rails_verbs_and_respects_scopes() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    let read_list = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let read_tools = read_list["result"]["tools"].as_array().unwrap();
    let read_names: Vec<&str> = read_tools.iter().map(|t| t["name"].as_str().unwrap()).collect();

    for verb in [
        "list_entities",
        "get_snapshot",
        "get_account_activity",
        "get_close_readiness",
        "get_lineage",
        "check_invariants",
        "list_proposals",
    ] {
        let tool = read_tools
            .iter()
            .find(|t| t["name"] == verb)
            .unwrap_or_else(|| panic!("expected `{verb}` in read agent tools/list"));
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        if verb != "list_entities" {
            assert_eq!(
                tool["inputSchema"]["properties"]["entity"]["type"], "string",
                "`{verb}` should document optional entity parameter"
            );
        }
    }

    for hidden in ["propose_journal_entry", "propose_reversal", "propose_closing_entry"] {
        assert!(
            !read_names.contains(&hidden),
            "read-only scope must not expose `{hidden}`"
        );
    }

    let prep_list = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let prep_tools = prep_list["result"]["tools"].as_array().unwrap();
    let prep_names: Vec<&str> = prep_tools.iter().map(|t| t["name"].as_str().unwrap()).collect();

    for verb in ["propose_journal_entry", "propose_reversal", "propose_closing_entry"] {
        let tool = prep_tools
            .iter()
            .find(|t| t["name"] == verb)
            .unwrap_or_else(|| panic!("expected `{verb}` in prepare agent tools/list"));
        assert_eq!(tool["annotations"]["readOnlyHint"], false);
        assert_eq!(tool["inputSchema"]["properties"]["entity"]["type"], "string");
        assert_eq!(tool["inputSchema"]["properties"]["preview"]["type"], "boolean");
    }

    // Payvy verbs and person-only commands never appear.
    for m in verb_map::all()
        .iter()
        .filter(|m| m.status == VerbStatus::NotCarriedPayvy)
    {
        assert!(
            !prep_names.contains(&m.verb),
            "Payvy verb `{}` must not appear in tools/list",
            m.verb
        );
    }
    assert!(!prep_names.contains(&"proposal_approve"));
    assert!(!prep_names.contains(&"company_rename"));
}

#[tokio::test]
async fn mcp_read_verbs_accept_rails_and_generated_names_and_ignore_entity() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Services", "number": "4010", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let entry_id = post_simple_entry(&app, &owner, c, "2026-01-10", "Retainer", (cash, rev), 25_000).await;

    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let period_id = periods["periods"][0]["id"].as_str().unwrap().to_owned();

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    // 1. list_entities (Rails) + company_get (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "list_entities", "arguments": { "entity": "ignored-legacy-value" } }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["company"]["id"], c.to_string());
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "company_get", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["company"]["id"], c.to_string());

    // 2. get_snapshot (Rails) + report_snapshot (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "get_snapshot", "arguments": { "entity": "Acme", "as_of": "2026-01-31" } }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["balance_sheet"]["assets"], 25_000);
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "report_snapshot", "arguments": { "as_of": "2026-01-31" } }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["balance_sheet"]["assets"], 25_000);

    // 3. get_account_activity (Rails) + report_account_activity (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "get_account_activity",
                "arguments": { "entity": "Acme", "account_number": "1010", "from": "2026-01-01", "to": "2026-01-31" }
            }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["net_change"], 25_000);
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "report_account_activity",
                "arguments": { "account_number": "1010", "from": "2026-01-01", "to": "2026-01-31" }
            }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["net_change"], 25_000);

    // 4. get_close_readiness (Rails) + report_close_readiness (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": "get_close_readiness", "arguments": { "entity": "Acme", "period_id": period_id } }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["ready"], true);
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": { "name": "report_close_readiness", "arguments": { "period_id": period_id } }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["ready"], true);

    // 5. get_lineage (Rails) + ledger_lineage (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": "get_lineage", "arguments": { "entity": "Acme", "journal_entry_id": entry_id } }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["subject"]["id"], entry_id.to_string());
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": { "name": "ledger_lineage", "arguments": { "journal_entry_id": entry_id } }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["subject"]["id"], entry_id.to_string());

    // 6. check_invariants (Rails) + ledger_check_invariants (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": { "name": "check_invariants", "arguments": { "entity": "Acme" } }
        }),
    )
    .await;
    assert_eq!(r["result"]["structuredContent"]["ok"], true);
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": { "name": "ledger_check_invariants", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(g["result"]["structuredContent"]["ok"], true);

    // 7. list_proposals (Rails) + proposal_list (generated)
    let r = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": { "name": "list_proposals", "arguments": { "entity": "Acme" } }
        }),
    )
    .await;
    assert_eq!(
        r["result"]["structuredContent"]["proposals"].as_array().unwrap().len(),
        0
    );
    let g = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 14, "method": "tools/call",
            "params": { "name": "proposal_list", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(
        g["result"]["structuredContent"]["proposals"].as_array().unwrap().len(),
        0
    );

    // Zero events emitted by read verbs.
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
}

#[tokio::test]
async fn propose_journal_entry_adapter_handles_rails_lines_native_lines_preview_and_errors() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Office Supplies", "number": "5010", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    // Another company with its own account number "9999" to verify tenant isolation.
    let other_c = app.company(&owner).await;
    create_account(
        &app,
        &owner,
        other_c,
        json!({ "name": "Other Co Account", "number": "9999", "account_type": "expense" }),
    )
    .await;

    let (prep_agent, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;

    // Preview (dry_run: true) validates and rolls back without persisting a proposal.
    let preview = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entity": "Acme LLC",
                    "dry_run": true,
                    "title": "Record office supplies",
                    "entry_date": "2026-01-12",
                    "memo": "Paper and ink",
                    "rationale": "Receipt dated 2026-01-12 for office supplies paid from checking.",
                    "lines": [
                        { "account_number": "5010", "debit_minor": 4_500 },
                        { "account_number": "1010", "credit_minor": 4_500 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(preview["result"]["structuredContent"]["preview"], true);
    let listed = TestApp::ok(app.run(&prep_agent, c, "proposal.list", empty()).await);
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 0);

    // Commit with Rails-shaped lines (account_number + debit_minor/credit_minor).
    let created = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entity": "Acme LLC",
                    "title": "Record office supplies",
                    "entry_date": "2026-01-12",
                    "memo": "Paper and ink",
                    "entry_type": "adjusting",
                    "rationale": "Receipt dated 2026-01-12 for office supplies paid from checking.",
                    "lines": [
                        { "account_number": "5010", "debit_minor": 4_500 },
                        { "account_number": "1010", "credit_minor": 4_500 }
                    ]
                }
            }
        }),
    )
    .await;
    let proposal_id = Uuid::parse_str(
        created["result"]["structuredContent"]["proposal"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        created["result"]["structuredContent"]["proposal"]["kind"],
        "journal_entry"
    );
    assert_eq!(created["result"]["structuredContent"]["proposal"]["status"], "pending");

    // Owner approves the proposal; it posts the balanced entry.
    let approved = TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    let posted_id = approved["proposal"]["result"]["journal_entry_id"].as_str().unwrap();
    let entry = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": posted_id })).await);
    assert_eq!(entry["journal_entry"]["status"], "posted");
    assert_eq!(entry["journal_entry"]["entry_type"], "adjusting");

    // Native-style lines (account_id + side + amount) also work on propose_journal_entry.
    let native = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-14",
                    "memo": "Native format test",
                    "rationale": "Testing native side and amount format through propose_journal_entry.",
                    "lines": [
                        { "account_id": exp, "side": "debit", "amount": 1_200 },
                        { "account_id": cash, "side": "credit", "amount": 1_200 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(native["result"]["structuredContent"]["proposal"]["status"], "pending");

    // Generated command name `proposal_create` continues to work with native input.
    let gen_call = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "proposal_create",
                "arguments": {
                    "kind": "journal_entry",
                    "rationale": "Calling proposal_create directly by its generated name.",
                    "payload": {
                        "entry_date": "2026-01-15",
                        "memo": "Generated name call",
                        "lines": [
                            { "account_id": exp, "side": "debit", "amount": 500 },
                            { "account_id": cash, "side": "credit", "amount": 500 }
                        ]
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(gen_call["result"]["structuredContent"]["proposal"]["status"], "pending");

    // Tenant isolation: account number "9999" from another company is not found.
    let cross_tenant = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-15",
                    "rationale": "Attempting to reference another company's account number.",
                    "lines": [
                        { "account_number": "9999", "debit_minor": 100 },
                        { "account_number": "1010", "credit_minor": 100 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&cross_tenant)["code"], "account_not_found");

    // Validation errors: both debit_minor and credit_minor > 0; mixed shapes; unknown field.
    let both_sides = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-15",
                    "rationale": "Invalid line setting both debit_minor and credit_minor.",
                    "lines": [
                        { "account_id": exp, "debit_minor": 100, "credit_minor": 100 },
                        { "account_id": cash, "credit_minor": 100 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&both_sides)["code"], "invalid_input");

    let mixed = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-15",
                    "rationale": "Invalid line mixing debit_minor with native side/amount.",
                    "lines": [
                        { "account_id": exp, "debit_minor": 100, "side": "debit", "amount": 100 },
                        { "account_id": cash, "credit_minor": 100 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&mixed)["code"], "invalid_input");

    let extra_field = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-15",
                    "rationale": "Unknown field must be rejected by adapter.",
                    "unexpected": true,
                    "lines": []
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&extra_field)["code"], "invalid_input");

    // Unauthorized read-only scope key is refused by mutation policy (never leaks account lookup).
    let unauth = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {
                "name": "propose_journal_entry",
                "arguments": {
                    "entry_date": "2026-01-15",
                    "rationale": "Read key attempting to propose a journal entry.",
                    "lines": [
                        { "account_number": "DOES_NOT_EXIST", "debit_minor": 100 },
                        { "account_number": "1010", "credit_minor": 100 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&unauth)["code"], "mutation_not_authorized");
}

#[tokio::test]
async fn propose_reversal_adapter_queues_and_approves_reversal() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Sales", "number": "4010", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let posted_id = post_simple_entry(&app, &owner, c, "2026-01-10", "Duplicate deposit", (cash, rev), 10_000).await;

    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Preview rolls back without creating a proposal.
    let preview = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "propose_reversal",
                "arguments": {
                    "entity": "Acme LLC",
                    "dry_run": true,
                    "title": "Reverse duplicate deposit",
                    "journal_entry_id": posted_id,
                    "rationale": "Bank deposit was booked twice under two different entries."
                }
            }
        }),
    )
    .await;
    assert_eq!(preview["result"]["structuredContent"]["preview"], true);

    // Commit queues the reversal proposal.
    let created = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "propose_reversal",
                "arguments": {
                    "entity": "Acme LLC",
                    "title": "Reverse duplicate deposit",
                    "journal_entry_id": posted_id,
                    "rationale": "Bank deposit was booked twice under two different entries."
                }
            }
        }),
    )
    .await;
    let prop_id = Uuid::parse_str(
        created["result"]["structuredContent"]["proposal"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(created["result"]["structuredContent"]["proposal"]["kind"], "reversal");
    assert_eq!(created["result"]["structuredContent"]["proposal"]["status"], "pending");

    // Approve as owner and verify original entry is reversed.
    let approved = TestApp::ok(app.run(&owner, c, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(
        approved["proposal"]["result"]["reversed_entry_id"],
        posted_id.to_string()
    );

    // Unknown field is rejected.
    let bad = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "propose_reversal",
                "arguments": {
                    "journal_entry_id": posted_id,
                    "rationale": "Reversal with unexpected extra parameter.",
                    "extra": 123
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&bad)["code"], "invalid_input");
}

#[tokio::test]
async fn propose_closing_entry_adapter_handles_numeric_and_string_percents() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Revenue", "number": "4010", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Expenses", "number": "5010", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Partner A Equity", "number": "3010", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Partner B Equity", "number": "3020", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;

    post_simple_entry(&app, &owner, c, "2026-06-15", "Revenue", (cash, rev), 100_000).await;
    post_simple_entry(&app, &owner, c, "2026-06-20", "Expense", (exp, cash), 40_000).await;

    // Create the next-year period covering 2027-01-01 so approval can post without auto-creating a period.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "Jan 2027", "start_date": "2027-01-01", "end_date": "2027-01-31" }),
        )
        .await,
    );

    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Rejects > 3 decimal places without rounding.
    let too_many_decimals = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "propose_closing_entry",
                "arguments": {
                    "close_date": "2026-12-31",
                    "rationale": "Testing that splits with more than 3 decimal places are refused.",
                    "splits": [
                        { "account_number": "3010", "percent": 33.3333 },
                        { "account_number": "3020", "percent": 66.6667 }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&too_many_decimals)["code"], "invalid_input");

    // Accepts numeric (Rails-style) and string percents mixed, plus entity ignored.
    let created = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "propose_closing_entry",
                "arguments": {
                    "entity": "Acme LLC",
                    "title": "Close 2026 net income to partners",
                    "close_date": "2026-12-31",
                    "rationale": "Year-end 2026 close allocating 60/40 net income to Partner A and Partner B.",
                    "splits": [
                        { "account_number": "3010", "percent": 60 },
                        { "account_number": "3020", "percent": "40.000" }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(created["result"]["structuredContent"]["net_income"], 60_000);
    let prop_id = Uuid::parse_str(
        created["result"]["structuredContent"]["proposal"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Approve as owner and verify the closing entry posts cleanly.
    let approved = TestApp::ok(app.run(&owner, c, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(approved["proposal"]["status"], "approved");
}

#[tokio::test]
async fn payvy_verbs_unimplemented_verbs_and_conflicting_dry_run_flags_are_refused() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (_, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // All six Payvy verbs return JSON-RPC -32602 naming Payvy.
    for m in verb_map::all()
        .iter()
        .filter(|m| m.status == VerbStatus::NotCarriedPayvy)
    {
        let res = mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": m.verb, "arguments": {} }
            }),
        )
        .await;
        assert_eq!(res["error"]["code"], -32602, "verb `{}` should return -32602", m.verb);
        assert!(
            res["error"]["message"].as_str().unwrap().contains("Payvy"),
            "verb `{}` error should mention Payvy: {res}",
            m.verb
        );
    }

    // Later-phase unimplemented verb returns JSON-RPC -32602.
    let unimpl = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "categorize_transactions", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(unimpl["error"]["code"], -32602);

    // Conflicting preview and dry_run flags return invalid_input.
    let conflict = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "propose_reversal",
                "arguments": {
                    "preview": true,
                    "dry_run": false,
                    "journal_entry_id": Uuid::now_v7(),
                    "rationale": "Conflicting flags test."
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&conflict)["code"], "invalid_input");

    // Non-boolean dry_run returns invalid_input.
    let bad_type = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "propose_reversal",
                "arguments": {
                    "dry_run": "yes",
                    "journal_entry_id": Uuid::now_v7(),
                    "rationale": "Non-boolean dry_run test."
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&bad_type)["code"], "invalid_input");
}
