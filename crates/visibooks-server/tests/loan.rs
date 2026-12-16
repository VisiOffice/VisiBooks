mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_standard_accounts(app: &TestApp, owner: &Actor, company: Uuid) -> (Uuid, Uuid, Uuid, Uuid) {
    let cash = create_account(
        app,
        owner,
        company,
        json!({ "name": "Checking", "number": "1810", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let escrow = create_account(
        app,
        owner,
        company,
        json!({ "name": "Loan Escrow", "number": "1350", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let liability = create_account(
        app,
        owner,
        company,
        json!({ "name": "Term Loan Payable", "number": "2510", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let interest = create_account(
        app,
        owner,
        company,
        json!({ "name": "Interest Expense", "number": "5910", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    (cash, escrow, liability, interest)
}

fn standard_loan_input(liability: Uuid, interest: Uuid, cash: Uuid) -> Value {
    json!({
        "name": "EIDL Loan",
        "lender_name": "SBA",
        "principal_minor": 10_000_000,
        "annual_rate_millipercent": 6_500,
        "term_months": 60,
        "origination_date": "2026-01-01",
        "first_payment_date": "2026-02-01",
        "liability_account_id": liability,
        "interest_account_id": interest,
        "cash_account_id": cash,
        "notes": "Test loan"
    })
}

async fn mcp_call(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn create_generates_schedule_and_refuses_bad_terms_atomically() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (cash, _escrow, liability, interest) = setup_standard_accounts(&app, &owner, c).await;

    // Create standard borrowed loan: generates 60-period schedule in same tx.
    let created = TestApp::ok(
        app.run(&owner, c, "loan.create", standard_loan_input(liability, interest, cash))
            .await,
    );
    let loan = &created["loan"];
    assert_eq!(loan["name"], "EIDL Loan");
    assert_eq!(loan["direction"], "borrowed");
    assert_eq!(loan["status"], "draft");
    assert_eq!(loan["payment_minor"], 195_661);
    assert_eq!(loan["schedule_count"], 60);
    assert_eq!(loan["schedule_version"], 1);
    assert_eq!(loan["remaining_balance_minor"], 10_000_000);
    assert_eq!(created["schedule_periods"].as_array().unwrap().len(), 60);

    // Refuses override payment that does not cover interest without persisting a loan.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Bad Override Loan",
                "principal_minor": 18_500_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2013-03-01",
                "first_payment_date": "2026-04-01",
                "payment_override_minor": 1_000,
                "checkpoint_date": "2026-03-01",
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await;
    assert_eq!(code(err), "payment_does_not_cover_interest");

    // Refuses stub interest without stub_interest_date.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Missing Stub Date",
                "principal_minor": 10_000_000,
                "annual_rate_millipercent": 6_500,
                "term_months": 60,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "stub_interest_minor": 16_815,
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await;
    assert_eq!(code(err), "stub_interest_date_required");

    // Only the single valid loan exists.
    let listed = TestApp::ok(app.run(&owner, c, "loan.list", json!({})).await);
    assert_eq!(listed["loans"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn stub_interest_and_interest_only_balloon_round_trip() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (cash, _escrow, liability, interest) = setup_standard_accounts(&app, &owner, c).await;

    let stub_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Stub Loan",
                "principal_minor": 10_000_000,
                "original_amount_minor": 10_500_000,
                "annual_rate_millipercent": 6_500,
                "term_months": 60,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "stub_interest_minor": 16_815,
                "stub_interest_date": "2026-01-15",
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await,
    );
    let stub_id = stub_res["loan"]["id"].as_str().unwrap();
    assert_eq!(stub_res["loan"]["original_amount_minor"], 10_500_000);
    assert_eq!(stub_res["loan"]["stub_interest_minor"], 16_815);
    assert_eq!(stub_res["loan"]["stub_interest_date"], "2026-01-15");
    assert_eq!(stub_res["loan"]["schedule_count"], 61);

    let got = TestApp::ok(app.run(&owner, c, "loan.get", json!({ "id": stub_id })).await);
    assert_eq!(got["schedule_periods"][0]["period_number"], 0);
    assert_eq!(got["schedule_periods"][0]["interest_minor"], 16_815);

    // Commercial note: 10-year term, 36 IO months, 30-year amortization, actual/360.
    let comm = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Commercial Note",
                "principal_minor": 250_000_000,
                "annual_rate_millipercent": 6_080,
                "term_months": 120,
                "interest_only_months": 36,
                "amortization_months": 360,
                "day_count_convention": "actual_360",
                "origination_date": "2025-09-30",
                "first_payment_date": "2025-11-01",
                "liability_account_id": liability,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await,
    );
    assert_eq!(comm["loan"]["payment_minor"], 1_511_759);
    assert_eq!(comm["schedule_periods"][0]["interest_minor"], 1_308_889);
    assert_eq!(comm["schedule_periods"][4]["interest_minor"], 1_182_222);
    assert_eq!(comm["schedule_periods"].as_array().unwrap().len(), 120);
}

#[tokio::test]
async fn direction_and_account_type_rules_enforced() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (cash, escrow, liability, interest) = setup_standard_accounts(&app, &owner, c).await;
    let receivable = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Note Receivable - Maple", "number": "1050", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Interest Income", "number": "4150", "account_type": "revenue", "sub_type": "other_income" }),
    )
    .await;

    // Lent loan refuses liability account as receivable.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Bad Lent",
                "direction": "lent",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 5_000,
                "term_months": 24,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": liability,
                "interest_account_id": income,
                "cash_account_id": cash
            }),
        )
        .await;
    assert_eq!(code(err), "invalid_liability_account_type");

    // Lent loan refuses expense account as interest.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Bad Lent 2",
                "direction": "lent",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 5_000,
                "term_months": 24,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": receivable,
                "interest_account_id": interest,
                "cash_account_id": cash
            }),
        )
        .await;
    assert_eq!(code(err), "invalid_interest_account_type");

    // Lent loan refuses escrow.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Lent With Escrow",
                "direction": "lent",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 5_000,
                "term_months": 24,
                "origination_date": "2026-01-01",
                "first_payment_date": "2026-02-01",
                "liability_account_id": receivable,
                "interest_account_id": income,
                "cash_account_id": cash,
                "escrow_account_id": escrow,
                "monthly_escrow_minor": 10_000
            }),
        )
        .await;
    assert_eq!(code(err), "escrow_not_supported_for_lent_loan");

    // Borrowed loan refuses asset account as liability and revenue as interest.
    let err = app
        .run(
            &owner,
            c,
            "loan.create",
            standard_loan_input(receivable, interest, cash),
        )
        .await;
    assert_eq!(code(err), "invalid_liability_account_type");

    let err = app
        .run(&owner, c, "loan.create", standard_loan_input(liability, income, cash))
        .await;
    assert_eq!(code(err), "invalid_interest_account_type");

    // Valid lent loan succeeds.
    let lent = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Loan to Maple Partners",
                "lender_name": "Maple Partners",
                "direction": "lent",
                "principal_minor": 12_540_400,
                "annual_rate_millipercent": 3_750,
                "term_months": 120,
                "origination_date": "2026-03-01",
                "first_payment_date": "2026-04-01",
                "liability_account_id": receivable,
                "interest_account_id": income,
                "cash_account_id": cash
            }),
        )
        .await,
    );
    assert_eq!(lent["loan"]["direction"], "lent");
    assert_eq!(lent["loan"]["schedule_count"], 120);
}

