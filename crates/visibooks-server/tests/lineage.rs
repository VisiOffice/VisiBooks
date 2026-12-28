mod common;

use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::http::Request;
use base64::Engine;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};
use visibooks_server::commands::{self, Mode};
use visibooks_server::confirm::ConfirmKey;
use visibooks_server::{Actor, AppState};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{Store, import, new_id};

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_accounts(app: &TestApp, owner: &Actor, company: Uuid) -> (Uuid, Uuid, Uuid) {
    let bank = create_account(
        app,
        owner,
        company,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        app,
        owner,
        company,
        json!({ "number": "6100", "name": "Office Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let rent = create_account(
        app,
        owner,
        company,
        json!({ "number": "6200", "name": "Rent Expense", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;
    (bank, expense, rent)
}

#[allow(clippy::too_many_arguments)]
async fn create_and_post_manual(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    date: &str,
    memo: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> (Uuid, Value) {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount, "memo": "debit line" },
                    { "account_id": credit_acct, "side": "credit", "amount": amount, "memo": "credit line" },
                ]
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    (id, posted["journal_entry"].clone())
}

fn actor_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        Actor::Agent { key_id, .. } => *key_id,
        Actor::System => panic!("expected person or agent"),
    }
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
async fn subject_validation_rejects_missing_ambiguous_and_bank_transaction_subjects() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;

    let a = Uuid::now_v7();
    let b = Uuid::now_v7();

    assert_eq!(
        code(app.run(&owner, co, "ledger.lineage", empty()).await),
        "invalid_lineage_subject"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "ledger.lineage",
                json!({ "journal_entry_id": a, "journal_line_id": b })
            )
            .await
        ),
        "invalid_lineage_subject"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "ledger.lineage", json!({ "bank_transaction_id": a }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "ledger.lineage",
                json!({ "journal_entry_id": a, "bank_transaction_id": b })
            )
            .await
        ),
        "invalid_lineage_subject"
    );
    assert_eq!(
        code(app.run(&owner, co, "ledger.lineage", json!({ "unknown": a })).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": a }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "ledger.lineage", json!({ "journal_line_id": b }))
                .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn manual_entry_and_journal_line_lineage_is_complete_and_emits_no_events() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Alice Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;

    let (entry_id, entry_json) =
        create_and_post_manual(&app, &owner, co, "2026-01-10", "Paper", expense, bank, 5_000).await;

    let events_before = TestApp::ok(app.run(&owner, co, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    let res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": entry_id }))
            .await,
    );

    assert_eq!(res["subject"], json!({ "type": "journal_entry", "id": entry_id }));
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["missing"], json!([]));
    assert!(res.get("accounting").is_none());

    assert_eq!(res["lifecycle"]["status"], "active");
    assert_eq!(res["lifecycle"]["entry_status"], "posted");
    assert!(res["lifecycle"]["posted_at"].is_string());

    assert_eq!(res["origin"]["status"], "known");
    assert_eq!(res["origin"]["records"][0]["relationship"], "entered_manually");
    assert_eq!(res["origin"]["records"][0]["record"]["type"], "manual_entry");

    assert_eq!(res["authorization"]["status"], "not_applicable");
    assert_eq!(res["authorization"]["records"], json!([]));
    assert_eq!(res["rule"]["status"], "not_applicable");
    assert_eq!(res["rule"]["records"], json!([]));

    assert_eq!(res["actor"]["status"], "known");
    let actors = res["actor"]["records"].as_array().unwrap();
    assert!(
        actors
            .iter()
            .any(|a| a["type"] == "person" && a["id"] == actor_id(&owner).to_string())
    );

    let evs = res["evidence"]["events"].as_array().unwrap();
    assert!(
        evs.iter()
            .any(|e| e["kind"] == "journal.created" && e["payload"]["source"] == "manual")
    );
    assert!(evs.iter().any(|e| e["kind"] == "journal.posted"
        && e["payload"]["source"] == "manual"
        && e["payload"]["kind"] == "normal"));
    assert_eq!(res["evidence"]["posting_links"], json!([]));

    // Ported Rails spec: resolves a journal line without losing its entry-level provenance.
    let lines = entry_json["lines"].as_array().unwrap();
    let expense_line = lines.iter().find(|l| l["account_id"] == expense.to_string()).unwrap();
    let line_id = Uuid::parse_str(expense_line["id"].as_str().unwrap()).unwrap();

    let line_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_line_id": line_id }))
            .await,
    );
    assert_eq!(line_res["subject"], json!({ "type": "journal_line", "id": line_id }));
    assert_eq!(line_res["lineage_status"], "complete");
    assert_eq!(
        line_res["accounting"]["journal_entry"],
        json!({ "type": "journal_entry", "id": entry_id })
    );
    assert_eq!(line_res["accounting"]["account"]["type"], "account");
    assert_eq!(line_res["accounting"]["account"]["id"], expense.to_string());
    assert_eq!(line_res["accounting"]["debit"], 5_000);
    assert_eq!(line_res["accounting"]["credit"], 0);
    assert_eq!(line_res["accounting"]["memo"], "debit line");
    assert_eq!(line_res["origin"]["records"][0]["relationship"], "entered_manually");

    let events_after = TestApp::ok(app.run(&owner, co, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after, "read command must emit no events");
}

#[tokio::test]
async fn csv_import_entry_lineage_links_upload_and_events() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("CSV Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (_bank, _expense, _) = setup_accounts(&app, &owner, co).await;

    let csv = "date,account,debit,credit,memo\n\
               2026-01-12,6100,125.00,,Bulk paper\n\
               2026-01-12,1010,,125.00,Bulk paper\n";
    let content_base64 = base64::engine::general_purpose::STANDARD.encode(csv.as_bytes());

    let preview = TestApp::ok(
        app.run(
            &owner,
            co,
            "csv_import.preview",
            json!({ "filename": "january.csv", "content_base64": content_base64 }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(preview["csv_upload_id"].as_str().unwrap()).unwrap();

    let confirmed = TestApp::ok(
        app.run(&owner, co, "csv_import.confirm", json!({ "id": upload_id }))
            .await,
    );
    let entry_id = Uuid::parse_str(confirmed["journal_entries"][0]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, co, "journal.post", json!({ "id": entry_id })).await);

    let res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": entry_id }))
            .await,
    );
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["missing"], json!([]));
    assert_eq!(res["origin"]["status"], "known");
    assert_eq!(res["origin"]["records"][0]["relationship"], "imported_from");
    assert_eq!(res["origin"]["records"][0]["record"]["type"], "csv_upload");
    assert_eq!(res["origin"]["records"][0]["record"]["id"], upload_id.to_string());
    assert_eq!(res["origin"]["records"][0]["record"]["name"], "january.csv");
    assert!(res["origin"]["records"][0]["sha256"].is_string());
    assert_eq!(res["authorization"]["status"], "not_applicable");
    assert_eq!(res["rule"]["status"], "not_applicable");

    let evs = res["evidence"]["events"].as_array().unwrap();
    assert!(
        evs.iter()
            .any(|e| e["kind"] == "journal.created" && e["payload"]["csv_filename"] == "january.csv")
    );
    assert!(evs.iter().any(|e| e["kind"] == "csv_import.confirmed"));
    assert!(
        evs.iter()
            .any(|e| e["kind"] == "journal.posted" && e["payload"]["csv_upload_id"] == upload_id.to_string())
    );
}

#[tokio::test]
async fn recurring_rule_entry_and_its_reversal_report_rule_version_and_links() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Recurring Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, _, rent) = setup_accounts(&app, &owner, co).await;

    let rec = TestApp::ok(
        app.run(
            &owner,
            co,
            "recurring.create",
            json!({
                "name": "Monthly Rent",
                "frequency": "monthly",
                "posting_day": 1,
                "start_date": "2026-01-01",
                "schedule_horizon_months": 3,
                "lines": [
                    { "account_id": rent, "side": "debit", "amount": 200_000 },
                    { "account_id": bank, "side": "credit", "amount": 200_000 }
                ]
            }),
        )
        .await,
    );
    let recurring_id = Uuid::parse_str(rec["recurring_entry"]["id"].as_str().unwrap()).unwrap();
    let scheduled_id = Uuid::parse_str(rec["recurring_entry"]["scheduled_entries"][0]["id"].as_str().unwrap()).unwrap();

    let posted = TestApp::ok(
        app.run(&owner, co, "recurring.post_scheduled", json!({ "id": scheduled_id }))
            .await,
    );
    let entry_id = Uuid::parse_str(posted["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let version_id = Uuid::parse_str(posted["rule_version"]["id"].as_str().unwrap()).unwrap();

    let res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": entry_id }))
            .await,
    );
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["missing"], json!([]));
    assert_eq!(res["origin"]["status"], "known");
    assert_eq!(res["origin"]["records"][0]["relationship"], "posted_as");
    assert_eq!(res["origin"]["records"][0]["record"]["type"], "scheduled_entry");
    assert_eq!(res["origin"]["records"][0]["record"]["id"], scheduled_id.to_string());
    assert_eq!(res["origin"]["records"][0]["rule_version"], 1);

    assert_eq!(res["rule"]["status"], "known");
    assert_eq!(res["rule"]["records"][0]["relationship"], "scheduled_by");
    assert_eq!(res["rule"]["records"][0]["record"]["type"], "recurring_journal_entry");
    assert_eq!(res["rule"]["records"][0]["record"]["id"], recurring_id.to_string());
    assert_eq!(res["rule"]["records"][0]["record"]["name"], "Monthly Rent");
    assert_eq!(res["rule"]["records"][0]["version"], 1);
    assert_eq!(
        res["rule"]["records"][0]["version_record"]["type"],
        "recurring_rule_version"
    );
    assert_eq!(
        res["rule"]["records"][0]["version_record"]["id"],
        version_id.to_string()
    );
    assert_eq!(
        res["rule"]["records"][0]["definition_sha256"].as_str().unwrap().len(),
        64
    );
    assert!(res["rule"]["records"][0]["snapshot"].is_object());
    assert_eq!(res["authorization"]["status"], "not_applicable");

    let evs = res["evidence"]["events"].as_array().unwrap();
    assert!(evs.iter().any(|e| {
        e["kind"] == "journal.posted"
            && e["payload"]["recurring_entry_id"] == recurring_id.to_string()
            && e["payload"]["rule_version"] == 1
    }));
    assert!(evs.iter().any(|e| e["kind"] == "recurring.entry_posted"));

    // Reversing a rule-sourced entry must not falsely flag a missing rule on the reversal entry.
    let reversed = TestApp::ok(
        app.confirm(&owner, co, "journal.reverse", json!({ "id": entry_id }))
            .await,
    );
    let reversal_id = Uuid::parse_str(reversed["reversal"]["id"].as_str().unwrap()).unwrap();

    let rev_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": reversal_id }))
            .await,
    );
    assert_eq!(rev_res["lineage_status"], "complete");
    assert_eq!(rev_res["rule"]["status"], "not_applicable");
    assert_eq!(rev_res["origin"]["records"][0]["relationship"], "reversal_of");
    assert_eq!(rev_res["origin"]["records"][0]["record"]["id"], entry_id.to_string());
}

