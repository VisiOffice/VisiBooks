mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::{self, Mode};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::{agent_runs, events, mutation_decisions};

async fn send(app: &TestApp, req: Request<Body>) -> (StatusCode, Value) {
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn rest_command(
    app: &TestApp,
    key: &str,
    company_id: Uuid,
    name: &str,
    body: Value,
    run_id_header: Option<Uuid>,
) -> (StatusCode, Value) {
    let mut builder = Request::post(format!("/api/companies/{company_id}/commands/{name}"))
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json");
    if let Some(rid) = run_id_header {
        builder = builder.header("x-visibooks-run-id", rid.to_string());
    }
    let req = builder.body(Body::from(body.to_string())).unwrap();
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

struct Fixture {
    owner: Actor,
    company: Uuid,
    checking_gl: Uuid,
    expense_gl: Uuid,
    revenue_gl: Uuid,
    ar_gl: Uuid,
    connection_id: Uuid,
    feed_checking: Uuid,
    feed_savings: Uuid,
}

async fn setup_fixture(app: &TestApp) -> Fixture {
    let owner = app.person("Pat Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let mk_acct = |body: Value| {
        let owner = owner.clone();
        async move {
            Uuid::parse_str(
                TestApp::ok(app.run(&owner, company, "account.create", body).await)["account"]["id"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        }
    };

    let checking_gl = mk_acct(json!({
        "number": "1010",
        "name": "Operating Checking",
        "account_type": "asset",
        "sub_type": "bank"
    }))
    .await;
    let savings_gl = mk_acct(json!({
        "number": "1020",
        "name": "Reserve Savings",
        "account_type": "asset",
        "sub_type": "bank"
    }))
    .await;
    let ar_gl = mk_acct(json!({
        "number": "1200",
        "name": "Accounts Receivable",
        "account_type": "asset",
        "sub_type": "accounts_receivable"
    }))
    .await;
    let revenue_gl = mk_acct(json!({
        "number": "4100",
        "name": "Consulting Revenue",
        "account_type": "revenue"
    }))
    .await;
    let expense_gl = mk_acct(json!({
        "number": "6100",
        "name": "Office Supplies",
        "account_type": "expense"
    }))
    .await;

    let conn = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [checking_gl, savings_gl] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feeds = conn["connection"]["feed_accounts"].as_array().unwrap();
    let feed_checking = feeds.iter().find(|f| f["account_id"] == json!(checking_gl)).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let feed_savings = feeds.iter().find(|f| f["account_id"] == json!(savings_gl)).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    Fixture {
        owner,
        company,
        checking_gl,
        expense_gl,
        revenue_gl,
        ar_gl,
        connection_id,
        feed_checking,
        feed_savings,
    }
}

async fn seed_bank_txn(
    app: &TestApp,
    f: &Fixture,
    feed_account_id: Uuid,
    external_id: &str,
    posted_on: &str,
    description: &str,
    amount_cents: i64,
) -> Uuid {
    let mut tx = app.store.begin(f.company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        f.company,
        &NewImportedTransaction {
            connection_id: f.connection_id,
            feed_account_id,
            external_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.transaction().id
}

async fn create_auto_apply_rule(app: &TestApp, f: &Fixture, pattern: &str, account_id: Uuid) -> Uuid {
    let created = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "rule.create",
            json!({
                "name": format!("Auto {pattern}"),
                "description_pattern": pattern,
                "rule_action": "categorize",
                "category_account_id": account_id,
                "auto_apply": true
            }),
        )
        .await,
    );
    Uuid::parse_str(created["rule"]["id"].as_str().unwrap()).unwrap()
}

async fn seed_due_recurring_entry(app: &TestApp, f: &Fixture, amount_cents: i64, entry_date: &str) -> Uuid {
    let created = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "recurring.create",
            json!({
                "name": "Monthly Hosting Accrual",
                "frequency": "monthly",
                "start_date": entry_date,
                "posting_day": 15,
                "auto_post": true,
                "memo": "Monthly hosting accrual",
                "lines": [
                    { "account_id": f.expense_gl, "side": "debit", "amount": amount_cents },
                    { "account_id": f.checking_gl, "side": "credit", "amount": amount_cents }
                ]
            }),
        )
        .await,
    );
    Uuid::parse_str(created["recurring_entry"]["id"].as_str().unwrap()).unwrap()
}

async fn reconcile_all_through(app: &TestApp, f: &Fixture, account_id: Uuid, end_date: &str) {
    let preview = TestApp::ok(
        app.preview(
            &f.owner,
            f.company,
            "reconciliation.draft",
            json!({ "account_id": account_id, "end_date": end_date, "ending_balance_cents": 0 }),
        )
        .await,
    );
    let mut line_ids = Vec::new();
    let mut delta: i64 = 0;
    for l in preview["uncleared_lines"].as_array().unwrap() {
        line_ids.push(l["id"].clone());
        delta += l["debit_cents"].as_i64().unwrap() - l["credit_cents"].as_i64().unwrap();
    }
    let rec = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "reconciliation.draft",
            json!({
                "account_id": account_id,
                "end_date": end_date,
                "ending_balance_cents": delta,
                "journal_line_ids": line_ids
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "reconciliation.complete",
            json!({ "id": rec["reconciliation_id"] }),
        )
        .await,
    );
}

// ── 1. Run ID recording on agent sessions, system runs, and person commands ──

#[tokio::test]
async fn run_id_recorded_on_agent_session_and_system_runs_but_none_for_person() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;

    // Person's own commands have NO run_id on events, and passing run_id is refused.
    let renamed = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "company.rename",
            json!({ "name": "Northwind Books" }),
        )
        .await,
    );
    assert!(renamed.get("run_id").is_none());
    let rename_ev_id = renamed["event_ids"][0].as_i64().unwrap();

    let ev_page = TestApp::ok(app.run(&f.owner, f.company, "event.list", empty()).await);
    let rename_ev = ev_page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == json!(rename_ev_id))
        .unwrap();
    assert!(rename_ev["run_id"].is_null());

    // Passing a run_id on a person command is refused.
    assert_eq!(
        code(
            app.run_in_run(
                &f.owner,
                f.company,
                "company.rename",
                json!({ "name": "Blocked" }),
                Uuid::now_v7()
            )
            .await
        ),
        "invalid_input"
    );

    // Agent opens a session and executes writes via REST body run_id, header, and MCP.
    let (agent, raw_key) = app
        .agent(f.company, &f.owner, &[Permission::Read, Permission::Prepare])
        .await;

    let opened = TestApp::ok(
        app.run(
            &agent,
            f.company,
            "agent_session.open",
            json!({ "agent": "claude", "client": "connector" }),
        )
        .await,
    );
    let session_id: Uuid = opened["session"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(opened["run_id"], json!(session_id));

    // REST call with run_id in body.
    let (st1, body1) = rest_command(
        &app,
        &raw_key,
        f.company,
        "contact.create",
        json!({
            "input": { "name": "Pinecone Supplies", "contact_type": "vendor" },
            "run_id": session_id
        }),
        None,
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{body1}");
    assert_eq!(body1["run_id"], json!(session_id));

    // REST call with X-VisiBooks-Run-Id header (creating a draft journal entry).
    let (st2, body2) = rest_command(
        &app,
        &raw_key,
        f.company,
        "journal.create",
        json!({
            "input": {
                "entry_date": "2026-01-12",
                "memo": "Agent prepared draft",
                "lines": [
                    { "account_id": f.expense_gl, "side": "debit", "amount": 2500 },
                    { "account_id": f.checking_gl, "side": "credit", "amount": 2500 }
                ]
            }
        }),
        Some(session_id),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "{body2}");
    assert_eq!(body2["run_id"], json!(session_id));

    // MCP call with run_id in arguments.
    let (st3, body3) = mcp_call(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "contact_create",
                "arguments": {
                    "name": "Cedar Utilities",
                    "contact_type": "vendor",
                    "run_id": session_id
                }
            }
        }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK, "{body3}");
    assert_eq!(body3["result"]["structuredContent"]["run_id"], json!(session_id));

    // Rejected agent mutation decision (missing Post scope) also records run_id.
    assert_eq!(
        code(
            app.run_in_run(&agent, f.company, "loan.scan_payments", empty(), session_id)
                .await
        ),
        "mutation_not_authorized"
    );

    // Inspect agent_run.get for the agent session run.
    let run_detail = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": session_id }))
            .await,
    );
    let run = &run_detail["run"];
    assert_eq!(run["id"], json!(session_id));
    assert_eq!(run["kind"], "agent_session");
    assert_eq!(run["session_id"], json!(session_id));
    assert_eq!(run["status"], "active");
    assert_eq!(run["counts"]["entries_created"], 1);
    assert_eq!(run["counts"]["entries_posted"], 0);
    // 3 allowed writes (REST contact, REST journal, MCP contact) + 1 rejected write = 4 decisions with run_id.
    assert_eq!(run["counts"]["mutation_decisions"], 4);

    // Verify directly in Postgres that all events and mutation decisions for this run have run_id = session_id.
    let mut tx = app.store.begin(f.company).await.unwrap();
    let run_events = agent_runs::events_for_run(&mut tx, session_id).await.unwrap();
    assert!(run_events.len() >= 4);
    assert!(run_events.iter().all(|e| e.run_id == Some(session_id)));
    let run_decisions = mutation_decisions::list_for_run(&mut tx, session_id).await.unwrap();
    assert_eq!(run_decisions.len(), 4);
    assert!(run_decisions.iter().all(|d| d.run_id == Some(session_id)));
    assert!(run_decisions.iter().any(|d| d.outcome == "reject"));
    tx.rollback().await.unwrap();

    // System run (automation.autopilot) gets its own system run_id automatically.
    let auto_res = TestApp::ok(
        app.run(&Actor::System, f.company, "automation.autopilot", empty())
            .await,
    );
    let sys_run_id: Uuid = auto_res["run_id"].as_str().unwrap().parse().unwrap();

    let sys_detail = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": sys_run_id }))
            .await,
    );
    assert_eq!(sys_detail["run"]["kind"], "system");
    assert_eq!(sys_detail["run"]["actor_kind"], "system");
    assert!(sys_detail["run"]["session_id"].is_null());

    // agent_run.list returns both runs newest-first with company totals and supports filters.
    let listed = TestApp::ok(app.run(&f.owner, f.company, "agent_run.list", empty()).await);
    assert_eq!(listed["runs"].as_array().unwrap().len(), 2);
    assert_eq!(listed["totals"]["runs_count"], 2);

    let only_sys = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.list", json!({ "kind": "system" }))
            .await,
    );
    assert_eq!(only_sys["runs"].as_array().unwrap().len(), 1);
    assert_eq!(only_sys["runs"][0]["id"], json!(sys_run_id));
}

