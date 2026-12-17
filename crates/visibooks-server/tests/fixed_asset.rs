mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

struct AssetAccounts {
    cash: Uuid,
    fixed_asset: Uuid,
    accum_depr: Uuid,
    depr_expense: Uuid,
    loan_liability: Uuid,
    interest_expense: Uuid,
}

async fn setup_accounts(app: &TestApp, owner: &Actor, company: Uuid) -> AssetAccounts {
    let cash = create_account(
        app,
        owner,
        company,
        json!({ "name": "Operating Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let fixed_asset = create_account(
        app,
        owner,
        company,
        json!({ "name": "Machinery & Equipment", "number": "1510", "account_type": "asset", "sub_type": "fixed_asset" }),
    )
    .await;
    let accum_depr = create_account(
        app,
        owner,
        company,
        json!({
            "name": "Accumulated Depreciation",
            "number": "1590",
            "account_type": "asset",
            "sub_type": "contra_asset",
            "normal_balance": "credit"
        }),
    )
    .await;
    let depr_expense = create_account(
        app,
        owner,
        company,
        json!({ "name": "Depreciation Expense", "number": "5710", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let loan_liability = create_account(
        app,
        owner,
        company,
        json!({ "name": "Equipment Note Payable", "number": "2510", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let interest_expense = create_account(
        app,
        owner,
        company,
        json!({ "name": "Interest Expense", "number": "5910", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    AssetAccounts {
        cash,
        fixed_asset,
        accum_depr,
        depr_expense,
        loan_liability,
        interest_expense,
    }
}

#[tokio::test]
async fn create_auto_numbers_and_validates_draft_rules() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    let accts = setup_accounts(&app, &owner, c1).await;
    let accts2 = setup_accounts(&app, &owner, c2).await;

    // Auto-sequences FA-0001, FA-0002.
    let a1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Forklift",
                "cost_minor": 120_000,
                "life_months": 12,
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    assert_eq!(a1["fixed_asset"]["asset_number"], "FA-0001");
    assert_eq!(a1["fixed_asset"]["status"], "draft");
    assert_eq!(a1["fixed_asset"]["monthly_depreciation_minor"], 10_000);

    let a2 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Delivery Van",
                "category": "vehicle",
                "cost_minor": 120_000,
                "salvage_value_minor": 12_000,
                "life_months": 12,
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    assert_eq!(a2["fixed_asset"]["asset_number"], "FA-0002");
    assert_eq!(a2["fixed_asset"]["monthly_depreciation_minor"], 9_000);

    // Duplicate asset_number within same company refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "asset_number": "FA-0001",
                    "name": "Duplicate Number",
                    "cost_minor": 50_000,
                    "life_months": 12,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "duplicate_asset_number"
    );

    // Another company starts cleanly at FA-0001.
    let c2_a1 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "fixed_asset.create",
            json!({
                "name": "C2 Server",
                "cost_minor": 50_000,
                "life_months": 12,
                "asset_account_id": accts2.fixed_asset
            }),
        )
        .await,
    );
    assert_eq!(c2_a1["fixed_asset"]["asset_number"], "FA-0001");

    // Validation rules ported from spec/models/books/fixed_asset_spec.rb:
    // 1. Blank name
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "   ",
                    "cost_minor": 10_000,
                    "life_months": 12,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "invalid_name"
    );
    // 2. Cost <= 0
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Zero Cost",
                    "cost_minor": 0,
                    "life_months": 12,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "invalid_cost"
    );
    // 3. Life months <= 0 for depreciable asset
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Zero Life",
                    "cost_minor": 10_000,
                    "life_months": 0,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "invalid_life_months"
    );
    // 4. Land cannot use straight_line
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Lot 42",
                    "category": "land",
                    "depreciation_method": "straight_line",
                    "cost_minor": 400_000,
                    "life_months": 60,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "land_must_not_depreciate"
    );
    // 5. Land defaults to no_depreciation when method omitted
    let land = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Warehouse Parcel",
                "category": "land",
                "cost_minor": 400_000,
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    assert_eq!(land["fixed_asset"]["depreciation_method"], "no_depreciation");
    assert_eq!(land["fixed_asset"]["monthly_depreciation_minor"], 0);

    // 6. Opening balance requires opening_accum_depreciation_minor and opening_date
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Opening Mill",
                    "acquisition_source": "opening_balance",
                    "cost_minor": 120_000,
                    "life_months": 12,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "opening_accum_depreciation_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Opening Mill",
                    "acquisition_source": "opening_balance",
                    "cost_minor": 120_000,
                    "life_months": 12,
                    "opening_accum_depreciation_minor": 30_000,
                    "asset_account_id": accts.fixed_asset
                }),
            )
            .await
        ),
        "opening_date_required"
    );

    // 7. Cross-company account rejected
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.create",
                json!({
                    "name": "Wrong Company Account",
                    "cost_minor": 10_000,
                    "life_months": 12,
                    "asset_account_id": accts2.fixed_asset
                }),
            )
            .await
        ),
        "account_not_found"
    );
}