#[tokio::test]
async fn opening_balance_lineage_tracks_boundary_versions_and_post_posting_correction() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("OB Owner").await;
    let co = app.company(&owner).await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;

    let ob1 = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": bank, "debit": 100_000, "credit": 0 }]
            }),
        )
        .await,
    );
    let ob1_entry_id = Uuid::parse_str(ob1["opening_entry"]["id"].as_str().unwrap()).unwrap();
    let v1_id = Uuid::parse_str(ob1["active_version"]["id"].as_str().unwrap()).unwrap();

    // Supersede in-place before any other entry posts -> same opening entry has v1 superseded + v2 active.
    let ob2 = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": bank, "debit": 150_000, "credit": 0 }]
            }),
        )
        .await,
    );
    let v2_id = Uuid::parse_str(ob2["active_version"]["id"].as_str().unwrap()).unwrap();

    let res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": ob1_entry_id }),
        )
        .await,
    );
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["lifecycle"]["status"], "active");
    let origins = res["origin"]["records"].as_array().unwrap();
    assert_eq!(origins.len(), 2);
    assert_eq!(origins[0]["relationship"], "opening_boundary");
    assert_eq!(origins[0]["record"]["id"], v1_id.to_string());
    assert_eq!(origins[0]["lifecycle_status"], "superseded");
    assert_eq!(origins[0]["boundary"]["version_number"], 1);
    assert_eq!(origins[1]["record"]["id"], v2_id.to_string());
    assert_eq!(origins[1]["lifecycle_status"], "active");
    assert_eq!(origins[1]["boundary"]["version_number"], 2);
    assert_eq!(origins[1]["boundary"]["supersedes_id"], v1_id.to_string());

    // Post another entry, then correct opening balances via linked reversal (v3).
    create_and_post_manual(&app, &owner, co, "2026-01-10", "Supplies", expense, bank, 5_000).await;
    let ob3 = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": bank, "debit": 175_000, "credit": 0 }]
            }),
        )
        .await,
    );
    let ob3_entry_id = Uuid::parse_str(ob3["opening_entry"]["id"].as_str().unwrap()).unwrap();
    let ob_rev_id = Uuid::parse_str(ob3["reversal_entry"]["id"].as_str().unwrap()).unwrap();

    let old_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": ob1_entry_id }),
        )
        .await,
    );
    assert_eq!(old_res["lifecycle"]["status"], "reversed");
    assert_eq!(old_res["lifecycle"]["reversed_by_id"], ob_rev_id.to_string());

    let new_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": ob3_entry_id }),
        )
        .await,
    );
    assert_eq!(new_res["lineage_status"], "complete");
    assert_eq!(new_res["origin"]["records"][0]["boundary"]["version_number"], 3);
    assert_eq!(new_res["origin"]["records"][0]["lifecycle_status"], "active");
}

