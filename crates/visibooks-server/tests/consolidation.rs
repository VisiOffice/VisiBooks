mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::consolidation::{DUE_TO_OWNER_NAME, ELIMINATION_RULE_TAGGED_PAIR};
use visibooks_domain::invariants::CHECK_INTERCOMPANY_BALANCES_AGREE;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::organisations::OrganisationsClient;
use visibooks_store::access;

async fn create_company_named(app: &TestApp, owner: &Actor, name: &str, currency: &str) -> Uuid {
    let Actor::Person { person_id } = owner else {
        panic!("owner must be a person")
    };
    let mut tx = app.store.begin_unscoped().await.unwrap();
    let co = access::create_company_with_options(&mut tx, name, currency, 1, *person_id, app.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    co.id
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn post_entry(app: &TestApp, actor: &Actor, company: Uuid, date: &str, lines: Value) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({ "entry_date": date, "lines": lines }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
}

fn find_row<'a>(report: &'a Value, statement: &str, number: &str) -> Option<&'a Value> {
    report[statement]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == number)
}

fn find_failure<'a>(report: &'a Value, check: &str) -> Option<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == check)
}

/// Ported from Rails `consolidation_spec.rb`:
/// adds entities, eliminates tied intercompany pairs across both balance sheet
/// and income statement with lineage, keeps owner-facing balances as one
/// liability row (never eliminated), and foots both statements.
#[tokio::test]
async fn consolidates_tied_intercompany_pairs_and_keeps_owner_line() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let co_a = create_company_named(&app, &owner, "Northwind LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Southwind LLC", "USD").await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let b_bank = create_account(
        &app,
        &owner,
        co_b,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let a_rev = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let b_rent = create_account(
        &app,
        &owner,
        co_b,
        json!({ "number": "6100", "name": "Rent", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;
    let a_due_from = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "1300",
            "name": "Due from Southwind",
            "account_type": "asset",
            "sub_type": "other_asset",
            "counterparty_company_id": co_b,
        }),
    )
    .await;
    let b_due_to = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "2410",
            "name": "Due to Northwind",
            "account_type": "liability",
            "sub_type": "other_liability",
            "counterparty_company_id": co_a,
        }),
    )
    .await;
    let a_mgmt_fee = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "4100",
            "name": "Management fees from Southwind",
            "account_type": "revenue",
            "sub_type": "other_income",
            "counterparty_company_id": co_b,
        }),
    )
    .await;
    let b_mgmt_fee = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "6400",
            "name": "Management fees to Northwind",
            "account_type": "expense",
            "sub_type": "professional_fees",
            "counterparty_company_id": co_a,
        }),
    )
    .await;
    let _a_owner = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "2450",
            "name": "Owner Advances",
            "account_type": "liability",
            "sub_type": "other_liability",
            "faces_owner": true,
        }),
    )
    .await;
    let b_owner = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "2450",
            "name": "Owner Advances",
            "account_type": "liability",
            "sub_type": "other_liability",
            "faces_owner": true,
        }),
    )
    .await;

    // Outside revenue on A ($1,000), outside rent on B ($400).
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-10",
        json!([
            { "account_id": a_bank, "side": "debit", "amount": 100_000 },
            { "account_id": a_rev, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-10",
        json!([
            { "account_id": b_rent, "side": "debit", "amount": 40_000 },
            { "account_id": b_bank, "side": "credit", "amount": 40_000 },
        ]),
    )
    .await;
    // A charges B a $150 management fee, unpaid.
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-10",
        json!([
            { "account_id": a_due_from, "side": "debit", "amount": 15_000 },
            { "account_id": a_mgmt_fee, "side": "credit", "amount": 15_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-10",
        json!([
            { "account_id": b_mgmt_fee, "side": "debit", "amount": 15_000 },
            { "account_id": b_due_to, "side": "credit", "amount": 15_000 },
        ]),
    )
    .await;
    // Owner fronted $50 of rent for B.
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-10",
        json!([
            { "account_id": b_rent, "side": "debit", "amount": 5_000 },
            { "account_id": b_owner, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;

    let t = Utc.with_ymd_and_hms(2026, 3, 31, 16, 0, 0).unwrap();
    app.set_now(t);

    let events_a_before = TestApp::ok(app.run(&owner, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    let events_b_before = TestApp::ok(app.run(&owner, co_b, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    let r = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({
                "company_ids": [co_a, co_b],
                "from": "2026-03-01",
                "to": "2026-03-31",
            }),
        )
        .await,
    );

    assert_eq!(r["status"], "consolidated");
    assert_eq!(r["basis"], "accrual");
    assert_eq!(r["currency"], "USD");
    assert_eq!(r["from"], "2026-03-01");
    assert_eq!(r["to"], "2026-03-31");
    assert_eq!(r["mismatches"], json!([]));
    assert_eq!(r["meta"]["generated_at"], json!(t));
    assert_eq!(r["meta"]["schema_version"], 1);

    let a_key = co_a.to_string();
    let b_key = co_b.to_string();

    // Income statement: outside revenue 1,000, rent 450, 150 fee eliminated on both sides.
    assert_eq!(
        find_row(&r, "income_statement", "4000").unwrap()["consolidated_minor"],
        100_000
    );
    assert_eq!(
        find_row(&r, "income_statement", "6100").unwrap()["consolidated_minor"],
        45_000
    );
    let fee_rev = find_row(&r, "income_statement", "4100").unwrap();
    assert_eq!(fee_rev["per_entity"][&a_key], 15_000);
    assert_eq!(fee_rev["eliminations_minor"], -15_000);
    assert_eq!(fee_rev["consolidated_minor"], 0);
    assert_eq!(
        find_row(&r, "income_statement", "6400").unwrap()["consolidated_minor"],
        0
    );

    // Balance sheet: receivable and payable net out; bank sums across entities.
    assert_eq!(find_row(&r, "balance_sheet", "1300").unwrap()["consolidated_minor"], 0);
    assert_eq!(find_row(&r, "balance_sheet", "2410").unwrap()["consolidated_minor"], 0);
    let bank_row = find_row(&r, "balance_sheet", "1010").unwrap();
    assert_eq!(bank_row["per_entity"][&a_key], 100_000);
    assert_eq!(bank_row["per_entity"][&b_key], -40_000);
    assert_eq!(bank_row["consolidated_minor"], 60_000);

    // Owner row uses number derived from the accounts ("2450"), never hard-coded "2400".
    let owner_row = find_row(&r, "balance_sheet", "2450").expect("derived owner row 2450");
    assert_eq!(owner_row["name"], DUE_TO_OWNER_NAME);
    assert_eq!(owner_row["account_type"], "liability");
    assert_eq!(owner_row["eliminations_minor"], 0);
    assert_eq!(owner_row["consolidated_minor"], 5_000);
    assert!(find_row(&r, "balance_sheet", "2400").is_none());
    assert_eq!(r["due_to_owner"]["account_number"], "2450");
    assert_eq!(r["due_to_owner"]["total_minor"], 5_000);

    // Balance sheet earnings and income statement net income both equal $550.
    assert_eq!(r["balance_sheet"]["totals"]["earnings"]["consolidated_minor"], 55_000);
    let ni = &r["income_statement"]["totals"]["net_income"];
    assert_eq!(ni["per_entity"][&a_key], 115_000);
    assert_eq!(ni["per_entity"][&b_key], -60_000);
    assert_eq!(ni["eliminations_minor"], 0);
    assert_eq!(ni["consolidated_minor"], 55_000);

    // Two eliminations carrying both sides and exact lineage.
    let elims = r["eliminations"].as_array().unwrap();
    assert_eq!(elims.len(), 2);
    let bs_elim = elims.iter().find(|e| e["statement"] == "balance_sheet").unwrap();
    assert_eq!(bs_elim["amount_minor"], 15_000);
    assert_eq!(bs_elim["lineage"]["rule"], ELIMINATION_RULE_TAGGED_PAIR);
    assert_eq!(bs_elim["lineage"]["invariant"], CHECK_INTERCOMPANY_BALANCES_AGREE);
    let bs_side_nums: Vec<&str> = bs_elim["sides"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["account_number"].as_str().unwrap())
        .collect();
    assert!(bs_side_nums.contains(&"1300"));
    assert!(bs_side_nums.contains(&"2410"));

    // Read-only: zero events appended on either company.
    let events_a_after = TestApp::ok(app.run(&owner, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    let events_b_after = TestApp::ok(app.run(&owner, co_b, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_a_before, events_a_after);
    assert_eq!(events_b_before, events_b_after);
}

/// Ported from Rails `consolidation_spec.rb`:
/// untied pair is left in the columns (never plugged), status becomes `combined`.
#[tokio::test]
async fn untied_pair_is_not_eliminated_and_marks_report_combined() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let co_a = create_company_named(&app, &owner, "Cedar Ridge LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Maple Creek LLC", "USD").await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_due_from = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "1300",
            "name": "Due from Maple Creek",
            "account_type": "asset",
            "sub_type": "other_asset",
            "counterparty_company_id": co_b,
        }),
    )
    .await;
    let b_due_to = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "2410",
            "name": "Due to Cedar Ridge",
            "account_type": "liability",
            "sub_type": "other_liability",
            "counterparty_company_id": co_a,
        }),
    )
    .await;
    let a_fee = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "4100",
            "name": "Service fees from Maple Creek",
            "account_type": "revenue",
            "sub_type": "other_income",
            "counterparty_company_id": co_b,
        }),
    )
    .await;
    let b_fee = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "6400",
            "name": "Service fees to Cedar Ridge",
            "account_type": "expense",
            "sub_type": "professional_fees",
            "counterparty_company_id": co_a,
        }),
    )
    .await;

    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-10",
        json!([
            { "account_id": a_due_from, "side": "debit", "amount": 15_000 },
            { "account_id": a_fee, "side": "credit", "amount": 15_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-10",
        json!([
            { "account_id": b_fee, "side": "debit", "amount": 12_000 },
            { "account_id": b_due_to, "side": "credit", "amount": 12_000 },
        ]),
    )
    .await;

    let r = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({
                "company_ids": [co_a, co_b],
                "from": "2026-03-01",
                "to": "2026-03-31",
            }),
        )
        .await,
    );

    assert_eq!(r["status"], "combined");
    assert_eq!(r["eliminations"], json!([]));
    let mut diffs: Vec<i64> = r["mismatches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["difference_minor"].as_i64().unwrap())
        .collect();
    diffs.sort();
    assert_eq!(diffs, vec![-3_000, 3_000]);
    assert_eq!(
        find_row(&r, "balance_sheet", "1300").unwrap()["consolidated_minor"],
        15_000
    );
    assert_eq!(
        find_row(&r, "balance_sheet", "2410").unwrap()["consolidated_minor"],
        12_000
    );
}