#[tokio::test]
async fn activate_cash_preview_and_commit_requires_explicit_payment_account() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let accts = setup_accounts(&app, &owner, c).await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "CNC Router",
                "cost_minor": 120_000,
                "salvage_value_minor": 0,
                "life_months": 12,
                "acquisition_source": "cash",
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["fixed_asset"]["id"].as_str().unwrap()).unwrap();

    // Cash activation MUST NOT guess a cash account; omitting payment_account_id refuses.
    assert_eq!(
        code(
            app.preview(&owner, c, "fixed_asset.activate", json!({ "id": id }))
                .await
        ),
        "payment_account_required"
    );

    // Books not opened yet -> ledger_start_date_missing.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "fixed_asset.activate",
                json!({ "id": id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "ledger_start_date_missing"
    );

    app.open_books(&owner, c, "2026-01-01").await;

    // Direct commit without preview/confirm_token is rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.activate",
                json!({ "id": id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "needs_confirmation"
    );

    // Preview returns capitalization entry + schedule + confirm_token and rolls back.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": id, "payment_account_id": accts.cash }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert!(preview["confirm_token"].as_str().is_some());
    assert_eq!(preview["capitalization_entry"]["total_debits"], 120_000);
    assert_eq!(preview["capitalization_entry"]["total_credits"], 120_000);
    let lines = preview["capitalization_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], accts.fixed_asset.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 120_000);
    assert_eq!(lines[1]["account_id"], accts.cash.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 120_000);
    assert_eq!(preview["schedule"].as_array().unwrap().len(), 12);

    // Asset is still draft after preview rollback.
    let still_draft = TestApp::ok(app.run(&owner, c, "fixed_asset.get", json!({ "id": id })).await);
    assert_eq!(still_draft["fixed_asset"]["status"], "draft");
    assert!(still_draft["fixed_asset"]["in_service_journal_entry_id"].is_null());

    // Confirm commits activation + capitalization JE.
    let activated = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": id, "payment_account_id": accts.cash }),
        )
        .await,
    );
    assert_eq!(activated["fixed_asset"]["status"], "active");
    assert!(activated["fixed_asset"]["capitalization_confirmed_at"].is_string());
    assert!(activated["fixed_asset"]["activated_at"].is_string());
    assert!(activated["fixed_asset"]["in_service_journal_entry_id"].is_string());
    assert_eq!(activated["fixed_asset"]["depreciation_start_date"], "2026-03-01");
    assert_eq!(activated["fixed_asset"]["depreciation_end_date"], "2027-02-28");
    assert_eq!(activated["capitalization_entry"]["status"], "posted");

    // Re-activating an active asset is refused.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "fixed_asset.activate",
                json!({ "id": id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "asset_not_draft"
    );

    // Wrong account subtype rejected on activation (ported from activate_spec.rb).
    let wrong_acct_asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Wrong Asset Subtype",
                "cost_minor": 50_000,
                "life_months": 12,
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.cash,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let wrong_id = Uuid::parse_str(wrong_acct_asset["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "fixed_asset.activate",
                json!({ "id": wrong_id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "invalid_asset_account_sub_type"
    );

    // Closed period refuses capitalization.
    let closed_period = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let closed_pid = Uuid::parse_str(closed_period["period"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": closed_pid })).await);
    let apr_asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "April Equipment",
                "cost_minor": 60_000,
                "life_months": 12,
                "placed_in_service_date": "2026-04-10",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let apr_id = Uuid::parse_str(apr_asset["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "fixed_asset.activate",
                json!({ "id": apr_id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "period_not_open"
    );
}

#[tokio::test]
async fn activate_loan_financed_opening_balance_land_and_bill_refusal() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let accts = setup_accounts(&app, &owner, c).await;
    app.open_books(&owner, c, "2026-01-01").await;

    // Create a borrowed loan for loan_financed activation.
    let loan_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "loan.create",
            json!({
                "name": "Truck Note",
                "principal_minor": 400_000,
                "annual_rate_millipercent": 6_000,
                "term_months": 36,
                "origination_date": "2026-02-01",
                "first_payment_date": "2026-03-01",
                "liability_account_id": accts.loan_liability,
                "interest_account_id": accts.interest_expense,
                "cash_account_id": accts.cash
            }),
        )
        .await,
    );
    let loan_id = Uuid::parse_str(loan_res["loan"]["id"].as_str().unwrap()).unwrap();

    // 1. loan_financed without linked loan refuses with loan_required.
    let unlinked = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Unlinked Truck",
                "category": "vehicle",
                "acquisition_source": "loan_financed",
                "cost_minor": 500_000,
                "life_months": 60,
                "placed_in_service_date": "2026-02-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let unlinked_id = Uuid::parse_str(unlinked["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.preview(&owner, c, "fixed_asset.activate", json!({ "id": unlinked_id }))
                .await
        ),
        "loan_required"
    );

    // Link the loan and activate -> credits loan.liability_account_id.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.update",
            json!({ "id": unlinked_id, "loan_id": loan_id }),
        )
        .await,
    );
    let loan_act = TestApp::ok(
        app.confirm(&owner, c, "fixed_asset.activate", json!({ "id": unlinked_id }))
            .await,
    );
    let lines = loan_act["capitalization_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], accts.fixed_asset.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[1]["account_id"], accts.loan_liability.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(loan_act["fixed_asset"]["economics"]["loan_balance_minor"], 400_000);
    assert_eq!(loan_act["fixed_asset"]["economics"]["equity_in_asset_minor"], 100_000);

    // 2. opening_balance -> 3 lines: Dr Asset (120_000), Cr Accum Depr (30_000), Cr Opening Equity (90_000).
    let ob_asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Existing Press",
                "acquisition_source": "opening_balance",
                "cost_minor": 120_000,
                "salvage_value_minor": 0,
                "life_months": 12,
                "placed_in_service_date": "2025-01-01",
                "opening_date": "2026-01-01",
                "opening_accum_depreciation_minor": 30_000,
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let ob_id = Uuid::parse_str(ob_asset["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    let ob_act = TestApp::ok(
        app.confirm(&owner, c, "fixed_asset.activate", json!({ "id": ob_id }))
            .await,
    );
    assert_eq!(ob_act["fixed_asset"]["status"], "active");
    assert_eq!(ob_act["capitalization_entry"]["entry_date"], "2026-01-01");
    let ob_lines = ob_act["capitalization_entry"]["lines"].as_array().unwrap();
    assert_eq!(ob_lines.len(), 3);
    assert_eq!(ob_lines[0]["side"], "debit");
    assert_eq!(ob_lines[0]["amount"], 120_000);
    assert_eq!(ob_lines[1]["side"], "credit");
    assert_eq!(ob_lines[1]["amount"], 30_000);
    assert_eq!(ob_lines[1]["account_id"], accts.accum_depr.to_string());
    assert_eq!(ob_lines[2]["side"], "credit");
    assert_eq!(ob_lines[2]["amount"], 90_000);
    assert_eq!(ob_lines[2]["account_name"], "Opening Equity");
    assert_eq!(ob_act["fixed_asset"]["net_book_value_minor"], 90_000);
    assert_eq!(ob_act["schedule"].as_array().unwrap().len(), 9); // 90_000 remaining / 10_000 per month

    // 3. Land (no_depreciation) activates with no accum/expense accounts and empty schedule.
    let land = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "South Acreage",
                "category": "land",
                "depreciation_method": "no_depreciation",
                "cost_minor": 400_000,
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    let land_id = Uuid::parse_str(land["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    let land_act = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": land_id, "payment_account_id": accts.cash }),
        )
        .await,
    );
    assert_eq!(land_act["fixed_asset"]["status"], "active");
    assert_eq!(land_act["fixed_asset"]["depreciation_status"], "none");
    assert!(land_act["schedule"].as_array().unwrap().is_empty());

    // Posting depreciation on land is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.post_depreciation",
                json!({ "id": land_id, "through_date": "2026-12-31" }),
            )
            .await
        ),
        "asset_not_depreciable"
    );

    // 4. bill acquisition refuses with bills_not_available until #86 lands.
    let bill_asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Billed Server",
                "acquisition_source": "bill",
                "cost_minor": 80_000,
                "life_months": 24,
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let bill_id = Uuid::parse_str(bill_asset["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.preview(&owner, c, "fixed_asset.activate", json!({ "id": bill_id }))
                .await
        ),
        "bills_not_available"
    );
}