// ── 2. Revert of a mixed run (categorizations, transfer match, journal entry, existing match) ──

#[tokio::test]
async fn reverts_mixed_run_atomically_through_existing_paths_and_records_revert_run() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;

    // 1. Pre-existing posted journal entry (from a person) that the run will match a bank row against.
    let pre_draft = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "journal.create",
            json!({
                "entry_date": "2026-01-10",
                "memo": "Pre-existing expense",
                "lines": [
                    { "account_id": f.expense_gl, "side": "debit", "amount": 3200 },
                    { "account_id": f.checking_gl, "side": "credit", "amount": 3200 }
                ]
            }),
        )
        .await,
    );
    let pre_je_id: Uuid = pre_draft["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&f.owner, f.company, "journal.post", json!({ "id": pre_je_id }))
            .await,
    );

    // 2. Seed bank transactions:
    //    - Two rows matching an auto-apply rule ("PINECONE") -> categorizations
    //    - A transfer pair between Checking (-10000) and Savings (+10000) -> transfer match
    //    - One row matching the pre-existing journal entry (-3200) -> existing-entry match
    create_auto_apply_rule(&app, &f, "PINECONE", f.expense_gl).await;
    let cat_txn_1 = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-cat-1",
        "2026-01-11",
        "PINECONE PAPER CO",
        -4500,
    )
    .await;
    let cat_txn_2 = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-cat-2",
        "2026-01-12",
        "PINECONE INK SHOP",
        -1800,
    )
    .await;
    let xfer_out = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-xfer-out",
        "2026-01-13",
        "XFER TO SAVINGS",
        -10000,
    )
    .await;
    let xfer_in = seed_bank_txn(
        &app,
        &f,
        f.feed_savings,
        "ext-xfer-in",
        "2026-01-13",
        "XFER FROM CHECKING",
        10000,
    )
    .await;
    let match_txn = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-match-1",
        "2026-01-10",
        "CHECK 101",
        -3200,
    )
    .await;

    // 3. Seed an auto-post recurring journal entry due on 2026-01-15 (standalone journal entry).
    seed_due_recurring_entry(&app, &f, 7500, "2026-01-15").await;

    // Trial balance snapshot BEFORE the mixed run.
    let tb_before = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31" }),
        )
        .await,
    );

    // Execute a mixed system run sharing one `run_id`:
    //   a) automation.autopilot -> confirms transfer match + categorizes 2 rows via auto-apply rule
    //   b) recurring.post_due_auto -> posts 1 standalone journal entry
    //   c) bank_transaction.match -> matches `match_txn` to `pre_je_id`
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    let mixed_run_id = Uuid::now_v7();
    let auto_res = TestApp::ok(
        app.run_in_run(&Actor::System, f.company, "automation.autopilot", empty(), mixed_run_id)
            .await,
    );
    assert_eq!(auto_res["run_id"], json!(mixed_run_id));
    assert_eq!(auto_res["transfers_confirmed"], 1);
    assert_eq!(auto_res["processed"]["auto_applied"], 2);

    let rec_res = TestApp::ok(
        app.run_in_run(
            &Actor::System,
            f.company,
            "recurring.post_due_auto",
            empty(),
            mixed_run_id,
        )
        .await,
    );
    assert_eq!(rec_res["posted"].as_array().unwrap().len(), 1);
    let standalone_je_id: Uuid = rec_res["journal_entry_ids"][0].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run_in_run(
            &Actor::System,
            f.company,
            "bank_transaction.match",
            json!({ "id": match_txn, "journal_entry_id": pre_je_id }),
            mixed_run_id,
        )
        .await,
    );

    // Verify agent_run.get summarizes every change with exact counts and totals.
    let detail = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": mixed_run_id }))
            .await,
    );
    let run = &detail["run"];
    assert_eq!(run["status"], "active");
    assert_eq!(run["counts"]["entries_created"], 4); // 2 cat + 1 transfer + 1 recurring
    assert_eq!(run["counts"]["entries_posted"], 4);
    assert_eq!(run["counts"]["categorizations"], 2);
    assert_eq!(run["counts"]["transfer_matches"], 1);
    assert_eq!(run["counts"]["existing_entry_matches"], 1);
    assert_eq!(run["counts"]["links"], 5); // 2 cat + 2 transfer sides + 1 existing match
    assert_eq!(run["totals"]["posted_debits_cents"], 4500 + 1800 + 10000 + 7500);
    assert_eq!(run["totals"]["posted_credits_cents"], 4500 + 1800 + 10000 + 7500);
    assert_eq!(run["totals"]["categorizations_cents"], 4500 + 1800);
    assert_eq!(run["totals"]["transfer_matches_cents"], 10000);
    assert_eq!(run["totals"]["existing_entry_matches_cents"], 3200);

    let transfer_match_id: Uuid = run["changes"]["transfer_matches"][0]["match_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let transfer_je_id: Uuid = run["changes"]["transfer_matches"][0]["journal_entry_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let cat_je_ids: Vec<Uuid> = run["changes"]["categorizations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["journal_entry_id"].as_str().unwrap().parse().unwrap())
        .collect();

    // Enforce person_only + permissions + confirmed tier on agent_run.revert.
    let (agent, _) = app
        .agent(
            f.company,
            &f.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    assert_eq!(
        code(
            app.run(&agent, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
                .await
        ),
        "person_only"
    );
    let viewer = app.person("Val Viewer").await;
    app.grant(f.company, &viewer, Role::Viewer).await;
    assert_eq!(
        code(
            app.preview(&viewer, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
                .await
        ),
        "forbidden"
    );
    // Commit without confirm_token is refused.
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
                .await
        ),
        "needs_confirmation"
    );

    // Preview shows exact effects and changes nothing in the DB.
    let preview = TestApp::ok(
        app.preview(&f.owner, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
            .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["already_reverted"], false);
    assert_eq!(preview["counts"]["entries_reversed"], 4);
    assert_eq!(preview["counts"]["standalone_entries_reversed"], 1);
    assert_eq!(preview["counts"]["categorizations_unlinked"], 2);
    assert_eq!(preview["counts"]["transfer_matches_unlinked"], 1);
    assert_eq!(preview["counts"]["existing_entry_matches_unlinked"], 1);
    let token = preview["confirm_token"].as_str().unwrap().to_owned();

    // Verify preview rolled back everything.
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": standalone_je_id }))
                .await
        )["journal_entry"]["status"],
        "posted"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": cat_txn_1 }))
                .await
        )["transaction"]["status"],
        "categorized"
    );

    // Commit with the single-use confirm_token.
    app.set_now(app.now() + Duration::minutes(5));
    let committed = TestApp::ok(
        commands::run(
            &app.state,
            &f.owner,
            f.company,
            "agent_run.revert",
            json!({ "id": mixed_run_id }),
            Mode::Commit {
                confirm_token: Some(token.clone()),
            },
        )
        .await,
    );
    assert_eq!(committed["already_reverted"], false);
    assert_eq!(committed["run_id"], json!(mixed_run_id));
    let revert_run_id: Uuid = committed["revert_run_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(revert_run_id, mixed_run_id);
    assert_eq!(committed["counts"]["entries_reversed"], 4);

    // Reusing the exact same confirm_token is refused.
    assert_eq!(
        code(
            commands::run(
                &app.state,
                &f.owner,
                f.company,
                "agent_run.revert",
                json!({ "id": mixed_run_id }),
                Mode::Commit {
                    confirm_token: Some(token),
                },
            )
            .await
        ),
        "bad_confirm_token"
    );

    // Verify every posted entry from the run is now `reversed` with a linked reversal entry (never deleted!).
    for je_id in [standalone_je_id, transfer_je_id, cat_je_ids[0], cat_je_ids[1]] {
        let je = TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": je_id }))
                .await,
        );
        assert_eq!(
            je["journal_entry"]["status"], "reversed",
            "entry {je_id} should be reversed"
        );
        let rev_id: Uuid = je["journal_entry"]["reversed_by_id"].as_str().unwrap().parse().unwrap();
        let rev = TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": rev_id }))
                .await,
        );
        assert_eq!(rev["journal_entry"]["status"], "posted");
        assert_eq!(rev["journal_entry"]["entry_type"], "reversing");
        assert_eq!(rev["journal_entry"]["reversal_of_id"], json!(je_id));
    }

    // Pre-existing journal entry (only matched, not posted by the run) remains `posted`!
    let pre_after = TestApp::ok(
        app.run(&f.owner, f.company, "journal.get", json!({ "id": pre_je_id }))
            .await,
    );
    assert_eq!(pre_after["journal_entry"]["status"], "posted");

    // All 5 bank transactions are back to `pending` with closed posting history preserved (never deleted!).
    for txn_id in [cat_txn_1, cat_txn_2, xfer_out, xfer_in, match_txn] {
        let fetched = TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": txn_id }))
                .await,
        );
        assert_eq!(
            fetched["transaction"]["status"], "pending",
            "txn {txn_id} should be pending"
        );
        assert!(fetched["transaction"]["journal_entry_id"].is_null());
        let postings = fetched["postings"].as_array().unwrap();
        assert_eq!(postings.len(), 1, "durable posting history must be preserved");
        assert_ne!(postings[0]["lifecycle_status"], "active");
    }

    // Transfer match is `ended`.
    let tm_after = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.get", json!({ "id": transfer_match_id }))
            .await,
    );
    assert_eq!(tm_after["match"]["status"], "ended");

    // Trial balance net balances match pre-run state exactly, while gross debit/credit
    // totals preserve both original and linked reversing entries (never deleted).
    let tb_after = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31" }),
        )
        .await,
    );
    let before_balances: std::collections::HashMap<String, i64> = tb_before["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["account_id"].as_str().unwrap().to_owned(),
                a["balance"].as_i64().unwrap(),
            )
        })
        .collect();
    for acct in tb_after["accounts"].as_array().unwrap() {
        let aid = acct["account_id"].as_str().unwrap();
        let expected = before_balances.get(aid).copied().unwrap_or(0);
        assert_eq!(
            acct["balance"].as_i64().unwrap(),
            expected,
            "account {aid} net balance must match pre-run state"
        );
    }
    assert_eq!(tb_after["total_debits"], tb_after["total_credits"]);
    assert!(
        tb_after["total_debits"].as_i64().unwrap() > tb_before["total_debits"].as_i64().unwrap(),
        "gross trial balance totals must grow via linked reversals (never deletes)"
    );

    // Reverting is itself recorded as a run (`kind = "revert"`, `reverts_run_id = mixed_run_id`),
    // and the original run now points to `reverted_by_run_id = revert_run_id`.
    let orig_after = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": mixed_run_id }))
            .await,
    );
    assert_eq!(orig_after["run"]["status"], "reverted");
    assert_eq!(orig_after["run"]["reverted_by_run_id"], json!(revert_run_id));
    assert!(orig_after["run"]["reverted_at"].is_string());

    let rev_run = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": revert_run_id }))
            .await,
    );
    assert_eq!(rev_run["run"]["kind"], "revert");
    assert_eq!(rev_run["run"]["reverts_run_id"], json!(mixed_run_id));
    assert_eq!(rev_run["run"]["actor_kind"], "person");
    assert_eq!(rev_run["run"]["counts"]["entries_reversed"], 4);
    assert!(
        rev_run["run"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["run_id"] == json!(revert_run_id))
    );

    // Trying to revert a revert run is refused.
    assert_eq!(
        code(
            app.preview(&f.owner, f.company, "agent_run.revert", json!({ "id": revert_run_id }))
                .await
        ),
        "cannot_revert_revert_run"
    );

    // ── Idempotent second revert ──────────────────────────────────────────────
    app.set_now(app.now() + Duration::minutes(5));
    let second_preview = TestApp::ok(
        app.preview(&f.owner, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
            .await,
    );
    assert_eq!(second_preview["already_reverted"], true);
    assert_eq!(second_preview["revert_run_id"], json!(revert_run_id));

    let second_commit = TestApp::ok(
        app.confirm(&f.owner, f.company, "agent_run.revert", json!({ "id": mixed_run_id }))
            .await,
    );
    assert_eq!(second_commit["already_reverted"], true);
    assert_eq!(second_commit["revert_run_id"], json!(revert_run_id));

    // Still only 2 runs (the original mixed run + the one revert run); no duplicate revert run created.
    let runs_list = TestApp::ok(app.run(&f.owner, f.company, "agent_run.list", empty()).await);
    assert_eq!(runs_list["runs"].as_array().unwrap().len(), 2);

    // Status filter works (`reverted` vs `active`).
    let reverted_only = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.list", json!({ "status": "reverted" }))
            .await,
    );
    assert_eq!(reverted_only["runs"].as_array().unwrap().len(), 1);
    assert_eq!(reverted_only["runs"][0]["id"], json!(mixed_run_id));
}