/// Ported from Rails `consolidation_spec.rb` + Issue #109 "Don't carry over":
/// prior-period activity stays out of income statement but in balance sheet,
/// and a year-end closing entry inside `[from, to]` does NOT zero consolidated
/// income (unlike Rails' trial-balance-difference implementation).
#[tokio::test]
async fn respects_date_range_and_preserves_income_across_closing_entries() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let co_a = create_company_named(&app, &owner, "Eastwind LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Westwind LLC", "USD").await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let a_rev = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let a_re = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "3100", "name": "Retained Earnings", "account_type": "equity", "sub_type": "retained_earnings" }),
    )
    .await;

    // Prior-period revenue in February ($300).
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-02-10",
        json!([
            { "account_id": a_bank, "side": "debit", "amount": 30_000 },
            { "account_id": a_rev, "side": "credit", "amount": 30_000 },
        ]),
    )
    .await;

    // March report omits Feb revenue from income statement, keeps cash on balance sheet.
    let mar = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b], "from": "2026-03-01", "to": "2026-03-31" }),
        )
        .await,
    );
    assert!(find_row(&mar, "income_statement", "4000").is_none());
    assert_eq!(
        find_row(&mar, "balance_sheet", "1010").unwrap()["consolidated_minor"],
        30_000
    );

    // Post a closing entry on 2026-12-31 closing the $300 revenue into Retained Earnings.
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "period.create",
            json!({ "name": "Dec 2026", "start_date": "2026-12-01", "end_date": "2026-12-31" }),
        )
        .await,
    );
    let (agent, _key) = app.agent(co_a, &owner, &[Permission::Read, Permission::Prepare]).await;
    let prop = TestApp::ok(
        app.run(
            &agent,
            co_a,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "title": "Close 2026",
                "rationale": "Year-end close",
                "payload": {
                    "close_date": "2026-12-31",
                    "entry_date": "2026-12-31",
                    "splits": [{ "account_id": a_re, "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let prop_id = prop["proposal"]["id"].as_str().unwrap();
    TestApp::ok(
        app.run(&owner, co_a, "proposal.approve", json!({ "id": prop_id }))
            .await,
    );

    // Full-year report (using default from=Jan 1 of to's year, to=cx.now=2026-12-31):
    app.set_now(Utc.with_ymd_and_hms(2026, 12, 31, 20, 0, 0).unwrap());
    let fy = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await,
    );
    assert_eq!(fy["from"], "2026-01-01");
    assert_eq!(fy["to"], "2026-12-31");
    // Income statement STILL shows $300 revenue despite Dec 31 closing entry!
    assert_eq!(
        find_row(&fy, "income_statement", "4000").unwrap()["consolidated_minor"],
        30_000
    );
    assert_eq!(
        fy["income_statement"]["totals"]["net_income"]["consolidated_minor"],
        30_000
    );
    // Balance sheet reflects closing entry in Retained Earnings ($300), unclosed earnings = 0.
    assert_eq!(
        find_row(&fy, "balance_sheet", "3100").unwrap()["consolidated_minor"],
        30_000
    );
    assert_eq!(fy["balance_sheet"]["totals"]["earnings"]["consolidated_minor"], 0);
}

/// Cash-basis consolidation excludes unpaid invoices and recognizes revenue on
/// the cash application date, matching single-company cash-basis reports.
#[tokio::test]
async fn cash_basis_consolidation_excludes_unpaid_invoices_until_paid() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let co_a = create_company_named(&app, &owner, "Harbor Works LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Bayview Services LLC", "USD").await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let a_clearing = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1050", "name": "Undeposited Funds", "account_type": "asset", "sub_type": "clearing" }),
    )
    .await;
    let a_ar = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1100", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let a_rev = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "settings.update",
            json!({
                "ar_account_id": a_ar,
                "default_revenue_account_id": a_rev,
                "payment_clearing_account_id": a_clearing,
            }),
        )
        .await,
    );

    let customer = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co_a,
                "contact.create",
                json!({ "name": "Summit Client", "contact_type": "customer" }),
            )
            .await,
        )["contact"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let inv_id = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co_a,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-03-05",
                    "due_date": "2026-04-04",
                    "lines": [{ "description": "Consulting", "revenue_account_id": a_rev, "quantity": "1", "unit_price_cents": 50_000 }]
                }),
            )
            .await,
        )["invoice"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    TestApp::ok(app.confirm(&owner, co_a, "invoice.post", json!({ "id": inv_id })).await);

    // Accrual shows $500 revenue and $500 AR; cash shows $0 revenue and $0 AR.
    let accrual = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b], "from": "2026-03-01", "to": "2026-03-31", "basis": "accrual" }),
        )
        .await,
    );
    assert_eq!(
        accrual["income_statement"]["totals"]["revenue"]["consolidated_minor"],
        50_000
    );
    assert_eq!(
        find_row(&accrual, "balance_sheet", "1100").unwrap()["consolidated_minor"],
        50_000
    );

    let cash_unpaid = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b], "from": "2026-03-01", "to": "2026-03-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(cash_unpaid["basis"], "cash");
    assert_eq!(
        cash_unpaid["income_statement"]["totals"]["revenue"]["consolidated_minor"],
        0
    );
    assert!(find_row(&cash_unpaid, "balance_sheet", "1100").is_none());

    // Record and apply full customer payment on 2026-03-20 via clearing.
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "payment.apply",
            json!({
                "contact_id": customer,
                "amount_cents": 50_000,
                "received_at": "2026-03-20T12:00:00Z",
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 50_000 }]
            }),
        )
        .await,
    );

    let cash_paid = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b], "from": "2026-03-01", "to": "2026-03-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(
        cash_paid["income_statement"]["totals"]["revenue"]["consolidated_minor"],
        50_000
    );
    assert_eq!(
        find_row(&cash_paid, "balance_sheet", "1050").unwrap()["consolidated_minor"],
        50_000
    );
    assert_eq!(
        cash_paid["balance_sheet"]["totals"]["earnings"]["consolidated_minor"],
        50_000
    );
    // Keep unused bank account referenced cleanly.
    let _ = a_bank;
}