#[tokio::test]
async fn post_depreciation_last_month_remainder_idempotency_and_batch() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let accts = setup_accounts(&app, &owner, c).await;
    app.open_books(&owner, c, "2026-01-01").await;
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap());

    // $100.00 (10_000 cents) over 3 months -> 3_333, 3_333, 3_334 (last month takes +1 cent).
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "3D Printer",
                "cost_minor": 10_000,
                "salvage_value_minor": 0,
                "life_months": 3,
                "placed_in_service_date": "2026-01-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": id, "payment_account_id": accts.cash }),
        )
        .await,
    );

    // Before posting depreciation as of 2026-04-15, status is out_of_sync (0 posted vs 10_000 expected).
    let before = TestApp::ok(app.run(&owner, c, "fixed_asset.get", json!({ "id": id })).await);
    assert_eq!(before["fixed_asset"]["depreciation_status"], "out_of_sync");
    assert_eq!(before["fixed_asset"]["expected_accum_depreciation_minor"], 10_000);

    // Post through Feb 28 -> posts Jan (3_333) and Feb (3_333).
    let first = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.post_depreciation",
            json!({ "id": id, "through_date": "2026-02-28" }),
        )
        .await,
    );
    let first_posted = first["posted"].as_array().unwrap();
    assert_eq!(first_posted.len(), 2);
    assert_eq!(first_posted[0]["period_number"], 1);
    assert_eq!(first_posted[0]["depreciation_date"], "2026-01-31");
    assert_eq!(first_posted[0]["amount_minor"], 3_333);
    assert_eq!(first_posted[1]["period_number"], 2);
    assert_eq!(first_posted[1]["depreciation_date"], "2026-02-28");
    assert_eq!(first_posted[1]["amount_minor"], 3_333);
    assert_eq!(first["fixed_asset"]["depreciation_status"], "in_sync");
    assert_eq!(first["fixed_asset"]["net_book_value_minor"], 3_334);

    // Re-running through Feb 28 is idempotent (no duplicates, returns no_change).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.post_depreciation",
                json!({ "id": id, "through_date": "2026-02-28" }),
            )
            .await
        ),
        "no_change"
    );

    // Post through Mar 31 -> skips 2 already posted, posts Month 3 with remainder 3_334!
    let second = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.post_depreciation",
            json!({ "id": id, "through_date": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(second["already_posted_count"], 2);
    let second_posted = second["posted"].as_array().unwrap();
    assert_eq!(second_posted.len(), 1);
    assert_eq!(second_posted[0]["period_number"], 3);
    assert_eq!(second_posted[0]["depreciation_date"], "2026-03-31");
    assert_eq!(second_posted[0]["amount_minor"], 3_334);
    assert_eq!(second["fixed_asset"]["posted_accum_depreciation_minor"], 10_000);
    assert_eq!(second["fixed_asset"]["net_book_value_minor"], 0);
    assert_eq!(second["fixed_asset"]["depreciation_status"], "completed");
    assert_eq!(second["fixed_asset"]["last_depreciation_posted_on"], "2026-03-31");

    // Verify trial balance reflects the exact depreciation totals.
    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-03-31" }))
            .await,
    );
    let tb_rows = tb["accounts"].as_array().unwrap();
    let exp_row = tb_rows
        .iter()
        .find(|r| r["account_id"] == accts.depr_expense.to_string())
        .unwrap();
    assert_eq!(exp_row["debit_total"], 10_000);
    let accum_row = tb_rows
        .iter()
        .find(|r| r["account_id"] == accts.accum_depr.to_string())
        .unwrap();
    assert_eq!(accum_row["credit_total"], 10_000);

    // Batch mode (id omitted) posts across all active depreciable assets.
    let second_asset = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Laptop",
                "category": "technology",
                "cost_minor": 24_000,
                "life_months": 12,
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let id2 = Uuid::parse_str(second_asset["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": id2, "payment_account_id": accts.cash }),
        )
        .await,
    );

    let batch = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.post_depreciation",
            json!({ "through_date": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(batch["posted"].as_array().unwrap().len(), 1);
    assert_eq!(batch["posted"][0]["fixed_asset_id"], id2.to_string());
    assert_eq!(batch["posted"][0]["amount_minor"], 2_000);
    assert_eq!(batch["already_posted_count"], 3);
    assert!(batch["errors"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn update_delete_immutability_trigger_and_contact_merge() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let accts = setup_accounts(&app, &owner, c).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let vendor1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Acme Equipment LLC", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor1_id = Uuid::parse_str(vendor1["contact"]["id"].as_str().unwrap()).unwrap();
    let vendor2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Acme Equipment", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor2_id = Uuid::parse_str(vendor2["contact"]["id"].as_str().unwrap()).unwrap();

    // Draft create, update any field, and delete draft.
    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Temp Draft",
                "cost_minor": 50_000,
                "life_months": 12,
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    let draft_id = Uuid::parse_str(draft["fixed_asset"]["id"].as_str().unwrap()).unwrap();

    let draft_upd = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.update",
            json!({ "id": draft_id, "name": "Renamed Draft", "cost_minor": 60_000 }),
        )
        .await,
    );
    assert_eq!(draft_upd["fixed_asset"]["name"], "Renamed Draft");
    assert_eq!(draft_upd["fixed_asset"]["cost_minor"], 60_000);

    // Self-parenting refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.update",
                json!({ "id": draft_id, "parent_asset_id": draft_id }),
            )
            .await
        ),
        "invalid_parent_asset"
    );

    // Delete draft succeeds via confirm.
    TestApp::ok(
        app.confirm(&owner, c, "fixed_asset.delete", json!({ "id": draft_id }))
            .await,
    );
    assert_eq!(
        code(app.run(&owner, c, "fixed_asset.get", json!({ "id": draft_id })).await),
        "not_found"
    );

    // Active asset: operational metadata editable, accounting fields locked, delete refused.
    let active_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Active Lathe",
                "cost_minor": 120_000,
                "life_months": 12,
                "placed_in_service_date": "2026-02-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense,
                "vendor_contact_id": vendor2_id
            }),
        )
        .await,
    );
    let active_id = Uuid::parse_str(active_res["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": active_id, "payment_account_id": accts.cash }),
        )
        .await,
    );

    // Non-operational edit refused with asset_locked.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.update",
                json!({ "id": active_id, "cost_minor": 999_000 }),
            )
            .await
        ),
        "asset_locked"
    );

    // Operational metadata edit succeeds.
    let op_upd = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.update",
            json!({
                "id": active_id,
                "location": "Shop Floor Bay 3",
                "serial_number": "SN-4410",
                "assigned_to": "Fabrication",
                "description": "Updated operational notes"
            }),
        )
        .await,
    );
    assert_eq!(op_upd["fixed_asset"]["location"], "Shop Floor Bay 3");
    assert_eq!(op_upd["fixed_asset"]["serial_number"], "SN-4410");

    // Delete active refused.
    assert_eq!(
        code(
            app.preview(&owner, c, "fixed_asset.delete", json!({ "id": active_id }))
                .await
        ),
        "asset_not_draft"
    );

    // Disposed asset: create a second active asset, mark disposed in DB to test the
    // immutability trigger directly (disposal workflow is issue #118).
    let disposed_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Retired Press",
                "cost_minor": 100_000,
                "life_months": 12,
                "placed_in_service_date": "2026-02-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense,
                "vendor_contact_id": vendor2_id
            }),
        )
        .await,
    );
    let disposed_id = Uuid::parse_str(disposed_res["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": disposed_id, "payment_account_id": accts.cash }),
        )
        .await,
    );

    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query("UPDATE fixed_assets SET status = 'disposed' WHERE id = $1")
            .bind(disposed_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Command refuses modifying disposed asset.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.update",
                json!({ "id": disposed_id, "location": "Scrap Yard" }),
            )
            .await
        ),
        "asset_immutable"
    );

    // DB trigger itself blocks direct SQL UPDATE and DELETE on disposed asset.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let upd_err = sqlx::query("UPDATE fixed_assets SET location = 'Tampered' WHERE id = $1")
            .bind(disposed_id)
            .execute(&mut *tx)
            .await;
        assert!(upd_err.is_err(), "trigger must block UPDATE on disposed asset");
        tx.rollback().await.unwrap();

        let mut tx2 = app.store.begin(c).await.unwrap();
        let del_err = sqlx::query("DELETE FROM fixed_assets WHERE id = $1")
            .bind(disposed_id)
            .execute(&mut *tx2)
            .await;
        assert!(del_err.is_err(), "trigger must block DELETE on disposed asset");
        tx2.rollback().await.unwrap();
    }

    // contact.merge reassigns vendor_contact_id across BOTH active AND disposed fixed assets!
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "contact.merge",
            json!({ "survivor_contact_id": vendor1_id, "merged_contact_id": vendor2_id }),
        )
        .await,
    );
    let active_after = TestApp::ok(app.run(&owner, c, "fixed_asset.get", json!({ "id": active_id })).await);
    assert_eq!(active_after["fixed_asset"]["vendor_contact_id"], vendor1_id.to_string());
    let disposed_after = TestApp::ok(
        app.run(&owner, c, "fixed_asset.get", json!({ "id": disposed_id }))
            .await,
    );
    assert_eq!(
        disposed_after["fixed_asset"]["vendor_contact_id"],
        vendor1_id.to_string()
    );
}