#[tokio::test]
async fn update_rules_for_draft_and_active_loans_and_draft_only_delete() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    let (cash, _escrow, liability, interest) = setup_standard_accounts(&app, &owner, c).await;
    let new_cash = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Operating Checking", "number": "1820", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let new_interest = create_account(
        &app,
        &owner,
        c,
        json!({ "name": "Loan Interest", "number": "5960", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    let foreign_cash = create_account(
        &app,
        &owner,
        other_c,
        json!({ "name": "Elsewhere", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    let created = TestApp::ok(
        app.run(&owner, c, "loan.create", standard_loan_input(liability, interest, cash))
            .await,
    );
    let loan_id = created["loan"]["id"].as_str().unwrap().to_owned();

    // Update draft: regenerates schedule and increments schedule_version.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.update",
            json!({ "id": loan_id, "name": "Updated Loan", "term_months": 36 }),
        )
        .await,
    );
    assert_eq!(updated["loan"]["name"], "Updated Loan");
    assert_eq!(updated["loan"]["schedule_count"], 36);
    assert_eq!(updated["loan"]["schedule_version"], 2);

    // Record schedule period IDs before activation.
    let before_act = TestApp::ok(app.run(&owner, c, "loan.get", json!({ "id": loan_id })).await);
    let schedule_ids_before: Vec<String> = before_act["schedule_periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sp| sp["id"].as_str().unwrap().to_owned())
        .collect();

    // Activate (Confirmed + person_only).
    let (_, agent_key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let _ = agent_key;
    let agent_actor = Actor::Agent {
        key_id: Uuid::now_v7(),
        company_id: c,
        scopes: vec![Permission::Read, Permission::Prepare, Permission::Post],
        read_only: false,
    };
    let err = app
        .confirm(&agent_actor, c, "loan.activate", json!({ "id": loan_id }))
        .await;
    assert_eq!(code(err), "person_only");

    let activated = TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);
    assert_eq!(activated["loan"]["status"], "active");
    assert!(activated["loan"]["activated_at"].is_string());
    assert_eq!(activated["opening_entry_status"], "not_applicable");
    assert!(activated["opening_entry"].is_null());

    // Active loan refuses term edits with loan_locked + locked_fields.
    let err = app
        .run(&owner, c, "loan.update", json!({ "id": loan_id, "name": "New Name" }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "loan_locked");
    let locked_fields = err.extra().unwrap()["locked_fields"].clone();
    assert_eq!(locked_fields, json!(["name"]));

    // Active loan refuses foreign account mapping.
    let err = app
        .run(
            &owner,
            c,
            "loan.update",
            json!({ "id": loan_id, "cash_account_id": foreign_cash }),
        )
        .await;
    assert_eq!(code(err), "account_not_found");

    // Active loan allows remapping cash & interest accounts and notes without touching schedule.
    let remapped = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.update",
            json!({
                "id": loan_id,
                "cash_account_id": new_cash,
                "interest_account_id": new_interest,
                "notes": "Moved to Operating Checking"
            }),
        )
        .await,
    );
    assert_eq!(remapped["loan"]["cash_account_id"], new_cash.to_string());
    assert_eq!(remapped["loan"]["interest_account_id"], new_interest.to_string());
    assert_eq!(remapped["loan"]["notes"], "Moved to Operating Checking");
    assert_eq!(remapped["loan"]["schedule_version"], 2);

    let after_remap = TestApp::ok(app.run(&owner, c, "loan.get", json!({ "id": loan_id })).await);
    let schedule_ids_after: Vec<String> = after_remap["schedule_periods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sp| sp["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(schedule_ids_before, schedule_ids_after);

    // Active loan cannot be deleted.
    let err = app.confirm(&owner, c, "loan.delete", json!({ "id": loan_id })).await;
    assert_eq!(code(err), "loan_not_draft");

    // Draft loan can be deleted by a person (not by an agent).
    let draft2 = TestApp::ok(
        app.run(&owner, c, "loan.create", standard_loan_input(liability, interest, cash))
            .await,
    );
    let draft2_id = draft2["loan"]["id"].as_str().unwrap();

    let err = app
        .confirm(&agent_actor, c, "loan.delete", json!({ "id": draft2_id }))
        .await;
    assert_eq!(code(err), "person_only");

    let deleted = TestApp::ok(app.confirm(&owner, c, "loan.delete", json!({ "id": draft2_id })).await);
    assert_eq!(deleted["deleted"], true);

    let gone = app.run(&owner, c, "loan.get", json!({ "id": draft2_id })).await;
    assert_eq!(code(gone), "not_found");
}

#[tokio::test]
async fn activation_posts_opening_entry_for_existing_loans_and_handles_skips() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;

    // 1. Existing borrowed loan WITH escrow checkpoint posts 3-line entry & resolves Opening Equity once.
    let c1 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    let (cash1, escrow1, liab1, int1) = setup_standard_accounts(&app, &owner, c1).await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c1,
            "loan.create",
            json!({
                "name": "Existing Mortgage",
                "principal_minor": 10_000_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2020-01-01",
                "first_payment_date": "2026-02-01",
                "payment_override_minor": 195_661,
                "checkpoint_date": "2026-01-01",
                "escrow_account_id": escrow1,
                "monthly_escrow_minor": 23_596,
                "escrow_checkpoint_minor": 110_078,
                "liability_account_id": liab1,
                "interest_account_id": int1,
                "cash_account_id": cash1
            }),
        )
        .await,
    );
    let loan1_id = created["loan"]["id"].as_str().unwrap();

    // Preview runs the real activation + posting and rolls back cleanly.
    let preview = TestApp::ok(
        app.preview(&owner, c1, "loan.activate", json!({ "id": loan1_id }))
            .await,
    );
    assert_eq!(preview["opening_entry_status"], "posted");
    assert_eq!(preview["opening_entry"]["status"], "posted");
    let entries_after_preview = TestApp::ok(app.run(&owner, c1, "journal.list", json!({})).await);
    assert_eq!(entries_after_preview["journal_entries"].as_array().unwrap().len(), 0);

    // Commit activation.
    let act = TestApp::ok(
        app.confirm(&owner, c1, "loan.activate", json!({ "id": loan1_id }))
            .await,
    );
    assert_eq!(act["opening_entry_status"], "posted");
    let entry = &act["opening_entry"];
    assert_eq!(entry["status"], "posted");
    assert_eq!(entry["entry_date"], "2026-01-01");
    assert_eq!(entry["memo"], "Loan opening snapshot: Existing Mortgage");
    assert_eq!(entry["total_debits"], 10_000_000);
    assert_eq!(entry["total_credits"], 10_000_000);

    let lines = entry["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["account_id"], escrow1.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 110_078);
    assert_eq!(lines[1]["account_id"], liab1.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 10_000_000);
    assert_eq!(lines[2]["side"], "debit");
    assert_eq!(lines[2]["amount"], 9_889_922);
    let oe_account_id = lines[2]["account_id"].as_str().unwrap().to_owned();

    // Second existing loan (no escrow) reuses the SAME Opening Equity account!
    let liab1_b = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Second Loan Payable", "number": "2520", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let loan1b = TestApp::ok(
        app.run(
            &owner,
            c1,
            "loan.create",
            json!({
                "name": "Equipment Loan",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2022-01-01",
                "first_payment_date": "2026-02-01",
                "payment_override_minor": 120_000,
                "checkpoint_date": "2026-01-01",
                "liability_account_id": liab1_b,
                "interest_account_id": int1,
                "cash_account_id": cash1
            }),
        )
        .await,
    );
    let act1b = TestApp::ok(
        app.confirm(&owner, c1, "loan.activate", json!({ "id": loan1b["loan"]["id"] }))
            .await,
    );
    assert_eq!(act1b["opening_entry_status"], "posted");
    let lines1b = act1b["opening_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines1b.len(), 2);
    assert_eq!(lines1b[0]["side"], "credit");
    assert_eq!(lines1b[0]["amount"], 5_000_000);
    assert_eq!(lines1b[1]["side"], "debit");
    assert_eq!(lines1b[1]["amount"], 5_000_000);
    assert_eq!(lines1b[1]["account_id"], oe_account_id);

    // 2. Existing LENT loan posts mirror-image entry (Dr Note Receivable, Cr Opening Equity).
    let receivable = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Note Receivable", "number": "1050", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let income = create_account(
        &app,
        &owner,
        c1,
        json!({ "name": "Interest Income", "number": "4150", "account_type": "revenue", "sub_type": "other_income" }),
    )
    .await;
    let lent = TestApp::ok(
        app.run(
            &owner,
            c1,
            "loan.create",
            json!({
                "name": "Lent Note",
                "direction": "lent",
                "principal_minor": 4_000_000,
                "annual_rate_millipercent": 5_000,
                "origination_date": "2024-01-01",
                "first_payment_date": "2026-02-01",
                "payment_override_minor": 100_000,
                "checkpoint_date": "2026-01-01",
                "liability_account_id": receivable,
                "interest_account_id": income,
                "cash_account_id": cash1
            }),
        )
        .await,
    );
    let act_lent = TestApp::ok(
        app.confirm(&owner, c1, "loan.activate", json!({ "id": lent["loan"]["id"] }))
            .await,
    );
    assert_eq!(act_lent["opening_entry_status"], "posted");
    let lent_lines = act_lent["opening_entry"]["lines"].as_array().unwrap();
    assert_eq!(lent_lines.len(), 2);
    assert_eq!(lent_lines[0]["account_id"], receivable.to_string());
    assert_eq!(lent_lines[0]["side"], "debit");
    assert_eq!(lent_lines[0]["amount"], 4_000_000);
    assert_eq!(lent_lines[0]["memo"], "Loan receivable opening balance");
    assert_eq!(lent_lines[1]["account_id"], oe_account_id);
    assert_eq!(lent_lines[1]["side"], "credit");
    assert_eq!(lent_lines[1]["amount"], 4_000_000);

    // 3. Skip when opening balance already includes the liability account.
    let c2 = app.company(&owner).await;
    let (cash2, _escrow2, liab2, int2) = setup_standard_accounts(&app, &owner, c2).await;
    TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [
                    { "account_id": liab2, "credit": 10_000_000 }
                ]
            }),
        )
        .await,
    );
    let loan2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "loan.create",
            json!({
                "name": "Already Opened Loan",
                "principal_minor": 10_000_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2020-01-01",
                "first_payment_date": "2026-02-01",
                "payment_override_minor": 195_661,
                "checkpoint_date": "2026-01-01",
                "liability_account_id": liab2,
                "interest_account_id": int2,
                "cash_account_id": cash2
            }),
        )
        .await,
    );
    let act2 = TestApp::ok(
        app.confirm(&owner, c2, "loan.activate", json!({ "id": loan2["loan"]["id"] }))
            .await,
    );
    assert_eq!(act2["opening_entry_status"], "skipped_covered_by_opening_balance");
    assert!(act2["opening_entry"].is_null());

    // 4. Skip when no open period covers checkpoint_date.
    let loan2_no_period = TestApp::ok(
        app.run(
            &owner,
            c2,
            "loan.create",
            json!({
                "name": "Unopened Month Loan",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2020-01-01",
                "first_payment_date": "2026-04-01",
                "payment_override_minor": 120_000,
                "checkpoint_date": "2026-03-01",
                "liability_account_id": create_account(
                    &app,
                    &owner,
                    c2,
                    json!({ "name": "Other Payable", "number": "2590", "account_type": "liability", "sub_type": "long_term_loan" }),
                ).await,
                "interest_account_id": int2,
                "cash_account_id": cash2
            }),
        )
        .await,
    );
    let act_no_period = TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "loan.activate",
            json!({ "id": loan2_no_period["loan"]["id"] }),
        )
        .await,
    );
    assert_eq!(act_no_period["opening_entry_status"], "skipped_no_open_period");
    assert!(act_no_period["opening_entry"].is_null());

    // 5. Refuses when an open period exists for checkpoint_date but books aren't opened yet.
    let c3 = app.company(&owner).await;
    let (cash3, _escrow3, liab3, int3) = setup_standard_accounts(&app, &owner, c3).await;
    TestApp::ok(
        app.run(
            &owner,
            c3,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );
    let loan3 = TestApp::ok(
        app.run(
            &owner,
            c3,
            "loan.create",
            json!({
                "name": "Unopened Books Loan",
                "principal_minor": 5_000_000,
                "annual_rate_millipercent": 6_500,
                "origination_date": "2020-01-01",
                "first_payment_date": "2026-02-01",
                "payment_override_minor": 120_000,
                "checkpoint_date": "2026-01-01",
                "liability_account_id": liab3,
                "interest_account_id": int3,
                "cash_account_id": cash3
            }),
        )
        .await,
    );
    let err = app
        .confirm(&owner, c3, "loan.activate", json!({ "id": loan3["loan"]["id"] }))
        .await;
    assert_eq!(code(err), "ledger_start_date_missing");
    // Activation rolled back cleanly: loan is still draft.
    let still_draft = TestApp::ok(
        app.run(&owner, c3, "loan.get", json!({ "id": loan3["loan"]["id"] }))
            .await,
    );
    assert_eq!(still_draft["loan"]["status"], "draft");
}