/// Ported from Rails `firm_consolidation_spec.rb` + VisiBooks access/currency rules:
/// - Needs >= 2 distinct companies, valid basis, valid date range.
/// - Refuses mixed currencies explicitly.
/// - Refuses the entire request when caller cannot read EVERY listed company
///   (never silently drops a company).
/// - Agent keys cannot consolidate across companies.
#[tokio::test]
async fn enforces_validation_mixed_currencies_and_strict_per_company_access() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let partial_viewer = app.person("One Company Viewer").await;
    let dual_viewer = app.person("Two Company Viewer").await;
    let stranger = app.person("Outside Person").await;

    let co_a = create_company_named(&app, &owner, "Pine Valley LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Oak Hill LLC", "USD").await;
    let co_cad = create_company_named(&app, &owner, "Northern Pines Inc", "CAD").await;

    app.grant(co_a, &partial_viewer, Role::Viewer).await;
    app.grant(co_a, &dual_viewer, Role::Viewer).await;
    app.grant(co_b, &dual_viewer, Role::Viewer).await;

    // Fewer than 2 companies, duplicates, invalid basis, bad date range -> 422 invalid_input.
    for bad_input in [
        json!({ "company_ids": [] }),
        json!({ "company_ids": [co_a] }),
        json!({ "company_ids": [co_a, co_a] }),
        json!({ "company_ids": [co_a, co_b], "basis": "magic" }),
        json!({ "company_ids": [co_a, co_b], "from": "2026-04-01", "to": "2026-03-31" }),
        json!({ "company_ids": [co_a, co_b], "extra": true }),
    ] {
        let err = app
            .run(&owner, co_a, "report.consolidation", bad_input)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Mixed currencies refused explicitly with stable code `mixed_currencies`.
    let mixed_err = app
        .run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_cad] }),
        )
        .await
        .unwrap_err();
    assert_eq!(mixed_err.code(), "mixed_currencies");
    assert_eq!(mixed_err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(mixed_err.to_string().contains("CAD") && mixed_err.to_string().contains("USD"));

    // Viewer with read access on BOTH companies succeeds.
    let ok = TestApp::ok(
        app.run(
            &dual_viewer,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await,
    );
    assert_eq!(ok["status"], "consolidated");

    // Viewer with access to ONLY co_a is refused for [co_a, co_b] (whole request refused).
    let partial_err = app
        .run(
            &partial_viewer,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await
        .unwrap_err();
    assert_eq!(partial_err.code(), "forbidden");
    assert_eq!(partial_err.status(), StatusCode::FORBIDDEN);

    // Nonexistent company UUID yields the exact same 403 error (does not leak existence).
    let unknown_err = app
        .run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, Uuid::now_v7()] }),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown_err.code(), "forbidden");
    assert_eq!(unknown_err.status(), StatusCode::FORBIDDEN);

    // Stranger cannot even dispatch on co_a (404 not_found).
    let stranger_err = app
        .run(
            &stranger,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await
        .unwrap_err();
    assert_eq!(stranger_err.code(), "not_found");
    assert_eq!(stranger_err.status(), StatusCode::NOT_FOUND);

    // Agent key scoped to co_a cannot consolidate [co_a, co_b].
    let (agent, _key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let agent_err = app
        .run(
            &agent,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await
        .unwrap_err();
    assert_eq!(agent_err.code(), "forbidden");
    assert_eq!(agent_err.status(), StatusCode::FORBIDDEN);
}

/// Hosted suite organisation access: an org admin gets computed read access to
/// every company in the organisation, whereas a regular org member with a grant
/// on only one company is refused when consolidating both.
#[tokio::test]
async fn hosted_organisation_roles_govern_consolidation_access() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };

    let org_id = Uuid::now_v7();
    let admin_sub = format!("sub-admin-{}", Uuid::now_v7());
    let member_sub = format!("sub-member-{}", Uuid::now_v7());

    // Start a tiny fake suite organisations endpoint.
    let admin_sub_srv = admin_sub.clone();
    let member_sub_srv = member_sub.clone();
    let fake_suite = Router::new().route(
        "/api/apps/organisations",
        get(
            move |axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let admin_sub_srv = admin_sub_srv.clone();
                let member_sub_srv = member_sub_srv.clone();
                async move {
                    let sub = params.get("sub").map(String::as_str).unwrap_or("");
                    let role = if sub == admin_sub_srv {
                        "admin"
                    } else if sub == member_sub_srv {
                        "member"
                    } else {
                        return (StatusCode::FORBIDDEN, Json(json!({ "error": "not_a_member" })));
                    };
                    (
                        StatusCode::OK,
                        Json(json!({
                            "organisations": [{
                                "organisation_id": org_id,
                                "name": "Riverbend Group",
                                "role": role,
                                "app_enabled": true,
                            }]
                        })),
                    )
                }
            },
        ),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, fake_suite).await;
    });

    let client = OrganisationsClient::new(format!("http://{addr}"), "test-client", "test-secret").unwrap();
    app.state.organisations = Some(Arc::new(client));

    let (admin_actor, member_actor, co_a, co_b) = {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        let admin_p = access::upsert_person(
            &mut tx,
            "https://issuer.test",
            &admin_sub,
            "admin@riverbend.test",
            "Org Admin",
            app.now(),
        )
        .await
        .unwrap();
        let member_p = access::upsert_person(
            &mut tx,
            "https://issuer.test",
            &member_sub,
            "member@riverbend.test",
            "Org Member",
            app.now(),
        )
        .await
        .unwrap();
        let c1 = access::create_company_in_organisation(&mut tx, "Riverbend East", "USD", 1, org_id, app.now())
            .await
            .unwrap();
        let c2 = access::create_company_in_organisation(&mut tx, "Riverbend West", "USD", 1, org_id, app.now())
            .await
            .unwrap();
        // Regular member only has an explicit grant on c1, not c2.
        access::set_grant(&mut tx, c1.id, member_p.id, Role::Viewer, app.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (
            Actor::Person { person_id: admin_p.id },
            Actor::Person { person_id: member_p.id },
            c1.id,
            c2.id,
        )
    };

    // Org admin has computed access to both companies without explicit grants.
    let r = TestApp::ok(
        app.run(
            &admin_actor,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await,
    );
    assert_eq!(r["status"], "consolidated");

    // Org member with grant on only co_a is refused on [co_a, co_b].
    let err = app
        .run(
            &member_actor,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "forbidden");
    assert_eq!(err.status(), StatusCode::FORBIDDEN);
}

/// Ported from Rails `invariant_check_spec.rb` ("intercompany balances agree"):
/// - Passes when both sides tie (and when a company has no intercompany tags).
/// - Flags untied pair as `critical` with both sides and `difference_minor`,
///   blocking `report.close_readiness` and `period.close`.
/// - Warns when tag is one-sided (`warning`, does not block close).
/// - Skips with a reason (without leaking counterparty name) when caller lacks
///   read access to the counterparty (person without grant, or agent key).
#[tokio::test]
async fn intercompany_balances_agree_invariant_lifecycle_and_permissions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let only_a = app.person("Company A Only").await;

    let co_a = create_company_named(&app, &owner, "Summit HoldCo LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Valley OpCo LLC", "USD").await;
    app.grant(co_a, &only_a, Role::Viewer).await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let b_bank = create_account(
        &app,
        &owner,
        co_b,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let a_due_from = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "1300",
            "name": "Due from Valley",
            "account_type": "asset",
            "sub_type": "other_asset",
            "counterparty_company_id": co_b,
        }),
    )
    .await;
    let b_due_to = create_account(
        &app,
        &owner,
        co_b,
        json!({
            "number": "2410",
            "name": "Due to Summit",
            "account_type": "liability",
            "sub_type": "other_liability",
            "counterparty_company_id": co_a,
        }),
    )
    .await;

    // Attach CSV feeds so `funded_accounts_have_feeds` stays clean.
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [a_bank] }),
        )
        .await,
    );

    // 1. Tied pair ($250 on both sides) passes.
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-10",
        json!([
            { "account_id": a_due_from, "side": "debit", "amount": 25_000 },
            { "account_id": a_bank, "side": "credit", "amount": 25_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-12",
        json!([
            { "account_id": b_bank, "side": "debit", "amount": 25_000 },
            { "account_id": b_due_to, "side": "credit", "amount": 25_000 },
        ]),
    )
    .await;

    let tied_report = TestApp::ok(app.run(&owner, co_a, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&tied_report, CHECK_INTERCOMPANY_BALANCES_AGREE).is_none());
    assert!(
        tied_report["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_INTERCOMPANY_BALANCES_AGREE))
    );

    // 2. Caller without access to co_b (person or agent key) gets Skipped with
    //    a reason and NEVER sees co_b's name.
    let partial_report = TestApp::ok(app.run(&only_a, co_a, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&partial_report, CHECK_INTERCOMPANY_BALANCES_AGREE).is_none());
    let skipped_item = partial_report["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["check"] == CHECK_INTERCOMPANY_BALANCES_AGREE)
        .expect("expected intercompany_balances_agree in skipped for unreadable counterparty");
    let reason = skipped_item["reason"].as_str().unwrap();
    assert!(reason.contains("without read access"), "unexpected reason: {reason}");
    assert!(
        !reason.contains("Valley OpCo"),
        "reason leaked counterparty name: {reason}"
    );

    let (agent, _key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let agent_report = TestApp::ok(app.run(&agent, co_a, "ledger.check_invariants", empty()).await);
    assert!(
        agent_report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["check"] == CHECK_INTERCOMPANY_BALANCES_AGREE)
    );

    // 3. Untied pair ($250 vs $200 -> difference +$50) fails as `critical` and
    //    blocks `report.close_readiness` and `period.close`.
    post_entry(
        &app,
        &owner,
        co_b,
        "2026-03-14",
        json!([
            { "account_id": b_due_to, "side": "debit", "amount": 5_000 },
            { "account_id": b_bank, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;

    let mismatch_report = TestApp::ok(app.run(&owner, co_a, "ledger.check_invariants", empty()).await);
    let f = find_failure(&mismatch_report, CHECK_INTERCOMPANY_BALANCES_AGREE).expect("expected critical failure");
    assert_eq!(f["severity"], "critical");
    assert_eq!(f["evidence"]["our_net_minor"], 25_000);
    assert_eq!(f["evidence"]["their_net_minor"], -20_000);
    assert_eq!(f["evidence"]["difference_minor"], 5_000);
    assert_eq!(f["evidence"]["counterparty"]["name"], "Valley OpCo LLC");

    // Look up March period on co_a (auto-created on posting 2026-03-10) and verify close blocks.
    let periods = TestApp::ok(app.run(&owner, co_a, "period.list", empty()).await);
    let mar_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-03-01")
        .expect("March 2026 period")["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let readiness = TestApp::ok(
        app.run(&owner, co_a, "report.close_readiness", json!({ "period_id": mar_id }))
            .await,
    );
    assert_eq!(readiness["books_ok"], false);
    assert_eq!(readiness["ready"], false);
    assert!(
        readiness["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["category"] == "invariant_intercompany_balances_agree")
    );
    assert_eq!(
        code(app.run(&owner, co_a, "period.close", json!({ "id": mar_id })).await),
        "ledger_invariant_failed"
    );

    // 4. One-sided tag emits `warning` naming both companies.
    TestApp::ok(
        app.run(
            &owner,
            co_b,
            "account.update",
            json!({ "id": b_due_to, "counterparty_company_id": null }),
        )
        .await,
    );
    let warn_report = TestApp::ok(app.run(&owner, co_a, "ledger.check_invariants", empty()).await);
    let wf = find_failure(&warn_report, CHECK_INTERCOMPANY_BALANCES_AGREE).expect("expected warning failure");
    assert_eq!(wf["severity"], "warning");
    assert!(
        wf["summary"]
            .as_str()
            .unwrap()
            .contains("nothing on Valley OpCo LLC faces Summit HoldCo LLC")
    );
}

/// External counterparties outside the consolidated group are NOT eliminated,
/// and contra-asset accounts (e.g. Accumulated Depreciation) carry a negative
/// section sign so consolidated assets and earnings foot.
#[tokio::test]
async fn external_counterparty_stays_uneliminated_and_contra_assets_foot() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Pat Owner").await;
    let co_a = create_company_named(&app, &owner, "Aspen Holdings LLC", "USD").await;
    let co_b = create_company_named(&app, &owner, "Birch Ops LLC", "USD").await;
    let co_external = create_company_named(&app, &owner, "Willow Outside LLC", "USD").await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;

    let a_bank = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let a_equip = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "1500", "name": "Equipment", "account_type": "asset", "sub_type": "fixed_asset" }),
    )
    .await;
    let a_accum_depr = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "1590",
            "name": "Accumulated Depreciation",
            "account_type": "asset",
            "sub_type": "contra_asset",
            "normal_balance": "credit",
        }),
    )
    .await;
    let a_depr_exp = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "6500", "name": "Depreciation", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let a_due_from_ext = create_account(
        &app,
        &owner,
        co_a,
        json!({
            "number": "1350",
            "name": "Due from Willow Outside",
            "account_type": "asset",
            "sub_type": "other_asset",
            "counterparty_company_id": co_external,
        }),
    )
    .await;
    let a_equity = create_account(
        &app,
        &owner,
        co_a,
        json!({ "number": "3000", "name": "Owner Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;

    // Owner invests $1,000 into Equipment; $200 depreciation; $100 loan to external co_external.
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-01",
        json!([
            { "account_id": a_equip, "side": "debit", "amount": 100_000 },
            { "account_id": a_equity, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-15",
        json!([
            { "account_id": a_depr_exp, "side": "debit", "amount": 20_000 },
            { "account_id": a_accum_depr, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        co_a,
        "2026-03-20",
        json!([
            { "account_id": a_due_from_ext, "side": "debit", "amount": 10_000 },
            { "account_id": a_bank, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;

    // Consolidate ONLY [co_a, co_b] — co_external is outside the group!
    let r = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.consolidation",
            json!({ "company_ids": [co_a, co_b], "from": "2026-03-01", "to": "2026-03-31" }),
        )
        .await,
    );

    assert_eq!(r["status"], "consolidated");
    assert_eq!(r["eliminations"], json!([]));
    assert_eq!(r["mismatches"], json!([]));
    // Receivable from company outside the group stays intact.
    assert_eq!(
        find_row(&r, "balance_sheet", "1350").unwrap()["consolidated_minor"],
        10_000
    );
    // Contra-asset carries negative section sign (-20,000), so Assets = 100k - 20k + 10k - 10k = 80k.
    assert_eq!(
        find_row(&r, "balance_sheet", "1590").unwrap()["consolidated_minor"],
        -20_000
    );
    assert_eq!(r["balance_sheet"]["totals"]["asset"]["consolidated_minor"], 80_000);
    assert_eq!(r["balance_sheet"]["totals"]["equity"]["consolidated_minor"], 100_000);
    // Earnings = Assets (80k) - Liabilities (0) - Equity (100k) = -20k == Net Income (-20k)!
    assert_eq!(r["balance_sheet"]["totals"]["earnings"]["consolidated_minor"], -20_000);
    assert_eq!(
        r["income_statement"]["totals"]["net_income"]["consolidated_minor"],
        -20_000
    );
}