#[tokio::test]
async fn register_list_permissions_and_rls_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let other = app.person("Other").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&other).await;
    let accts = setup_accounts(&app, &owner, c1).await;
    app.open_books(&owner, c1, "2026-01-01").await;

    let parent = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Main Server Rack",
                "category": "technology",
                "cost_minor": 120_000,
                "life_months": 12,
                "placed_in_service_date": "2026-01-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense
            }),
        )
        .await,
    );
    let parent_id = Uuid::parse_str(parent["fixed_asset"]["id"].as_str().unwrap()).unwrap();

    let child = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "UPS Battery Unit",
                "category": "technology",
                "cost_minor": 24_000,
                "life_months": 12,
                "parent_asset_id": parent_id,
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    let child_id = Uuid::parse_str(child["fixed_asset"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.confirm(
            &owner,
            c1,
            "fixed_asset.activate",
            json!({ "id": parent_id, "payment_account_id": accts.cash }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.post_depreciation",
            json!({ "id": parent_id, "through_date": "2026-02-28" }),
        )
        .await,
    );

    // Register returns ordered rows + accurate totals.
    let reg = TestApp::ok(
        app.run(&owner, c1, "fixed_asset.register", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    let rows = reg["register"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["asset_number"], "FA-0001");
    assert_eq!(rows[0]["cost_minor"], 120_000);
    assert_eq!(rows[0]["posted_accum_depreciation_minor"], 20_000);
    assert_eq!(rows[0]["net_book_value_minor"], 100_000);
    assert_eq!(rows[0]["depreciation_status"], "in_sync");
    assert_eq!(rows[1]["asset_number"], "FA-0002");
    assert_eq!(rows[1]["status"], "draft");
    assert_eq!(rows[1]["posted_accum_depreciation_minor"], 0);
    assert_eq!(rows[1]["net_book_value_minor"], 24_000);
    assert_eq!(reg["totals"]["asset_count"], 2);
    assert_eq!(reg["totals"]["total_cost_minor"], 144_000);
    assert_eq!(reg["totals"]["total_accumulated_depreciation_minor"], 20_000);
    assert_eq!(reg["totals"]["total_net_book_value_minor"], 124_000);

    // List with top_level: true returns only the parent and shows child_count = 1.
    let top = TestApp::ok(
        app.run(&owner, c1, "fixed_asset.list", json!({ "top_level": true }))
            .await,
    );
    assert_eq!(top["fixed_assets"].as_array().unwrap().len(), 1);
    assert_eq!(top["fixed_assets"][0]["child_count"], 1);

    // Get parent includes child_assets.
    let detail = TestApp::ok(app.run(&owner, c1, "fixed_asset.get", json!({ "id": parent_id })).await);
    assert_eq!(detail["child_assets"].as_array().unwrap().len(), 1);
    assert_eq!(detail["child_assets"][0]["id"], child_id.to_string());

    // Agent permissions: Prepare agent can read/create/update, cannot activate/delete/post_depreciation.
    let (agent, _key) = app.agent(c1, &owner, &[Permission::Read, Permission::Prepare]).await;
    TestApp::ok(app.run(&agent, c1, "fixed_asset.register", json!({})).await);
    let agent_draft = TestApp::ok(
        app.run(
            &agent,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Agent Prepared Desk",
                "category": "furniture",
                "cost_minor": 15_000,
                "life_months": 36,
                "asset_account_id": accts.fixed_asset
            }),
        )
        .await,
    );
    let agent_draft_id = Uuid::parse_str(agent_draft["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        code(
            app.preview(
                &agent,
                c1,
                "fixed_asset.activate",
                json!({ "id": agent_draft_id, "payment_account_id": accts.cash }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(&agent, c1, "fixed_asset.delete", json!({ "id": agent_draft_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&agent, c1, "fixed_asset.post_depreciation", json!({ "id": parent_id }),)
                .await
        ),
        "person_only"
    );

    // Cross-company RLS isolation.
    assert_eq!(
        code(app.run(&other, c2, "fixed_asset.get", json!({ "id": parent_id })).await),
        "not_found"
    );
    let c2_reg = TestApp::ok(app.run(&other, c2, "fixed_asset.register", json!({})).await);
    assert!(c2_reg["register"].as_array().unwrap().is_empty());
}

// ============================================================================
// Issue #118: Fixed asset disposal and asset lifecycle events
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn create_and_activate_opening_asset(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    accts: &AssetAccounts,
    name: &str,
    cost_minor: i64,
    opening_accum: i64,
    gain_loss_account_id: Option<Uuid>,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "fixed_asset.create",
            json!({
                "name": name,
                "acquisition_source": "opening_balance",
                "cost_minor": cost_minor,
                "salvage_value_minor": 0,
                "life_months": 60,
                "placed_in_service_date": "2026-01-01",
                "opening_date": "2026-01-01",
                "opening_accum_depreciation_minor": opening_accum,
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense,
                "gain_loss_account_id": gain_loss_account_id,
            }),
        )
        .await,
    );
    let asset_id = Uuid::parse_str(created["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(owner, company, "fixed_asset.activate", json!({ "id": asset_id }))
            .await,
    );
    asset_id
}

#[tokio::test]
async fn dispose_preview_gain_loss_scrap_breakeven_and_validations() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    app.open_books(&owner, c2, "2026-01-01").await;
    let accts = setup_accounts(&app, &owner, c1).await;
    let accts2 = setup_accounts(&app, &owner, c2).await;

    let gain_loss_acct = create_account(
        &app,
        &owner,
        c1,
        json!({
            "name": "Gain/Loss on Disposal",
            "number": "4910",
            "account_type": "revenue",
            "sub_type": "other_income"
        }),
    )
    .await;
    let c2_gain_loss = create_account(
        &app,
        &owner,
        c2,
        json!({
            "name": "C2 Gain/Loss",
            "number": "4910",
            "account_type": "revenue",
            "sub_type": "other_income"
        }),
    )
    .await;

    // 1. Gain case (ported from dispose_spec.rb):
    //    cost 100k, accum 40k (NBV 60k), proceeds 80k -> gain 20k Cr.
    let asset_gain =
        create_and_activate_opening_asset(&app, &owner, c1, &accts, "Forklift Gain", 100_000, 40_000, None).await;

    let dispose_gain_input = json!({
        "id": asset_gain,
        "disposal_date": "2026-06-15",
        "disposal_method": "sale",
        "disposal_proceeds_minor": 80_000,
        "proceeds_account_id": accts.cash,
        "gain_loss_account_id": gain_loss_acct,
    });

    // Direct run without confirmation is refused (RiskTier::Confirmed).
    assert_eq!(
        code(
            app.run(&owner, c1, "fixed_asset.dispose", dispose_gain_input.clone())
                .await
        ),
        "needs_confirmation"
    );

    // Preview returns disposal entry + summary + confirm_token and rolls back.
    let preview = TestApp::ok(
        app.preview(&owner, c1, "fixed_asset.dispose", dispose_gain_input.clone())
            .await,
    );
    assert!(preview["confirm_token"].as_str().is_some());
    assert_eq!(preview["fixed_asset"]["status"], "disposed");
    assert_eq!(preview["summary"]["net_book_value_minor"], 60_000);
    assert_eq!(preview["summary"]["gain_loss_minor"], 20_000);
    assert_eq!(preview["disposal_entry"]["status"], "posted");

    // Verify rollback after preview: asset is still active and has no events.
    let still_active = TestApp::ok(
        app.run(&owner, c1, "fixed_asset.get", json!({ "id": asset_gain }))
            .await,
    );
    assert_eq!(still_active["fixed_asset"]["status"], "active");
    assert!(still_active["asset_events"].as_array().unwrap().is_empty());

    // Confirm commits the disposal.
    let disposed = TestApp::ok(
        app.confirm(&owner, c1, "fixed_asset.dispose", dispose_gain_input.clone())
            .await,
    );
    assert_eq!(disposed["fixed_asset"]["status"], "disposed");
    assert_eq!(disposed["fixed_asset"]["disposal_date"], "2026-06-15");
    assert_eq!(disposed["fixed_asset"]["disposal_method"], "sale");
    assert_eq!(disposed["fixed_asset"]["disposal_proceeds_minor"], 80_000);
    let je_id = disposed["disposal_entry"]["id"].as_str().unwrap();
    assert_eq!(disposed["fixed_asset"]["disposal_journal_entry_id"], je_id);
    assert_eq!(disposed["disposal_entry"]["status"], "posted");
    assert_eq!(disposed["disposal_entry"]["total_debits"], 120_000);
    assert_eq!(disposed["disposal_entry"]["total_credits"], 120_000);

    let lines = disposed["disposal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["account_id"], accts.cash.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 80_000);
    assert_eq!(lines[1]["account_id"], accts.accum_depr.to_string());
    assert_eq!(lines[1]["side"], "debit");
    assert_eq!(lines[1]["amount"], 40_000);
    assert_eq!(lines[2]["account_id"], accts.fixed_asset.to_string());
    assert_eq!(lines[2]["side"], "credit");
    assert_eq!(lines[2]["amount"], 100_000);
    assert_eq!(lines[3]["account_id"], gain_loss_acct.to_string());
    assert_eq!(lines[3]["side"], "credit");
    assert_eq!(lines[3]["amount"], 20_000);

    // Disposal asset event was automatically created and linked to the disposal JE.
    assert_eq!(disposed["disposal_event"]["event_type"], "disposal");
    assert_eq!(disposed["disposal_event"]["event_date"], "2026-06-15");
    assert_eq!(disposed["disposal_event"]["journal_entry_id"], je_id);
    assert_eq!(disposed["disposal_event"]["notes"], "Asset disposed via sale");

    // Disposing an already-disposed asset is refused; updating it is refused (immutable).
    assert_eq!(
        code(app.preview(&owner, c1, "fixed_asset.dispose", dispose_gain_input).await),
        "asset_not_active"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.update",
                json!({ "id": asset_gain, "location": "Scrap Yard" }),
            )
            .await
        ),
        "asset_immutable"
    );

    // 2. Loss case (ported from dispose_spec.rb):
    //    cost 100k, accum 20k (NBV 80k), proceeds 50k -> loss 30k Dr.
    let asset_loss = create_and_activate_opening_asset(
        &app,
        &owner,
        c1,
        &accts,
        "Forklift Loss",
        100_000,
        20_000,
        Some(gain_loss_acct),
    )
    .await;
    // Uses the asset's own gain_loss_account_id when omitted from dispose input.
    let loss_input = json!({
        "id": asset_loss,
        "disposal_date": "2026-06-15",
        "disposal_method": "sale",
        "disposal_proceeds_minor": 50_000,
        "proceeds_account_id": accts.cash,
    });
    let loss_res = TestApp::ok(app.confirm(&owner, c1, "fixed_asset.dispose", loss_input).await);
    assert_eq!(loss_res["summary"]["gain_loss_minor"], -30_000);
    let loss_lines = loss_res["disposal_entry"]["lines"].as_array().unwrap();
    let gl_line = loss_lines
        .iter()
        .find(|l| l["account_id"] == gain_loss_acct.to_string())
        .unwrap();
    assert_eq!(gl_line["side"], "debit");
    assert_eq!(gl_line["amount"], 30_000);

    // 3. Zero proceeds / scrap case (ported from dispose_spec.rb):
    //    cost 100k, accum 60k (NBV 40k), proceeds 0 -> no proceeds line, loss 40k Dr.
    let asset_scrap =
        create_and_activate_opening_asset(&app, &owner, c1, &accts, "Scrapped Lathe", 100_000, 60_000, None).await;

    // Without explicit, asset, or company-default gain/loss account -> refused.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_scrap,
                    "disposal_date": "2026-06-15",
                    "disposal_method": "scrap",
                    "disposal_proceeds_minor": 0,
                }),
            )
            .await
        ),
        "gain_loss_account_required"
    );

    // Configure company default gain/loss account (rejects cross-company account!).
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "settings.update",
                json!({ "default_gain_loss_account_id": c2_gain_loss }),
            )
            .await
        ),
        "account_not_found"
    );
    let set_res = TestApp::ok(
        app.run(
            &owner,
            c1,
            "settings.update",
            json!({ "default_gain_loss_account_id": gain_loss_acct }),
        )
        .await,
    );
    assert_eq!(
        set_res["settings"]["default_gain_loss_account_id"],
        gain_loss_acct.to_string()
    );

    // Now scrap disposal succeeds using the company default gain/loss account, with no proceeds_account_id.
    let scrap_input = json!({
        "id": asset_scrap,
        "disposal_date": "2026-06-15",
        "disposal_method": "scrap",
        "disposal_proceeds_minor": 0,
    });
    let scrap_res = TestApp::ok(app.confirm(&owner, c1, "fixed_asset.dispose", scrap_input).await);
    let scrap_lines = scrap_res["disposal_entry"]["lines"].as_array().unwrap();
    assert_eq!(scrap_lines.len(), 3);
    assert!(scrap_lines.iter().all(|l| l["memo"] != "Disposal proceeds"));
    let scrap_loss = scrap_lines
        .iter()
        .find(|l| l["account_id"] == gain_loss_acct.to_string())
        .unwrap();
    assert_eq!(scrap_loss["side"], "debit");
    assert_eq!(scrap_loss["amount"], 40_000);

    // 4. Don't carry over: proceeds > 0 without proceeds_account_id is refused (never omits cash line),
    //    cross-company / invalid proceeds_account_id or gain_loss_account_id refused,
    //    disposal date before placed_in_service_date refused, draft asset refused, agent refused.
    let asset_checks =
        create_and_activate_opening_asset(&app, &owner, c1, &accts, "Check Asset", 100_000, 40_000, None).await;

    // Missing proceeds_account_id when proceeds > 0
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_checks,
                    "disposal_date": "2026-06-15",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 50_000,
                }),
            )
            .await
        ),
        "proceeds_account_required"
    );
    // Cross-company proceeds_account_id
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_checks,
                    "disposal_date": "2026-06-15",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 50_000,
                    "proceeds_account_id": accts2.cash,
                }),
            )
            .await
        ),
        "account_not_found"
    );
    // Expense account used as proceeds_account_id
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_checks,
                    "disposal_date": "2026-06-15",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 50_000,
                    "proceeds_account_id": accts.depr_expense,
                }),
            )
            .await
        ),
        "invalid_proceeds_account_type"
    );
    // Disposal date before placed_in_service_date (2026-01-01)
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_checks,
                    "disposal_date": "2025-12-31",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 50_000,
                    "proceeds_account_id": accts.cash,
                }),
            )
            .await
        ),
        "disposal_date_before_in_service"
    );
    // Draft asset cannot be disposed
    let draft = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.create",
            json!({
                "name": "Draft Only",
                "cost_minor": 20_000,
                "life_months": 12,
                "placed_in_service_date": "2026-01-01",
                "asset_account_id": accts.fixed_asset,
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": draft["fixed_asset"]["id"],
                    "disposal_date": "2026-06-15",
                    "disposal_method": "donation",
                }),
            )
            .await
        ),
        "asset_not_active"
    );
    // Agent cannot dispose (person_only)
    let (agent, _) = app
        .agent(c1, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    assert_eq!(
        code(
            app.preview(
                &agent,
                c1,
                "fixed_asset.dispose",
                json!({
                    "id": asset_checks,
                    "disposal_date": "2026-06-15",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 60_000,
                    "proceeds_account_id": accts.cash,
                }),
            )
            .await
        ),
        "person_only"
    );

    // Break-even trade_in (proceeds == NBV 60_000): 3 lines, no gain/loss line.
    let even_input = json!({
        "id": asset_checks,
        "disposal_date": "2026-06-15",
        "disposal_method": "trade_in",
        "disposal_proceeds_minor": 60_000,
        "proceeds_account_id": accts.cash,
        "notes": "Traded in at book value",
    });
    let even_res = TestApp::ok(app.confirm(&owner, c1, "fixed_asset.dispose", even_input).await);
    assert_eq!(even_res["summary"]["gain_loss_minor"], 0);
    assert_eq!(even_res["disposal_entry"]["lines"].as_array().unwrap().len(), 3);
    assert_eq!(even_res["disposal_event"]["notes"], "Traded in at book value");
}