// ── 3. Refusal with blockers when anything touched was changed since ─────────

#[tokio::test]
async fn refuses_revert_listing_blockers_when_entry_edited_since_run() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;

    create_auto_apply_rule(&app, &f, "OAKWOOD", f.expense_gl).await;
    let txn1 = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-oak-1",
        "2026-01-11",
        "OAKWOOD HARDWARE",
        -5200,
    )
    .await;
    let txn2 = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-oak-2",
        "2026-01-12",
        "OAKWOOD LUMBER",
        -6300,
    )
    .await;

    let run_res = TestApp::ok(app.run(&Actor::System, f.company, "automation.run", empty()).await);
    let run_id: Uuid = run_res["run_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(run_res["auto_applied"], 2);

    let detail = TestApp::ok(
        app.run(&f.owner, f.company, "agent_run.get", json!({ "id": run_id }))
            .await,
    );
    let je_id_1: Uuid = detail["run"]["changes"]["categorizations"][0]["journal_entry_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Edit one of the run's posted journal entries via `journal.set_contact` AND
    // edit the second bank transaction's memo via `bank_transaction.update`.
    let vendor = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "contact.create",
            json!({ "name": "Oakwood Hardware", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id: Uuid = vendor["contact"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "journal.set_contact",
            json!({ "id": je_id_1, "contact_id": vendor_id }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "bank_transaction.update",
            json!({ "id": txn2, "memo": "Reviewed by bookkeeper" }),
        )
        .await,
    );

    // Preview refuses with `revert_blocked` and lists BOTH blockers.
    let err = app
        .preview(&f.owner, f.company, "agent_run.revert", json!({ "id": run_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "revert_blocked");
    let extra = err.extra().expect("revert_blocked must include structured blockers");
    let blockers = extra["blockers"].as_array().unwrap();
    let blocker_codes: Vec<&str> = blockers.iter().map(|b| b["code"].as_str().unwrap()).collect();
    assert!(
        blocker_codes.contains(&"entry_edited_since_run"),
        "expected entry_edited_since_run in {blockers:?}"
    );
    assert!(
        blocker_codes.contains(&"bank_transaction_changed_since_run"),
        "expected bank_transaction_changed_since_run in {blockers:?}"
    );

    // Nothing in the run was touched or partially reversed.
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": txn1 }))
                .await
        )["transaction"]["status"],
        "categorized"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": txn2 }))
                .await
        )["transaction"]["status"],
        "categorized"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "agent_run.get", json!({ "id": run_id }))
                .await
        )["run"]["status"],
        "active"
    );
}