#[tokio::test]
async fn proposal_approved_entry_lineage_reports_proposal_decision_and_actors() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Approver Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;
    let (agent, _) = app.agent(co, &owner, &[Permission::Read, Permission::Prepare]).await;

    let proposed = TestApp::ok(
        app.run(
            &agent,
            co,
            "proposal.create",
            json!({
                "kind": "journal_entry",
                "title": "Accrue supplies",
                "rationale": "Monthly office supplies accrual from vendor receipt.",
                "payload": {
                    "entry_date": "2026-01-14",
                    "memo": "Office supplies accrual",
                    "lines": [
                        { "account_id": expense, "side": "debit", "amount": 8_000 },
                        { "account_id": bank, "side": "credit", "amount": 8_000 }
                    ]
                }
            }),
        )
        .await,
    );
    let proposal_id = Uuid::parse_str(proposed["proposal"]["id"].as_str().unwrap()).unwrap();

    let approved = TestApp::ok(
        app.run(&owner, co, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    let entry_id = Uuid::parse_str(approved["proposal"]["result"]["journal_entry_id"].as_str().unwrap()).unwrap();

    let res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": entry_id }))
            .await,
    );
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["missing"], json!([]));

    assert_eq!(res["origin"]["status"], "known");
    assert_eq!(res["origin"]["records"][0]["relationship"], "approved_from_proposal");
    assert_eq!(res["origin"]["records"][0]["record"]["type"], "agent_proposal");
    assert_eq!(res["origin"]["records"][0]["record"]["id"], proposal_id.to_string());
    assert_eq!(res["origin"]["records"][0]["record"]["name"], "Accrue supplies");
    assert_eq!(res["origin"]["records"][0]["proposed_by"]["type"], "agent_key");
    assert_eq!(
        res["origin"]["records"][0]["proposed_by"]["id"],
        actor_id(&agent).to_string()
    );
    assert_eq!(res["origin"]["records"][0]["reviewed_by"]["type"], "person");
    assert_eq!(
        res["origin"]["records"][0]["reviewed_by"]["id"],
        actor_id(&owner).to_string()
    );

    assert_eq!(res["authorization"]["status"], "known");
    let auth = &res["authorization"]["records"][0];
    assert_eq!(auth["kind"], "mutation_decision");
    assert_eq!(auth["policy_id"], "AGENT_APPROVAL_V1");
    assert_eq!(auth["policy_name"], "AGENT_APPROVAL");
    assert_eq!(auth["policy_version"], 1);
    assert_eq!(auth["outcome"], "auto_execute");
    assert_eq!(auth["reason"], "human_approval");
    assert_eq!(auth["initiator"]["type"], "person");
    assert_eq!(auth["initiator"]["id"], actor_id(&owner).to_string());

    let actors = res["actor"]["records"].as_array().unwrap();
    assert!(
        actors
            .iter()
            .any(|a| a["type"] == "agent_key" && a["id"] == actor_id(&agent).to_string())
    );
    assert!(
        actors
            .iter()
            .any(|a| a["type"] == "person" && a["id"] == actor_id(&owner).to_string())
    );
    assert_eq!(res["rule"]["status"], "not_applicable");
}