#[tokio::test]
async fn agent_summary_filters_tenant_isolation_and_mcp_verbs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    let (cash, _escrow, liability, interest) = setup_standard_accounts(&app, &owner, c).await;

    let created = TestApp::ok(
        app.run(&owner, c, "loan.create", standard_loan_input(liability, interest, cash))
            .await,
    );
    let loan_id = created["loan"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(app.confirm(&owner, c, "loan.activate", json!({ "id": loan_id })).await);

    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;

    // MCP tools/list exposes list_loans and get_loan under their Rails verb names.
    let list_tools = mcp_call(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool_names: Vec<&str> = list_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"list_loans"));
    assert!(tool_names.contains(&"get_loan"));
    assert!(!tool_names.contains(&"loan_list"));
    assert!(!tool_names.contains(&"loan_get"));

    // list_loans via MCP returns the exact agent summary as of 2026-04-15.
    let res = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "list_loans", "arguments": { "entity": "Loan Agent LLC" } }
        }),
    )
    .await;
    let row = &res["result"]["structuredContent"]["loans"][0];
    assert_eq!(row["id"], loan_id);
    assert_eq!(row["status"], "active");
    assert_eq!(row["cash_account"], "1810 Checking");
    assert_eq!(row["periods_total"], 60);
    assert_eq!(row["periods_paid"], 0);
    assert_eq!(row["periods_due_unpaid"], 3);
    assert_eq!(row["due_unpaid_minor"], 195_661 * 3);
    assert_eq!(row["next_unpaid"]["period_number"], 1);
    assert_eq!(row["next_unpaid"]["due_date"], "2026-02-01");
    assert_eq!(row["next_unpaid"]["expected_total_minor"], 195_661);
    assert!(row["last_payment"].is_null());
    assert_eq!(row["remaining_balance_minor"], 10_000_000);

    // Status filter works.
    let draft_res = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "list_loans", "arguments": { "status": "draft" } }
        }),
    )
    .await;
    assert!(
        draft_res["result"]["structuredContent"]["loans"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // get_loan via MCP returns unpaid periods through default 31-day horizon (Feb, Mar, Apr, May).
    let detail = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "get_loan", "arguments": { "id": loan_id } }
        }),
    )
    .await;
    let unpaid = detail["result"]["structuredContent"]["unpaid_periods"]
        .as_array()
        .unwrap();
    let nums: Vec<i64> = unpaid.iter().map(|p| p["period_number"].as_i64().unwrap()).collect();
    assert_eq!(nums, vec![1, 2, 3, 4]);
    assert_eq!(unpaid[0]["overdue"], true);
    assert_eq!(unpaid[0]["expected_total_minor"], 195_661);
    assert_eq!(unpaid[0]["escrow_minor"], 0);
    assert_eq!(unpaid[3]["overdue"], false);

    // Legacy Rails clients pass `loan_id`; the verb adapter maps it to `id`.
    let legacy = mcp_call(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "get_loan", "arguments": { "loan_id": loan_id } }
        }),
    )
    .await;
    assert_eq!(
        legacy["result"]["structuredContent"], detail["result"]["structuredContent"],
        "get_loan with loan_id must match get_loan with id"
    );

    // Tenant isolation: other company cannot read this loan.
    let err = app.run(&owner, other_c, "loan.get", json!({ "id": loan_id })).await;
    assert_eq!(code(err), "not_found");
}