#[tokio::test]
async fn refuses_revert_when_period_is_closed_or_later_application_exists() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;

    // ── Part A: Closed period blocker ────────────────────────────────────────
    create_auto_apply_rule(&app, &f, "BIRCH", f.expense_gl).await;
    let birch_txn = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-birch-1",
        "2026-01-14",
        "BIRCH COFFEE",
        -1900,
    )
    .await;
    let run_res = TestApp::ok(app.run(&Actor::System, f.company, "automation.run", empty()).await);
    let closed_run_id: Uuid = run_res["run_id"].as_str().unwrap().parse().unwrap();

    // Reconcile the feed-backed cash account through Jan 31 so January period can close.
    reconcile_all_through(&app, &f, f.checking_gl, "2026-01-31").await;
    let periods_list = TestApp::ok(app.run(&f.owner, f.company, "period.list", empty()).await);
    let jan_period_id: Uuid = periods_list["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(
        app.run(&f.owner, f.company, "period.close", json!({ "id": jan_period_id }))
            .await,
    );

    let err = app
        .preview(&f.owner, f.company, "agent_run.revert", json!({ "id": closed_run_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "revert_blocked");
    let blockers = err.extra().unwrap()["blockers"].as_array().unwrap();
    assert!(
        blockers.iter().any(|b| b["code"] == "period_closed"),
        "expected period_closed blocker, got {blockers:?}"
    );
    // Bank transaction remains categorized.
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": birch_txn }))
                .await
        )["transaction"]["status"],
        "categorized"
    );

    // ── Part B: Later application blocker (invoice posted in run, then payment applied) ──
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap());
    let customer = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "contact.create",
            json!({ "name": "Maple Retail LLC", "contact_type": "customer" }),
        )
        .await,
    );
    let customer_id: Uuid = customer["contact"]["id"].as_str().unwrap().parse().unwrap();

    // Configure AR account setting for invoice posting.
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "settings.update",
            json!({ "ar_account_id": f.ar_gl }),
        )
        .await,
    );

    // Create an active billing plan with auto_post_due_invoices = true and generate a due schedule.
    let plan = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "billing_plan.create",
            json!({
                "contact_id": customer_id,
                "name": "Monthly Retainer",
                "effective_start": "2026-02-01",
                "revenue_account_id": f.revenue_gl,
                "auto_post_due_invoices": true,
                "segments": [
                    {
                        "line_description": "Advisory Retainer",
                        "amount_cents": 50000,
                        "frequency": "monthly",
                        "start_date": "2026-02-01",
                        "billing_day": 1
                    }
                ]
            }),
        )
        .await,
    );
    let plan_id: Uuid = plan["billing_plan"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );

    // System worker posts the due invoice in a system run.
    let post_due = TestApp::ok(
        app.run(&Actor::System, f.company, "billing_plan.post_due", empty())
            .await,
    );
    let inv_run_id: Uuid = post_due["run_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(post_due["posted_count"], 1);
    let inv_list = TestApp::ok(app.run(&f.owner, f.company, "invoice.list", empty()).await);
    let inv_id: Uuid = inv_list["invoices"][0]["id"].as_str().unwrap().parse().unwrap();

    // Later, a person records & applies a customer payment to that invoice.
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "payment.apply",
            json!({
                "contact_id": customer_id,
                "received_at": "2026-02-12",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 50000 }]
            }),
        )
        .await,
    );

    let app_err = app
        .preview(&f.owner, f.company, "agent_run.revert", json!({ "id": inv_run_id }))
        .await
        .unwrap_err();
    assert_eq!(app_err.code(), "revert_blocked");
    let app_blockers = app_err.extra().unwrap()["blockers"].as_array().unwrap();
    assert!(
        app_blockers.iter().any(|b| b["code"] == "later_application"),
        "expected later_application blocker, got {app_blockers:?}"
    );
}