#[tokio::test]
async fn dispose_stops_future_depreciation_and_blocks_disposal_before_posted_depreciation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    app.set_now(Utc.with_ymd_and_hms(2026, 12, 31, 12, 0, 0).unwrap());
    let accts = setup_accounts(&app, &owner, c).await;
    let gain_loss_acct = create_account(
        &app,
        &owner,
        c,
        json!({
            "name": "Gain/Loss on Disposal",
            "number": "4920",
            "account_type": "revenue",
            "sub_type": "other_income"
        }),
    )
    .await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.create",
            json!({
                "name": "Delivery Truck",
                "cost_minor": 120_000,
                "salvage_value_minor": 0,
                "life_months": 12,
                "acquisition_source": "cash",
                "placed_in_service_date": "2026-03-01",
                "asset_account_id": accts.fixed_asset,
                "accum_depr_account_id": accts.accum_depr,
                "expense_account_id": accts.depr_expense,
                "gain_loss_account_id": gain_loss_acct,
            }),
        )
        .await,
    );
    let asset_id = Uuid::parse_str(created["fixed_asset"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "fixed_asset.activate",
            json!({ "id": asset_id, "payment_account_id": accts.cash }),
        )
        .await,
    );

    // Post 3 months of depreciation (Mar, Apr, May = 30,000).
    let dep = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.post_depreciation",
            json!({ "id": asset_id, "through_date": "2026-05-31" }),
        )
        .await,
    );
    assert_eq!(dep["posted"].as_array().unwrap().len(), 3);

    // Cannot dispose BEFORE already-posted May 31 depreciation.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "fixed_asset.dispose",
                json!({
                    "id": asset_id,
                    "disposal_date": "2026-05-15",
                    "disposal_method": "sale",
                    "disposal_proceeds_minor": 50_000,
                    "proceeds_account_id": accts.cash,
                }),
            )
            .await
        ),
        "depreciation_posted_after_disposal_date"
    );

    // Dispose on 2026-06-15 with proceeds 50,000 -> NBV = 120k - 30k = 90k -> loss = 40k.
    let disp_input = json!({
        "id": asset_id,
        "disposal_date": "2026-06-15",
        "disposal_method": "sale",
        "disposal_proceeds_minor": 50_000,
        "proceeds_account_id": accts.cash,
    });
    let disp_res = TestApp::ok(app.confirm(&owner, c, "fixed_asset.dispose", disp_input).await);
    assert_eq!(disp_res["summary"]["posted_accum_depreciation_minor"], 30_000);
    assert_eq!(disp_res["summary"]["net_book_value_minor"], 90_000);
    assert_eq!(disp_res["summary"]["gain_loss_minor"], -40_000);

    // Future depreciation is refused for the disposed asset and skipped in batch mode.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.post_depreciation",
                json!({ "id": asset_id, "through_date": "2026-12-31" }),
            )
            .await
        ),
        "asset_not_active"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "fixed_asset.post_depreciation",
                json!({ "through_date": "2026-12-31" }),
            )
            .await
        ),
        "no_change"
    );

    // Schedule in fixed_asset.get shows 3 posted months and 9 skipped months after disposal.
    let detail = TestApp::ok(
        app.run(
            &owner,
            c,
            "fixed_asset.get",
            json!({ "id": asset_id, "as_of": "2026-12-31" }),
        )
        .await,
    );
    let sched = detail["schedule"].as_array().unwrap();
    assert_eq!(sched.iter().filter(|r| r["posted"] == true).count(), 3);
    assert_eq!(sched.iter().filter(|r| r["skipped"] == true).count(), 9);
    assert_eq!(detail["fixed_asset"]["expected_accum_depreciation_minor"], 30_000);
}