#[tokio::test]
async fn agent_authored_entry_requires_authorization_and_distinguishes_missing_from_not_applicable() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;
    let (agent, _) = app.agent(co, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 1. Authorized agent draft creation + person posting -> AGENT_COMMAND_V1 recorded.
    let created = TestApp::ok(
        app.run(
            &agent,
            co,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Agent prepared draft",
                "lines": [
                    { "account_id": expense, "side": "debit", "amount": 4_200 },
                    { "account_id": bank, "side": "credit", "amount": 4_200 }
                ]
            }),
        )
        .await,
    );
    let entry_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, co, "journal.post", json!({ "id": entry_id })).await);

    let res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": entry_id }))
            .await,
    );
    assert_eq!(res["lineage_status"], "complete");
    assert_eq!(res["authorization"]["status"], "known");
    assert_eq!(res["authorization"]["records"][0]["policy_id"], "AGENT_COMMAND_V1");
    let actors = res["actor"]["records"].as_array().unwrap();
    assert!(
        actors
            .iter()
            .any(|a| a["type"] == "agent_key" && a["id"] == actor_id(&agent).to_string())
    );
    assert!(
        actors
            .iter()
            .any(|a| a["type"] == "person" && a["id"] == actor_id(&owner).to_string())
    );

    // 2. Entry with an agent.* event but NO mutation decision -> authorization is missing (partial).
    let (unauth_id, _) = create_and_post_manual(
        &app,
        &owner,
        co,
        "2026-01-16",
        "Unauth agent event",
        expense,
        bank,
        3_000,
    )
    .await;
    let mut tx = app.store.begin(co).await.unwrap();
    events::append(
        &mut tx,
        NewEvent {
            company_id: co,
            kind: "agent.categorize",
            entity_id: Some(unauth_id),
            actor_kind: ActorKind::Agent,
            actor_id: Some(actor_id(&agent)),
            command: None,
            mutation_decision_id: None,
            run_id: None,
            payload: &json!({ "journal_entry_id": unauth_id }),
            at: app.now(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let unauth_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": unauth_id }))
            .await,
    );
    assert_eq!(unauth_res["lineage_status"], "partial");
    assert_eq!(unauth_res["authorization"]["status"], "missing");
    assert_eq!(unauth_res["missing"], json!(["authorization"]));

    // 3. Ported Rails spec: immutable mutation decision attached directly to the subject resolves.
    let (direct_sub_id, _) = create_and_post_manual(
        &app,
        &owner,
        co,
        "2026-01-17",
        "Direct decision subject",
        expense,
        bank,
        2_100,
    )
    .await;
    let mut tx = app.store.begin(co).await.unwrap();
    let direct_decision = visibooks_store::mutation_decisions::record(
        &mut tx,
        visibooks_store::mutation_decisions::NewMutationDecision {
            company_id: co,
            policy_name: "AUTO_CAT",
            policy_version: 1,
            action: "ai_categorization",
            outcome: visibooks_domain::mutation_policy::Outcome::RequireApproval,
            reason: "insufficient_evidence",
            source: "spec",
            evidence: &json!({ "model_confidence": 0.91 }),
            initiator_kind: ActorKind::Person,
            initiator_id: Some(actor_id(&owner)),
            subject_id: Some(direct_sub_id),
            run_id: None,
            at: app.now(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let direct_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": direct_sub_id }),
        )
        .await,
    );
    assert_eq!(direct_res["lineage_status"], "complete");
    assert_eq!(direct_res["authorization"]["status"], "known");
    assert_eq!(
        direct_res["authorization"]["records"][0]["id"],
        direct_decision.id.to_string()
    );
    assert_eq!(direct_res["authorization"]["records"][0]["policy_id"], "AUTO_CAT_V1");
    assert_eq!(direct_res["authorization"]["records"][0]["outcome"], "require_approval");
}

#[tokio::test]
async fn adjustment_reversal_and_void_reversal_lineage_and_lifecycle_links() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Controller").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;

    // 1. Linked adjustment of a posted entry.
    let (orig_id, orig_json) =
        create_and_post_manual(&app, &owner, co, "2026-01-10", "Original entry", expense, bank, 10_000).await;
    let period_id = Uuid::parse_str(orig_json["period_id"].as_str().unwrap()).unwrap();

    let adj_draft = TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.create_adjustment",
            json!({
                "id": orig_id,
                "period_id": period_id,
                "entry_date": "2026-01-20",
                "reason": "Correct under-accrual",
                "idempotency_key": "adj-key-1"
            }),
        )
        .await,
    );
    let adj_id = Uuid::parse_str(adj_draft["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            co,
            "journal.update",
            json!({
                "id": adj_id,
                "lines": [
                    { "account_id": expense, "side": "debit", "amount": 2_500 },
                    { "account_id": bank, "side": "credit", "amount": 2_500 }
                ]
            }),
        )
        .await,
    );
    TestApp::ok(app.run(&owner, co, "journal.post", json!({ "id": adj_id })).await);

    let adj_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": adj_id }))
            .await,
    );
    assert_eq!(adj_res["lineage_status"], "complete");
    assert_eq!(adj_res["origin"]["records"][0]["relationship"], "adjustment_of");
    assert_eq!(adj_res["origin"]["records"][0]["record"]["id"], orig_id.to_string());
    assert_eq!(
        adj_res["origin"]["records"][0]["adjustment_reason"],
        "Correct under-accrual"
    );
    assert_eq!(adj_res["lifecycle"]["adjusts_entry_id"], orig_id.to_string());
    assert!(
        adj_res["lifecycle"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["relationship"] == "adjusts" && l["record"]["id"] == orig_id.to_string())
    );

    let orig_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": orig_id }))
            .await,
    );
    assert!(
        orig_res["lifecycle"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["relationship"] == "adjusted_by"
                && l["record"]["id"] == adj_id.to_string()
                && l["lifecycle_status"] == "active")
    );

    // 2. Standard reversal -> reversed lifecycle status.
    let (rev_target_id, _) =
        create_and_post_manual(&app, &owner, co, "2026-01-12", "To reverse", expense, bank, 7_000).await;
    let rev_out = TestApp::ok(
        app.confirm(&owner, co, "journal.reverse", json!({ "id": rev_target_id }))
            .await,
    );
    let rev_id = Uuid::parse_str(rev_out["reversal"]["id"].as_str().unwrap()).unwrap();

    let rev_target_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": rev_target_id }),
        )
        .await,
    );
    assert_eq!(rev_target_res["lifecycle"]["status"], "reversed");
    assert_eq!(rev_target_res["lifecycle"]["entry_status"], "reversed");
    assert_eq!(rev_target_res["lifecycle"]["reversed_by_id"], rev_id.to_string());
    assert!(
        rev_target_res["lifecycle"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["relationship"] == "reversed_by" && l["end_reason"] == "journal_entry_reversed")
    );

    let rev_entry_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": rev_id }))
            .await,
    );
    assert_eq!(rev_entry_res["lineage_status"], "complete");
    assert_eq!(rev_entry_res["lifecycle"]["status"], "active");
    assert_eq!(rev_entry_res["lifecycle"]["reversal_of_id"], rev_target_id.to_string());
    assert_eq!(rev_entry_res["origin"]["records"][0]["relationship"], "reversal_of");
    assert_eq!(
        rev_entry_res["origin"]["records"][0]["record"]["id"],
        rev_target_id.to_string()
    );
    assert!(rev_entry_res["origin"]["records"][0].get("void_reversal").is_none());

    // 3. Void reversal -> voided lifecycle status.
    let (void_target_id, _) =
        create_and_post_manual(&app, &owner, co, "2026-01-15", "To void", expense, bank, 9_000).await;
    let void_out = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "journal.void_reverse",
            json!({ "id": void_target_id, "void_date": "2026-02-05" }),
        )
        .await,
    );
    let void_rev_id = Uuid::parse_str(void_out["reversal"]["id"].as_str().unwrap()).unwrap();

    let void_target_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": void_target_id }),
        )
        .await,
    );
    assert_eq!(void_target_res["lifecycle"]["status"], "voided");
    assert_eq!(void_target_res["lifecycle"]["entry_status"], "reversed");
    assert!(
        void_target_res["lifecycle"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["relationship"] == "reversed_by"
                && l["lifecycle_status"] == "voided"
                && l["end_reason"] == "journal_entry_void_reversed")
    );

    let void_rev_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": void_rev_id }))
            .await,
    );
    assert_eq!(void_rev_res["lineage_status"], "complete");
    assert_eq!(void_rev_res["origin"]["records"][0]["relationship"], "reversal_of");
    assert_eq!(void_rev_res["origin"]["records"][0]["void_reversal"], true);
}