// ── 4. Row-Level Security (RLS) isolation across companies ───────────────────

#[tokio::test]
async fn agent_runs_enforce_company_rls_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f_a = setup_fixture(&app).await;
    let company_b = app.company(&f_a.owner).await;
    app.open_books(&f_a.owner, company_b, "2026-01-01").await;

    // Create a system run in Company A.
    create_auto_apply_rule(&app, &f_a, "WILLOW", f_a.expense_gl).await;
    seed_bank_txn(
        &app,
        &f_a,
        f_a.feed_checking,
        "ext-willow-1",
        "2026-01-12",
        "WILLOW PRINT",
        -2400,
    )
    .await;
    let run_a_res = TestApp::ok(app.run(&Actor::System, f_a.company, "automation.run", empty()).await);
    let run_a_id: Uuid = run_a_res["run_id"].as_str().unwrap().parse().unwrap();

    // Create an agent session in Company B.
    let (agent_b, _) = app
        .agent(company_b, &f_a.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let sess_b = TestApp::ok(
        app.run(&agent_b, company_b, "agent_session.open", json!({ "agent": "codex" }))
            .await,
    );
    let sess_b_id: Uuid = sess_b["session"]["id"].as_str().unwrap().parse().unwrap();

    // Company B cannot see, get, or revert Company A's run.
    let list_b = TestApp::ok(app.run(&f_a.owner, company_b, "agent_run.list", empty()).await);
    let b_ids: Vec<&str> = list_b["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(!b_ids.contains(&run_a_id.to_string().as_str()));
    assert_eq!(
        code(
            app.run(&f_a.owner, company_b, "agent_run.get", json!({ "id": run_a_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.preview(&f_a.owner, company_b, "agent_run.revert", json!({ "id": run_a_id }))
                .await
        ),
        "not_found"
    );

    // An agent on Company A cannot bind Company B's session id as its run_id.
    let (agent_a, _) = app
        .agent(f_a.company, &f_a.owner, &[Permission::Read, Permission::Prepare])
        .await;
    assert_eq!(
        code(
            app.run_in_run(
                &agent_a,
                f_a.company,
                "contact.create",
                json!({ "name": "Cross Tenant", "contact_type": "vendor" }),
                sess_b_id
            )
            .await
        ),
        "not_found"
    );

    // Unscoped transaction sees zero agent_runs rows (forced RLS).
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_runs")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap();
    assert_eq!(count, 0);
    unscoped.rollback().await.unwrap();

    // Sanity check: events table in unscoped tx also returns 0.
    let mut tx_a = app.store.begin(f_a.company).await.unwrap();
    let evs_a = events::list(&mut tx_a, events::ListEventsFilter::default())
        .await
        .unwrap();
    assert!(evs_a.events.iter().any(|e| e.run_id == Some(run_a_id)));
    tx_a.rollback().await.unwrap();
}

// ── 5. Revert of an agent-session run (inventory adjustment + bank match) ────

#[tokio::test]
async fn reverts_agent_session_run_including_inventory_and_existing_entry_match() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;

    // Setup default inventory accounts and one inventory item.
    TestApp::ok(
        app.run(&f.owner, f.company, "inventory_item.setup_accounts", empty())
            .await,
    );
    let item = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "inventory_item.create",
            json!({ "name": "Cedar Widget", "sku": "CW-100", "default_cost_cents": 1500 }),
        )
        .await,
    );
    let item_id: Uuid = item["item"]["id"].as_str().unwrap().parse().unwrap();

    // Seed a pre-existing posted entry + pending bank row for the agent to match.
    let pre_draft = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "journal.create",
            json!({
                "entry_date": "2026-01-14",
                "memo": "Pre-existing supply purchase",
                "lines": [
                    { "account_id": f.expense_gl, "side": "debit", "amount": 2100 },
                    { "account_id": f.checking_gl, "side": "credit", "amount": 2100 }
                ]
            }),
        )
        .await,
    );
    let pre_je_id: Uuid = pre_draft["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&f.owner, f.company, "journal.post", json!({ "id": pre_je_id }))
            .await,
    );
    let match_txn = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-sess-match",
        "2026-01-14",
        "SUPPLY CO",
        -2100,
    )
    .await;

    // Agent opens a session and executes both a stock adjustment (posts GL entry + movement)
    // and an existing-entry bank match under that session's run_id.
    let (agent, _) = app
        .agent(
            f.company,
            &f.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let sess = TestApp::ok(
        app.run(
            &agent,
            f.company,
            "agent_session.open",
            json!({ "agent": "gemini", "client": "connector" }),
        )
        .await,
    );
    let session_id: Uuid = sess["session"]["id"].as_str().unwrap().parse().unwrap();

    let adj = TestApp::ok(
        app.run_in_run(
            &agent,
            f.company,
            "inventory_item.adjust",
            json!({
                "item_id": item_id,
                "quantity_delta": "4",
                "unit_cost_cents": 1500,
                "reason": "Found shelf stock during count",
                "occurred_on": "2026-01-15"
            }),
            session_id,
        )
        .await,
    );
    let adj_je_id: Uuid = adj["journal_entry_id"].as_str().unwrap().parse().unwrap();

    TestApp::ok(
        app.run_in_run(
            &agent,
            f.company,
            "bank_transaction.match",
            json!({ "id": match_txn, "journal_entry_id": pre_je_id }),
            session_id,
        )
        .await,
    );

    // Verify stock on hand is 4 before revert.
    let on_hand_before = TestApp::ok(
        app.run(&f.owner, f.company, "inventory_item.get", json!({ "id": item_id }))
            .await,
    );
    assert_eq!(on_hand_before["on_hand"]["quantity"], "4");

    // Person previews and commits revert of the agent session run.
    let reverted = TestApp::ok(
        app.confirm(&f.owner, f.company, "agent_run.revert", json!({ "id": session_id }))
            .await,
    );
    assert_eq!(reverted["already_reverted"], false);
    assert_eq!(reverted["counts"]["entries_reversed"], 1);
    assert_eq!(reverted["counts"]["existing_entry_matches_unlinked"], 1);

    // Adjustment journal entry is reversed, stock on hand is back to 0 (via reversal movement),
    // matched bank row is back to pending, and pre-existing journal entry stays posted.
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": adj_je_id }))
                .await
        )["journal_entry"]["status"],
        "reversed"
    );
    let on_hand_after = TestApp::ok(
        app.run(&f.owner, f.company, "inventory_item.get", json!({ "id": item_id }))
            .await,
    );
    assert_eq!(on_hand_after["on_hand"]["quantity"], "0");
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": match_txn }))
                .await
        )["transaction"]["status"],
        "pending"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": pre_je_id }))
                .await
        )["journal_entry"]["status"],
        "posted"
    );
}