#[tokio::test]
async fn asset_events_record_cost_validation_and_contact_merge() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    let accts = setup_accounts(&app, &owner, c1).await;
    let accts2 = setup_accounts(&app, &owner, c2).await;

    let repair_expense = create_account(
        &app,
        &owner,
        c1,
        json!({
            "name": "Repairs & Maintenance",
            "number": "5420",
            "account_type": "expense",
            "sub_type": "other_expense"
        }),
    )
    .await;
    let petty_cash = create_account(
        &app,
        &owner,
        c1,
        json!({
            "name": "Petty Cash",
            "number": "1020",
            "account_type": "asset",
            "sub_type": "cash"
        }),
    )
    .await;
    let inactive_expense = create_account(
        &app,
        &owner,
        c1,
        json!({
            "name": "Old Repair Expense",
            "number": "5499",
            "account_type": "expense",
            "sub_type": "other_expense"
        }),
    )
    .await;
    TestApp::ok(
        app.run(&owner, c1, "account.deactivate", json!({ "id": inactive_expense }))
            .await,
    );

    let vendor1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Apex Mechanics", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor1_id = Uuid::parse_str(vendor1["contact"]["id"].as_str().unwrap()).unwrap();
    let vendor2 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "contact.create",
            json!({ "name": "Apex Mechanics LLC", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor2_id = Uuid::parse_str(vendor2["contact"]["id"].as_str().unwrap()).unwrap();

    let asset_id = create_and_activate_opening_asset(&app, &owner, c1, &accts, "Press Machine", 80_000, 0, None).await;

    // Invalid cost <= 0 refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.add_event",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_type": "repair",
                    "event_date": "2026-04-10",
                    "cost_minor": 0,
                }),
            )
            .await
        ),
        "invalid_event_cost"
    );

    // Add an inspection (no cost) and a repair (with cost and vendor).
    let inspection = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.add_event",
            json!({
                "fixed_asset_id": asset_id,
                "event_type": "inspection",
                "event_date": "2026-03-05",
                "location": "Plant A",
                "notes": "Annual safety check passed",
            }),
        )
        .await,
    );
    let inspection_id = Uuid::parse_str(inspection["asset_event"]["id"].as_str().unwrap()).unwrap();

    let repair = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.add_event",
            json!({
                "fixed_asset_id": asset_id,
                "event_type": "repair",
                "event_date": "2026-04-10",
                "cost_minor": 12_500,
                "vendor_contact_id": vendor1_id,
                "notes": "Replaced hydraulic seal",
            }),
        )
        .await,
    );
    let repair_id = Uuid::parse_str(repair["asset_event"]["id"].as_str().unwrap()).unwrap();

    // list_events returns newest event_date first and supports event_type filter.
    let listed = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.list_events",
            json!({ "fixed_asset_id": asset_id }),
        )
        .await,
    );
    let events = listed["asset_events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["id"], repair_id.to_string());
    assert_eq!(events[1]["id"], inspection_id.to_string());

    let only_repairs = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.list_events",
            json!({ "fixed_asset_id": asset_id, "event_type": "repair" }),
        )
        .await,
    );
    assert_eq!(only_repairs["asset_events"].as_array().unwrap().len(), 1);

    // record_event_cost refuses events with no cost.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": inspection_id,
                    "expense_account_id": repair_expense,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "no_event_cost"
    );

    // Don't carry over: validate both accounts belong to company, are active, and have the right type.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": accts2.depr_expense,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "account_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": repair_expense,
                    "cash_account_id": accts2.cash,
                }),
            )
            .await
        ),
        "account_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": inactive_expense,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "account_inactive"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": accts.fixed_asset,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "invalid_expense_account_type"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": repair_expense,
                    "cash_account_id": accts.fixed_asset,
                }),
            )
            .await
        ),
        "invalid_cash_account_type"
    );

    // Closed period covering event_date is refused.
    let apr = TestApp::ok(
        app.run(
            &owner,
            c1,
            "period.create",
            json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
        )
        .await,
    );
    let apr_id = apr["period"]["id"].as_str().unwrap();
    TestApp::ok(app.run(&owner, c1, "period.close", json!({ "id": apr_id })).await);
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": repair_expense,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "period_locked"
    );

    // Reopen period and record event cost -> drafts JE and links it to the event.
    TestApp::ok(app.confirm(&owner, c1, "period.reopen", json!({ "id": apr_id })).await);

    let recorded = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.record_event_cost",
            json!({
                "fixed_asset_id": asset_id,
                "event_id": repair_id,
                "expense_account_id": repair_expense,
                "cash_account_id": petty_cash,
            }),
        )
        .await,
    );
    assert_eq!(recorded["journal_entry"]["status"], "draft");
    assert_eq!(recorded["journal_entry"]["entry_date"], "2026-04-10");
    assert_eq!(recorded["journal_entry"]["total_debits"], 12_500);
    assert_eq!(recorded["journal_entry"]["total_credits"], 12_500);
    let je_id = recorded["journal_entry"]["id"].as_str().unwrap();
    assert_eq!(recorded["asset_event"]["journal_entry_id"], je_id);
    let lines = recorded["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["account_id"], repair_expense.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 12_500);
    assert_eq!(lines[1]["account_id"], petty_cash.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 12_500);

    // Recording cost a second time is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "fixed_asset.record_event_cost",
                json!({
                    "fixed_asset_id": asset_id,
                    "event_id": repair_id,
                    "expense_account_id": repair_expense,
                    "cash_account_id": petty_cash,
                }),
            )
            .await
        ),
        "cost_already_recorded"
    );

    // Deleting the drafted cost entry unlinks it, so the cost can be recorded again.
    TestApp::ok(app.run(&owner, c1, "journal.delete", json!({ "id": je_id })).await);
    let rerecorded = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.record_event_cost",
            json!({
                "fixed_asset_id": asset_id,
                "event_id": repair_id,
                "expense_account_id": repair_expense,
                "cash_account_id": petty_cash,
            }),
        )
        .await,
    );
    assert_ne!(rerecorded["journal_entry"]["id"].as_str().unwrap(), je_id);

    // Contact merge reassigns fixed_asset_events.vendor_contact_id cleanly.
    TestApp::ok(
        app.confirm(
            &owner,
            c1,
            "contact.merge",
            json!({ "survivor_contact_id": vendor2_id, "merged_contact_id": vendor1_id }),
        )
        .await,
    );
    let after_merge = TestApp::ok(
        app.run(
            &owner,
            c1,
            "fixed_asset.list_events",
            json!({ "fixed_asset_id": asset_id, "event_type": "repair" }),
        )
        .await,
    );
    assert_eq!(
        after_merge["asset_events"][0]["vendor_contact_id"],
        vendor2_id.to_string()
    );
}