#[tokio::test]
async fn reports_missing_provenance_without_inferring_from_memo_amount_or_date() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (bank, expense, _) = setup_accounts(&app, &owner, co).await;

    // Create a legitimate entry on the same date/amount to prove the resolver never infers from matching fields.
    let (_, posted_json) =
        create_and_post_manual(&app, &owner, co, "2026-01-10", "Monthly Rent", expense, bank, 5_000).await;
    let period_id = Uuid::parse_str(posted_json["period_id"].as_str().unwrap()).unwrap();

    // Ported Rails spec: import-sourced entry with no persisted origin, no actor, and no events.
    let orphan_id = new_id();
    let rule_orphan_id = new_id();
    let mut tx = app.store.begin(co).await.unwrap();

    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo, status, entry_type, source, kind,
             created_by, created_at, updated_at
         ) VALUES ($1, $2, $3, '2026-01-10', 'CSV import january.csv 50.00', 'draft', 'standard', 'import', 'normal',
                   NULL, $4, $4)",
    )
    .bind(orphan_id)
    .bind(co)
    .bind(period_id)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    for (acct, side, pos) in [(expense, "debit", 1), (bank, "credit", 2)] {
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 5000, $6, $7, $7)",
        )
        .bind(new_id())
        .bind(co)
        .bind(orphan_id)
        .bind(acct)
        .bind(side)
        .bind(pos)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(orphan_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();

    // Rule-sourced entry with actor but NO scheduled_entry -> origin & rule both missing (partial).
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo, status, entry_type, source, kind,
             created_by, created_at, updated_at
         ) VALUES ($1, $2, $3, '2026-01-10', 'Monthly Rent', 'draft', 'standard', 'rule', 'normal',
                   $4, $5, $5)",
    )
    .bind(rule_orphan_id)
    .bind(co)
    .bind(period_id)
    .bind(actor_id(&owner))
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    for (acct, side, pos) in [(expense, "debit", 1), (bank, "credit", 2)] {
        sqlx::query(
            "INSERT INTO journal_lines (id, company_id, journal_entry_id, account_id, side, amount_cents, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 5000, $6, $7, $7)",
        )
        .bind(new_id())
        .bind(co)
        .bind(rule_orphan_id)
        .bind(acct)
        .bind(side)
        .bind(pos)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(rule_orphan_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let orphan_res = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": orphan_id }))
            .await,
    );
    assert_eq!(orphan_res["lineage_status"], "missing");
    assert_eq!(orphan_res["missing"], json!(["origin", "actor"]));
    assert_eq!(orphan_res["origin"]["status"], "missing");
    assert_eq!(orphan_res["actor"]["status"], "missing");
    assert_eq!(orphan_res["authorization"]["status"], "not_applicable");
    assert_eq!(orphan_res["rule"]["status"], "not_applicable");

    let rule_orphan_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "ledger.lineage",
            json!({ "journal_entry_id": rule_orphan_id }),
        )
        .await,
    );
    assert_eq!(rule_orphan_res["lineage_status"], "partial");
    assert_eq!(rule_orphan_res["missing"], json!(["origin", "rule"]));
    assert_eq!(rule_orphan_res["actor"]["status"], "known");
    assert_eq!(rule_orphan_res["rule"]["status"], "missing");
}

#[tokio::test]
async fn enforces_company_isolation_and_allows_viewer_read_agent_and_mcp() {
    let Some(app) = TestApp::new().await else { return };
    let owner_a = app.person("Owner A").await;
    let co_a = app.company(&owner_a).await;
    app.open_books(&owner_a, co_a, "2026-01-01").await;
    let (bank_a, expense_a, _) = setup_accounts(&app, &owner_a, co_a).await;
    let (entry_a, entry_a_json) = create_and_post_manual(
        &app,
        &owner_a,
        co_a,
        "2026-01-10",
        "Company A",
        expense_a,
        bank_a,
        1_500,
    )
    .await;
    let line_a = Uuid::parse_str(entry_a_json["lines"][0]["id"].as_str().unwrap()).unwrap();

    let owner_b = app.person("Owner B").await;
    let co_b = app.company(&owner_b).await;

    // Cross-company isolation on both entry and line subjects.
    assert_eq!(
        code(
            app.run(&owner_b, co_b, "ledger.lineage", json!({ "journal_entry_id": entry_a }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&owner_b, co_b, "ledger.lineage", json!({ "journal_line_id": line_a }))
                .await
        ),
        "not_found"
    );

    // Viewer can read lineage.
    let viewer = app.person("Viewer").await;
    app.grant(co_a, &viewer, Role::Viewer).await;
    let viewer_res = TestApp::ok(
        app.run(&viewer, co_a, "ledger.lineage", json!({ "journal_entry_id": entry_a }))
            .await,
    );
    assert_eq!(viewer_res["lineage_status"], "complete");

    // Read-scoped agent can call ledger.lineage directly and over MCP.
    let (agent, raw_key) = app.agent(co_a, &owner_a, &[Permission::Read]).await;
    let agent_res = TestApp::ok(
        app.run(&agent, co_a, "ledger.lineage", json!({ "journal_entry_id": entry_a }))
            .await,
    );
    assert_eq!(agent_res["lineage_status"], "complete");

    let list = mcp(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_lineage"));

    let call = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "ledger_lineage",
                "arguments": { "journal_entry_id": entry_a }
            }
        }),
    )
    .await;
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["lineage_status"], "complete");
    assert_eq!(parsed["subject"]["id"], entry_a.to_string());
}

// ---------------------------------------------------------------------------
// End-to-end Rails import -> import_id_map -> ledger.lineage test
// ---------------------------------------------------------------------------

static RAILS_NEXT_ID: AtomicI64 = AtomicI64::new(90_000);