// ── Review: run ownership and idempotent replays ──

#[tokio::test]
async fn another_agent_key_cannot_write_into_a_run_it_does_not_own() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;
    let (agent_a, _) = app
        .agent(f.company, &f.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let (agent_b, _) = app
        .agent(f.company, &f.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let opened = TestApp::ok(
        app.run(&agent_a, f.company, "agent_session.open", json!({ "agent": "claude" }))
            .await,
    );
    let session_id: Uuid = opened["session"]["id"].as_str().unwrap().parse().unwrap();

    assert_eq!(
        code(
            app.run_in_run(
                &agent_b,
                f.company,
                "contact.create",
                json!({ "name": "Juniper Hauling", "contact_type": "vendor" }),
                session_id,
            )
            .await
        ),
        "run_not_owned"
    );
    TestApp::ok(
        app.run_in_run(
            &agent_a,
            f.company,
            "contact.create",
            json!({ "name": "Juniper Hauling", "contact_type": "vendor" }),
            session_id,
        )
        .await,
    );
}

#[tokio::test]
async fn idempotent_replay_keeps_the_run_id() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let f = setup_fixture(&app).await;
    let (agent, raw_key) = app
        .agent(f.company, &f.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let opened = TestApp::ok(
        app.run(&agent, f.company, "agent_session.open", json!({ "agent": "claude" }))
            .await,
    );
    let session_id: Uuid = opened["session"]["id"].as_str().unwrap().parse().unwrap();
    let body = json!({
        "input": { "name": "Bramble Freight", "contact_type": "vendor" },
        "run_id": session_id,
        "idempotency_key": "review-285-replay"
    });

    let (st1, first) = rest_command(&app, &raw_key, f.company, "contact.create", body.clone(), None).await;
    assert_eq!(st1, StatusCode::OK, "{first}");
    assert_eq!(first["run_id"], json!(session_id));

    let (st2, replay) = rest_command(&app, &raw_key, f.company, "contact.create", body, None).await;
    assert_eq!(st2, StatusCode::OK, "{replay}");
    assert_eq!(replay["run_id"], json!(session_id), "{replay}");
    assert_eq!(replay["contact"]["id"], first["contact"]["id"], "{replay}");
}

// ── Issue #286 Part 1: Automatic agent run IDs, implicit daily runs, and run_closed ──

#[tokio::test]
async fn agent_write_with_no_run_id_gets_implicit_daily_run_and_is_revertible() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let day1 = Utc.with_ymd_and_hms(2026, 5, 10, 14, 0, 0).unwrap();
    app.set_now(day1);
    let f = setup_fixture(&app).await;

    // Setup inventory + a pre-existing posted entry + pending bank row so the
    // agent's writes without a run_id produce revertible ledger changes.
    TestApp::ok(
        app.run(&f.owner, f.company, "inventory_item.setup_accounts", empty())
            .await,
    );
    let item = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "inventory_item.create",
            json!({ "name": "Birch Bracket", "sku": "BB-286", "default_cost_cents": 1200 }),
        )
        .await,
    );
    let item_id: Uuid = item["item"]["id"].as_str().unwrap().parse().unwrap();

    let pre_draft = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "journal.create",
            json!({
                "entry_date": "2026-05-09",
                "memo": "Pre-existing shop supplies",
                "lines": [
                    { "account_id": f.expense_gl, "side": "debit", "amount": 3400 },
                    { "account_id": f.checking_gl, "side": "credit", "amount": 3400 }
                ]
            }),
        )
        .await,
    );
    let pre_je_id: Uuid = pre_draft["journal_entry"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&f.owner, f.company, "journal.post", json!({ "id": pre_je_id }))
            .await,
    );
    let match_txn = seed_bank_txn(
        &app,
        &f,
        f.feed_checking,
        "ext-implicit-match",
        "2026-05-09",
        "BIRCH SHOP",
        -3400,
    )
    .await;

    let (agent_a, raw_key_a) = app
        .agent(
            f.company,
            &f.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (agent_b, _) = app
        .agent(
            f.company,
            &f.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let key_a_id = match agent_a {
        Actor::Agent { key_id, .. } => key_id,
        _ => unreachable!(),
    };
    let key_b_id = match agent_b {
        Actor::Agent { key_id, .. } => key_id,
        _ => unreachable!(),
    };

    // 1. Agent A writes WITHOUT any run_id and WITHOUT opening a session:
    //    gets an implicit daily run for key A on 2026-05-10.
    let adj = TestApp::ok(
        app.run(
            &agent_a,
            f.company,
            "inventory_item.adjust",
            json!({
                "item_id": item_id,
                "quantity_delta": "3",
                "unit_cost_cents": 1200,
                "reason": "Count adjustment without explicit run_id",
                "occurred_on": "2026-05-10"
            }),
        )
        .await,
    );
    let implicit_run_a_day1: Uuid = adj["run_id"]
        .as_str()
        .expect("agent write without run_id must receive an implicit run_id")
        .parse()
        .unwrap();
    let adj_je_id: Uuid = adj["journal_entry_id"].as_str().unwrap().parse().unwrap();

    // Second write by Agent A on the same UTC day (also without run_id) joins the SAME implicit run.
    let matched = TestApp::ok(
        app.run(
            &agent_a,
            f.company,
            "bank_transaction.match",
            json!({ "id": match_txn, "journal_entry_id": pre_je_id }),
        )
        .await,
    );
    assert_eq!(matched["run_id"], json!(implicit_run_a_day1));

    // Verify the implicit run metadata via agent_run.get and agent_run.list.
    let run_a_detail = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "agent_run.get",
            json!({ "id": implicit_run_a_day1 }),
        )
        .await,
    );
    assert_eq!(run_a_detail["run"]["kind"], "agent_implicit");
    assert_eq!(run_a_detail["run"]["actor_kind"], "agent");
    assert_eq!(run_a_detail["run"]["actor_id"], json!(key_a_id));
    assert_eq!(run_a_detail["run"]["implicit_date"], "2026-05-10");
    assert!(run_a_detail["run"]["session_id"].is_null());

    // 2. Two keys NEVER share an implicit run on the same UTC day.
    let b_write = TestApp::ok(
        app.run(
            &agent_b,
            f.company,
            "contact.create",
            json!({ "name": "Cedar Courier", "contact_type": "vendor" }),
        )
        .await,
    );
    let implicit_run_b_day1: Uuid = b_write["run_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(implicit_run_b_day1, implicit_run_a_day1);

    let run_b_detail = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "agent_run.get",
            json!({ "id": implicit_run_b_day1 }),
        )
        .await,
    );
    assert_eq!(run_b_detail["run"]["kind"], "agent_implicit");
    assert_eq!(run_b_detail["run"]["actor_id"], json!(key_b_id));

    // Key B cannot explicitly write into Key A's implicit run.
    assert_eq!(
        code(
            app.run_in_run(
                &agent_b,
                f.company,
                "contact.create",
                json!({ "name": "Hijack Attempt", "contact_type": "vendor" }),
                implicit_run_a_day1,
            )
            .await
        ),
        "run_not_owned"
    );

    // 3. The implicit run from Agent A (made with no run_id) is fully revertible via agent_run.revert.
    let reverted = TestApp::ok(
        app.confirm(
            &f.owner,
            f.company,
            "agent_run.revert",
            json!({ "id": implicit_run_a_day1 }),
        )
        .await,
    );
    assert_eq!(reverted["already_reverted"], false);
    assert_eq!(reverted["counts"]["entries_reversed"], 1);
    assert_eq!(reverted["counts"]["existing_entry_matches_unlinked"], 1);
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": adj_je_id }))
                .await
        )["journal_entry"]["status"],
        "reversed"
    );
    assert_eq!(
        TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": match_txn }))
                .await
        )["transaction"]["status"],
        "pending"
    );

    // Supplying the reverted implicit run explicitly is refused with run_reverted.
    assert_eq!(
        code(
            app.run_in_run(
                &agent_a,
                f.company,
                "contact.create",
                json!({ "name": "After Revert Explicit", "contact_type": "vendor" }),
                implicit_run_a_day1,
            )
            .await
        ),
        "run_reverted"
    );

    // 4. A new UTC day starts a new implicit run for the same key.
    let day2 = Utc.with_ymd_and_hms(2026, 5, 11, 0, 5, 0).unwrap();
    app.set_now(day2);
    let (st_day2, a_day2) = rest_command(
        &app,
        &raw_key_a,
        f.company,
        "contact.create",
        json!({ "input": { "name": "Day Two Vendor", "contact_type": "vendor" } }),
        None,
    )
    .await;
    assert_eq!(st_day2, StatusCode::OK, "{a_day2}");
    let implicit_run_a_day2: Uuid = a_day2["run_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(implicit_run_a_day2, implicit_run_a_day1);

    let day2_detail = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "agent_run.get",
            json!({ "id": implicit_run_a_day2 }),
        )
        .await,
    );
    assert_eq!(day2_detail["run"]["kind"], "agent_implicit");
    assert_eq!(day2_detail["run"]["implicit_date"], "2026-05-11");

    // 5. When the key HAS an open agent session, writes with no run_id bind to that session's run.
    let opened = TestApp::ok(
        app.run(&agent_a, f.company, "agent_session.open", json!({ "agent": "claude" }))
            .await,
    );
    let session_id: Uuid = opened["session"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(opened["run_id"], json!(session_id));

    let in_open_session = TestApp::ok(
        app.run(
            &agent_a,
            f.company,
            "contact.create",
            json!({ "name": "Auto-Bound Session Vendor", "contact_type": "vendor" }),
        )
        .await,
    );
    assert_eq!(in_open_session["run_id"], json!(session_id));

    // Agent B does NOT bind to Agent A's open session; Agent B gets its own day-2 implicit run.
    let b_day2 = TestApp::ok(
        app.run(
            &agent_b,
            f.company,
            "contact.create",
            json!({ "name": "Key B Day Two", "contact_type": "vendor" }),
        )
        .await,
    );
    let implicit_run_b_day2: Uuid = b_day2["run_id"].as_str().unwrap().parse().unwrap();
    assert_ne!(implicit_run_b_day2, session_id);
    assert_ne!(implicit_run_b_day2, implicit_run_a_day2);
    assert_ne!(implicit_run_b_day2, implicit_run_b_day1);

    // 6. Ending the session:
    //    - Explicit writes supplying the ended session's run_id are refused with `run_closed`.
    //    - Writes without a run_id fall back to the key's day-2 implicit run.
    let ended = TestApp::ok(
        app.run(
            &agent_a,
            f.company,
            "agent_session.checkpoint",
            json!({ "id": session_id, "summary": "Finished work", "ended": true }),
        )
        .await,
    );
    assert_eq!(ended["session"]["status"], "ended");
    assert_eq!(ended["run_id"], json!(session_id));

    assert_eq!(
        code(
            app.run_in_run(
                &agent_a,
                f.company,
                "contact.create",
                json!({ "name": "Into Closed Session", "contact_type": "vendor" }),
                session_id,
            )
            .await
        ),
        "run_closed"
    );

    let after_end = TestApp::ok(
        app.run(
            &agent_a,
            f.company,
            "contact.create",
            json!({ "name": "After Session Ended", "contact_type": "vendor" }),
        )
        .await,
    );
    assert_eq!(after_end["run_id"], json!(implicit_run_a_day2));

    // Read commands by an agent without a run_id do not attach a run_id.
    let read_res = TestApp::ok(app.run(&agent_a, f.company, "contact.list", empty()).await);
    assert!(read_res.get("run_id").is_none());
}