fn next_rails_id() -> i64 {
    RAILS_NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

async fn create_fake_rails_lineage_schema(pool: &PgPool) {
    let ddl = [
        "CREATE SCHEMA IF NOT EXISTS rails",
        "CREATE TABLE IF NOT EXISTS rails.teams (
            id bigint PRIMARY KEY,
            name varchar NOT NULL,
            slug varchar NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            fiscal_year_start_month integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.users (
            id bigint PRIMARY KEY,
            email varchar NOT NULL,
            name varchar,
            slug varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.memberships (
            id bigint PRIMARY KEY,
            team_id bigint NOT NULL,
            user_id bigint NOT NULL,
            role integer NOT NULL DEFAULT 0,
            books_role integer,
            books_scopes varchar[],
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_accounts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            number varchar NOT NULL,
            name varchar NOT NULL,
            account_type integer NOT NULL,
            sub_type varchar,
            normal_balance integer NOT NULL,
            active boolean NOT NULL DEFAULT true,
            cash_flow_category varchar,
            is_1099_reportable boolean NOT NULL DEFAULT false,
            parent_id bigint,
            counterparty_entity_id bigint,
            faces_owner boolean NOT NULL DEFAULT false,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            closed_at timestamp,
            closed_by_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_csv_uploads (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            created_by_user_id bigint,
            csv_blob_key varchar NOT NULL,
            filename varchar NOT NULL,
            sha256 varchar NOT NULL,
            status integer NOT NULL DEFAULT 0,
            column_mapping jsonb,
            row_count integer,
            entry_count integer,
            imported_count integer DEFAULT 0,
            skipped_count integer DEFAULT 0,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            period_id bigint NOT NULL,
            entry_date date NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            entry_type integer NOT NULL DEFAULT 0,
            source integer NOT NULL DEFAULT 0,
            kind varchar NOT NULL DEFAULT 'normal',
            contact_id bigint,
            csv_upload_id bigint,
            created_by_user_id bigint,
            posted_at timestamp,
            reversal_of_id bigint,
            reversed_by_id bigint,
            adjusts_entry_id bigint,
            adjustment_reason text,
            edit_revision bigint NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_lines (
            id bigint PRIMARY KEY,
            journal_entry_id bigint NOT NULL,
            account_id bigint NOT NULL,
            debit_amount_minor bigint NOT NULL DEFAULT 0,
            credit_amount_minor bigint NOT NULL DEFAULT 0,
            memo text,
            position integer,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_opening_balance_versions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            version_number integer NOT NULL,
            ledger_start_date date NOT NULL,
            journal_entry_reference_id bigint,
            source varchar NOT NULL,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_user_id bigint,
            ended_by_user_id bigint,
            ended_at timestamp,
            end_reason varchar,
            supersedes_id bigint,
            snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_events (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            actor_id bigint,
            event_type varchar NOT NULL,
            payload jsonb DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_recurring_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            frequency integer NOT NULL DEFAULT 0,
            posting_day integer NOT NULL DEFAULT 1,
            start_date date NOT NULL,
            end_date date,
            entry_type varchar NOT NULL DEFAULT 'standard',
            schedule_horizon_months integer NOT NULL DEFAULT 12,
            source varchar,
            created_by_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_recurring_entry_lines (
            id bigint PRIMARY KEY,
            recurring_journal_entry_id bigint NOT NULL,
            account_id bigint NOT NULL,
            debit_minor bigint NOT NULL DEFAULT 0,
            credit_minor bigint NOT NULL DEFAULT 0,
            memo varchar,
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_rule_versions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            rule_type varchar NOT NULL,
            rule_id bigint NOT NULL,
            version_number integer NOT NULL,
            definition_sha256 varchar NOT NULL,
            snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            source varchar NOT NULL,
            created_by_user_id bigint,
            created_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_scheduled_entries (
            id bigint PRIMARY KEY,
            recurring_journal_entry_id bigint NOT NULL,
            scheduled_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            journal_entry_id bigint,
            rule_version_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_agent_proposals (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            api_key_id bigint NOT NULL,
            verb varchar NOT NULL,
            title varchar,
            rationale text NOT NULL,
            payload jsonb NOT NULL DEFAULT '{}'::jsonb,
            preview jsonb NOT NULL DEFAULT '{}'::jsonb,
            status integer NOT NULL DEFAULT 0,
            result jsonb NOT NULL DEFAULT '{}'::jsonb,
            reviewed_by_user_id bigint,
            reviewed_at timestamp,
            executed_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
}

#[tokio::test]
async fn imported_rails_records_resolve_lineage_through_import_id_map() {
    let Ok(base) = std::env::var("TEST_DATABASE_URL") else {
        println!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let db_name = format!("vblim_{}_{}", std::process::id(), Utc::now().timestamp_millis());
    let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
    let url = format!("{prefix}/{db_name}");

    let admin = PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
        .execute(&admin)
        .await
        .expect("create test database");
    admin.close().await;

    let store = Store::connect(&url).await.expect("migrate target database");
    let pool = store.pool().clone();
    create_fake_rails_lineage_schema(&pool).await;

    let import_time = Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap();
    let ts = import_time.naive_utc();

    let team_id = next_rails_id();
    let user_id = next_rails_id();
    let membership_id = next_rails_id();
    let bank_id = next_rails_id();
    let exp_id = next_rails_id();
    let eq_id = next_rails_id();
    let period_id = next_rails_id();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'Legacy Co', 'legacy-co', $2, $2)")
        .bind(team_id)
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, 'legacy@example.test', 'Legacy Owner', 'legacy-owner', $2, $2)")
        .bind(user_id)
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at) VALUES ($1, $2, $3, 0, 3, $4, $4)")
        .bind(membership_id)
        .bind(team_id)
        .bind(user_id)
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();

    for (id, num, name, atype, nbal) in [
        (bank_id, "1010", "Checking", 0, 0),
        (exp_id, "6100", "Supplies", 4, 0),
        (eq_id, "3100", "Opening Equity", 2, 1),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, normal_balance, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(id)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(nbal)
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, '2026-01', '2026-01-01', '2026-01-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    // Helper to insert balanced Rails posted entry + 2 lines.
    #[allow(clippy::too_many_arguments)]
    async fn insert_rails_je(
        pool: &PgPool,
        team_id: i64,
        period_id: i64,
        user_id: i64,
        ts: chrono::NaiveDateTime,
        source: i32,
        kind: &str,
        csv_upload_id: Option<i64>,
        debit_acct: i64,
        credit_acct: i64,
        amount: i64,
        memo: &str,
    ) -> (i64, i64) {
        let je_id = next_rails_id();
        let line1 = next_rails_id();
        let line2 = next_rails_id();
        sqlx::query(
            "INSERT INTO rails.books_journal_entries (
                 id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind,
                 csv_upload_id, created_by_user_id, posted_at, created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, '2026-01-10', $4, 1, 0, $5, $6, $7, $8, $9, $9, $9)",
        )
        .bind(je_id)
        .bind(team_id)
        .bind(period_id)
        .bind(memo)
        .bind(source)
        .bind(kind)
        .bind(csv_upload_id)
        .bind(user_id)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 0, 1, $5, $5), ($6, $2, $7, 0, $4, 2, $5, $5)",
        )
        .bind(line1)
        .bind(je_id)
        .bind(debit_acct)
        .bind(amount)
        .bind(ts)
        .bind(line2)
        .bind(credit_acct)
        .execute(pool)
        .await
        .unwrap();
        (je_id, line1)
    }

    // 1. Manual Rails entry + legacy books_events referencing the OLD integer journal_entry_id.
    let (rails_manual_id, rails_manual_line_id) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        0,
        "normal",
        None,
        exp_id,
        bank_id,
        4_500,
        "Legacy manual",
    )
    .await;
    let rails_event_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_events (id, owner_type, owner_id, actor_id, event_type, payload, created_at)
         VALUES ($1, 'Team', $2, $3, 'journal_entry.posted', $4, $5)",
    )
    .bind(rails_event_id)
    .bind(team_id)
    .bind(user_id)
    .bind(json!({ "journal_entry_id": rails_manual_id, "legacy": true }))
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    // 2. Imported approved proposal entry (no mutation_decisions row -> resolves via approving person).
    let (rails_prop_je_id, _) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        0,
        "normal",
        None,
        exp_id,
        bank_id,
        6_000,
        "Legacy proposal",
    )
    .await;
    let rails_prop_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_agent_proposals (
             id, owner_type, owner_id, api_key_id, verb, title, rationale, payload, preview,
             status, result, reviewed_by_user_id, reviewed_at, executed_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 77, 'journal_entry', 'Legacy proposal', 'Imported rationale for legacy proposal',
                   $3, '{}'::jsonb, 1, $4, $5, $6, $6, $6, $6)",
    )
    .bind(rails_prop_id)
    .bind(team_id)
    .bind(json!({
        "entry_date": "2026-01-10",
        "lines": [
            { "account_id": exp_id, "debit_minor": 6_000, "credit_minor": 0 },
            { "account_id": bank_id, "debit_minor": 0, "credit_minor": 6_000 }
        ]
    }))
    .bind(json!({ "journal_entry_id": rails_prop_je_id }))
    .bind(user_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    // 3. Imported recurring entry WITH rule version + second scheduled entry WITHOUT rule version (partial).
    let (rails_rec_je_id, _) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        2,
        "normal",
        None,
        exp_id,
        bank_id,
        9_000,
        "Legacy recurring",
    )
    .await;
    let (rails_rec_nover_je_id, _) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        2,
        "normal",
        None,
        exp_id,
        bank_id,
        9_000,
        "Legacy recurring no version",
    )
    .await;
    let rails_rec_id = next_rails_id();
    let rails_rv_id = next_rails_id();
    let rails_se1_id = next_rails_id();
    let rails_se2_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_recurring_journal_entries (
             id, owner_type, owner_id, name, status, frequency, posting_day, start_date,
             entry_type, schedule_horizon_months, source, created_by_user_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Legacy Rent', 0, 0, 1, '2026-01-01', 'standard', 12, 'manual', $3, $4, $4)",
    )
    .bind(rails_rec_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_recurring_entry_lines (id, recurring_journal_entry_id, account_id, debit_minor, credit_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 9000, 0, 1, $4, $4), ($5, $2, $6, 0, 9000, 2, $4, $4)",
    )
    .bind(next_rails_id())
    .bind(rails_rec_id)
    .bind(exp_id)
    .bind(ts)
    .bind(next_rails_id())
    .bind(bank_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_rule_versions (
             id, owner_type, owner_id, rule_type, rule_id, version_number, definition_sha256,
             snapshot, evidence, source, created_by_user_id, created_at
         ) VALUES ($1, 'Team', $2, 'Books::RecurringJournalEntry', $3, 2, $4, $5, '{}'::jsonb, 'manual', $6, $7)",
    )
    .bind(rails_rv_id)
    .bind(team_id)
    .bind(rails_rec_id)
    .bind("a".repeat(64))
    .bind(json!({ "name": "Legacy Rent" }))
    .bind(user_id)
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_scheduled_entries (id, recurring_journal_entry_id, scheduled_date, status, journal_entry_id, rule_version_id, created_at, updated_at)
         VALUES ($1, $2, '2026-01-01', 1, $3, $4, $5, $5),
                ($6, $2, '2026-02-01', 1, $7, NULL, $5, $5)",
    )
    .bind(rails_se1_id)
    .bind(rails_rec_id)
    .bind(rails_rec_je_id)
    .bind(rails_rv_id)
    .bind(ts)
    .bind(rails_se2_id)
    .bind(rails_rec_nover_je_id)
    .execute(&pool)
    .await
    .unwrap();

    // 4. Imported opening balance entry + version.
    let (rails_ob_je_id, _) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        0,
        "opening",
        None,
        bank_id,
        eq_id,
        50_000,
        "Opening Balances",
    )
    .await;
    let rails_obv_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_opening_balance_versions (
             id, owner_type, owner_id, version_number, ledger_start_date, journal_entry_reference_id,
             source, lifecycle_status, created_by_user_id, snapshot, evidence, created_at
         ) VALUES ($1, 'Team', $2, 1, '2026-01-01', $3, 'manual', 0, $4, $5, '{}'::jsonb, $6)",
    )
    .bind(rails_obv_id)
    .bind(team_id)
    .bind(rails_ob_je_id)
    .bind(user_id)
    .bind(json!({ "lines": [] }))
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();

    // 5. Imported CSV-uploaded journal entry.
    let rails_csv_upload_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_csv_uploads (
             id, owner_type, owner_id, created_by_user_id, csv_blob_key, filename, sha256, status,
             row_count, entry_count, imported_count, skipped_count, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, 'legacy/csv/batch.csv', 'legacy_batch.csv', $4, 1, 2, 1, 1, 0, $5, $5)",
    )
    .bind(rails_csv_upload_id)
    .bind(team_id)
    .bind(user_id)
    .bind("b".repeat(64))
    .bind(ts)
    .execute(&pool)
    .await
    .unwrap();
    let (rails_csv_je_id, _) = insert_rails_je(
        &pool,
        team_id,
        period_id,
        user_id,
        ts,
        1,
        "normal",
        Some(rails_csv_upload_id),
        exp_id,
        bank_id,
        3_300,
        "Legacy CSV import",
    )
    .await;

    // Run the real Rails importer!
    let report = run_import(&ImportOptions {
        rails_url: url.clone(),
        target_url: url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: import_time,
    })
    .await
    .expect("run_import");
    let company_id = report.company_id;

    // Look up imported UUIDs via import_id_map.
    let mut tx = store.begin(company_id).await.unwrap();
    let owner_uuid = import::lookup_id(&mut tx, company_id, "users", user_id)
        .await
        .unwrap()
        .expect("imported user");
    let manual_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_manual_id)
        .await
        .unwrap()
        .expect("imported manual je");
    let manual_line_uuid = import::lookup_id(&mut tx, company_id, "books_journal_lines", rails_manual_line_id)
        .await
        .unwrap()
        .expect("imported manual line");
    let prop_je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_prop_je_id)
        .await
        .unwrap()
        .expect("imported proposal je");
    let rec_je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_rec_je_id)
        .await
        .unwrap()
        .expect("imported recurring je");
    let rec_nover_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_rec_nover_je_id)
        .await
        .unwrap()
        .expect("imported recurring no-version je");
    let ob_je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_ob_je_id)
        .await
        .unwrap()
        .expect("imported opening balance je");
    let csv_je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_csv_je_id)
        .await
        .unwrap()
        .expect("imported csv je");
    tx.rollback().await.unwrap();

    let state = AppState::new(store.clone(), ConfirmKey::new(&[9u8; 32]));
    let owner = Actor::Person { person_id: owner_uuid };

    // Verify manual imported entry resolves old rails_id AND finds legacy books_events via old id!
    let manual_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": manual_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(manual_res["lineage_status"], "complete");
    assert_eq!(manual_res["subject"]["rails_table"], "books_journal_entries");
    assert_eq!(manual_res["subject"]["rails_id"], rails_manual_id);
    let manual_origins = manual_res["origin"]["records"].as_array().unwrap();
    assert!(manual_origins.iter().any(|o| o["relationship"] == "entered_manually"));
    assert!(manual_origins.iter().any(|o| {
        o["relationship"] == "imported_from_rails"
            && o["record"]["type"] == "rails_import"
            && o["record"]["rails_table"] == "books_journal_entries"
            && o["record"]["rails_id"] == rails_manual_id
    }));
    let manual_evs = manual_res["evidence"]["events"].as_array().unwrap();
    assert!(
        manual_evs
            .iter()
            .any(|e| { e["kind"] == "journal_entry.posted" && e["payload"]["journal_entry_id"] == rails_manual_id }),
        "legacy books_events with integer rails id must resolve through import_id_map"
    );

    // Verify imported journal line resolves its old rails_line_id + parent rails_entry_id + account rails_id!
    let line_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_line_id": manual_line_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(line_res["subject"]["type"], "journal_line");
    assert_eq!(line_res["subject"]["rails_table"], "books_journal_lines");
    assert_eq!(line_res["subject"]["rails_id"], rails_manual_line_id);
    assert_eq!(line_res["accounting"]["journal_entry"]["rails_id"], rails_manual_id);
    assert_eq!(line_res["accounting"]["account"]["rails_id"], exp_id);

    // Verify imported approved proposal resolves authorization via approving person (proposal_approval).
    let prop_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": prop_je_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(prop_res["lineage_status"], "complete");
    assert_eq!(
        prop_res["origin"]["records"][0]["relationship"],
        "approved_from_proposal"
    );
    assert_eq!(prop_res["origin"]["records"][0]["record"]["rails_id"], rails_prop_id);
    assert_eq!(prop_res["authorization"]["status"], "known");
    assert_eq!(prop_res["authorization"]["records"][0]["kind"], "proposal_approval");
    assert_eq!(
        prop_res["authorization"]["records"][0]["approved_by"]["id"],
        owner_uuid.to_string()
    );

    // Verify imported recurring entry with rule version -> complete; without rule version -> partial (rule.version missing).
    let rec_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": rec_je_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(rec_res["lineage_status"], "complete");
    assert_eq!(rec_res["rule"]["status"], "known");
    assert_eq!(rec_res["rule"]["records"][0]["version"], 2);
    assert_eq!(rec_res["rule"]["records"][0]["record"]["rails_id"], rails_rec_id);
    assert_eq!(rec_res["rule"]["records"][0]["version_record"]["rails_id"], rails_rv_id);

    let rec_nover_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": rec_nover_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(rec_nover_res["lineage_status"], "partial");
    assert_eq!(rec_nover_res["missing"], json!(["rule.version"]));
    assert_eq!(rec_nover_res["rule"]["status"], "known");

    // Verify imported opening balance entry resolves opening_balance_version + rails_id.
    let ob_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": ob_je_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(ob_res["lineage_status"], "complete");
    assert_eq!(ob_res["origin"]["records"][0]["relationship"], "opening_boundary");
    assert_eq!(ob_res["origin"]["records"][0]["record"]["rails_id"], rails_obv_id);
    assert_eq!(ob_res["origin"]["records"][0]["boundary"]["version_number"], 1);

    // Verify imported CSV entry resolves csv_upload + rails_id.
    let csv_res = commands::run(
        &state,
        &owner,
        company_id,
        "ledger.lineage",
        json!({ "journal_entry_id": csv_je_uuid }),
        Mode::Commit { confirm_token: None },
    )
    .await
    .unwrap();
    assert_eq!(csv_res["lineage_status"], "complete");
    assert_eq!(csv_res["origin"]["records"][0]["relationship"], "imported_from");
    assert_eq!(csv_res["origin"]["records"][0]["record"]["type"], "csv_upload");
    assert_eq!(csv_res["origin"]["records"][0]["record"]["name"], "legacy_batch.csv");
    assert_eq!(
        csv_res["origin"]["records"][0]["record"]["rails_id"],
        rails_csv_upload_id
    );
}
