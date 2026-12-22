mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::cash_basis::{
    UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER,
    UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID, UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER,
};
use visibooks_domain::invariants::{CHECK_BASIS_MATCHES_THE_BOOKS, CHECK_TRIAL_BALANCE_TIES};
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str, contact_type: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": contact_type }),
        )
        .await,
    );
    Uuid::parse_str(v["contact"]["id"].as_str().unwrap()).unwrap()
}

async fn post_je(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Value {
    let created = TestApp::ok(app.run(actor, company, "journal.create", input).await);
    let id = created["journal_entry"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await)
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

fn find_tb_row<'a>(tb: &'a Value, number: &str) -> Option<&'a Value> {
    tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account_number"] == number)
}

struct CoreAccounts {
    bank: Uuid,
    ar: Uuid,
    ap: Uuid,
    tax: Uuid,
    rev_a: Uuid,
    rev_b: Uuid,
    returns: Uuid,
    exp_a: Uuid,
    exp_b: Uuid,
    fees: Uuid,
}

async fn setup_core_accounts(app: &TestApp, owner: &Actor, c: Uuid) -> CoreAccounts {
    let bank = create_account(
        app,
        owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let clearing = create_account(
        app,
        owner,
        c,
        json!({ "number": "1050", "name": "Undeposited Funds", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let ar = create_account(
        app,
        owner,
        c,
        json!({ "number": "1100", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap = create_account(
        app,
        owner,
        c,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let tax = create_account(
        app,
        owner,
        c,
        json!({ "number": "2100", "name": "Sales Tax Payable", "account_type": "liability", "sub_type": "tax_payable" }),
    )
    .await;
    let rev_a = create_account(
        app,
        owner,
        c,
        json!({ "number": "4010", "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let rev_b = create_account(
        app,
        owner,
        c,
        json!({ "number": "4020", "name": "Product Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let returns = create_account(
        app,
        owner,
        c,
        json!({ "number": "4050", "name": "Sales Returns", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let discounts = create_account(
        app,
        owner,
        c,
        json!({ "number": "4900", "name": "Sales Discounts", "account_type": "revenue", "sub_type": "income", "normal_balance": "debit" }),
    )
    .await;
    let exp_a = create_account(
        app,
        owner,
        c,
        json!({ "number": "5010", "name": "Direct Costs", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let exp_b = create_account(
        app,
        owner,
        c,
        json!({ "number": "6100", "name": "Office Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let fees = create_account(
        app,
        owner,
        c,
        json!({ "number": "6200", "name": "Processing Fees", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    TestApp::ok(
        app.run(
            owner,
            c,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "ap_account_id": ap,
                "tax_payable_account_id": tax,
                "sales_discounts_account_id": discounts,
                "default_revenue_account_id": rev_a,
                "payment_clearing_account_id": clearing,
            }),
        )
        .await,
    );

    CoreAccounts {
        bank,
        ar,
        ap,
        tax,
        rev_a,
        rev_b,
        returns,
        exp_a,
        exp_b,
        fees,
    }
}

/// Issue #39 non-negotiable orphan fixture:
/// 1. An invoice ($1,000)
/// 2. A bank row categorized directly to A/R with no application ($250)
/// 3. A partly applied customer payment ($600 deposited to bank/AR, only $400 applied)
///
/// The cash-basis trial balance, balance sheet, snapshot, and `trial_balance_ties`
/// invariant must ALL tie with zero difference, routing the $450 unapplied
/// customer money ($250 orphan + $200 unapplied) to the synthetic liability
/// account `UNAPPLIED-AR`.
#[tokio::test]
async fn orphan_fixture_ties_cash_trial_balance_balance_sheet_snapshot_and_invariant() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Acme Customer", "customer").await;

    // 1. Invoice #1 ($1,000) posted Jan 5
    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "lines": [{ "description": "Consulting", "quantity": "1", "unit_price_cents": 100_000, "revenue_account_id": a.rev_a }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    // 2. Bank row categorized directly to A/R with NO application ($250) on Jan 10,
    //    and a second bank row ($600) on Jan 15 for the partly applied payment.
    let conn = TestApp::ok(
        app.run(
            &owner,
            c,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [a.bank] }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();
    let (orphan_txn_id, partial_txn_id) = {
        let mut tx = app.store.begin(c).await.unwrap();
        let o1 = bank_transactions::insert_imported(
            &mut tx,
            c,
            &NewImportedTransaction {
                connection_id: conn_id,
                feed_account_id: feed_id,
                external_id: "orphan-wire-250",
                posted_on: NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
                description: Some("Wire from mystery customer"),
                amount: Cents(25_000),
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
        let o2 = bank_transactions::insert_imported(
            &mut tx,
            c,
            &NewImportedTransaction {
                connection_id: conn_id,
                feed_account_id: feed_id,
                external_id: "partial-wire-600",
                posted_on: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
                description: Some("Partial payment wire"),
                amount: Cents(60_000),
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
        (o1.transaction().id, o2.transaction().id)
    };

    // Categorize/match BOTH bank deposits straight to A/R entries (simulating
    // legacy imported rows or direct-to-AR postings with no payment application
    // on the first row and only partial application on the second).
    let orphan_je = post_je(
        &app,
        &owner,
        c,
        json!({
            "entry_date": "2026-01-10",
            "memo": "Wire from mystery customer",
            "lines": [
                { "account_id": a.bank, "side": "debit", "amount": 25_000 },
                { "account_id": a.ar, "side": "credit", "amount": 25_000 },
            ]
        }),
    )
    .await;
    let partial_je = post_je(
        &app,
        &owner,
        c,
        json!({
            "entry_date": "2026-01-15",
            "memo": "Partial payment wire",
            "contact_id": customer,
            "lines": [
                { "account_id": a.bank, "side": "debit", "amount": 60_000 },
                { "account_id": a.ar, "side": "credit", "amount": 60_000 },
            ]
        }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({
                "id": orphan_txn_id,
                "journal_entry_id": orphan_je["journal_entry"]["id"],
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({
                "id": partial_txn_id,
                "journal_entry_id": partial_je["journal_entry"]["id"],
            }),
        )
        .await,
    );

    // 3. Partly applied customer payment ($600 received Jan 15 in bank_deposit mode,
    //    only $400 applied to Invoice #1 -> $200 unapplied).
    let pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-01-15T10:00:00Z",
                "amount_cents": 60_000,
                "receipt_mode": "bank_deposit",
            }),
        )
        .await,
    );
    let pay_id = pay["payment"]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": 40_000 }],
            }),
        )
        .await,
    );

    // Cash trial balance as of Jan 31 MUST tie!
    let tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(tb["basis"], "cash");
    assert_eq!(tb["in_balance"], true);
    assert_eq!(tb["difference"], 0);
    assert_eq!(tb["total_debits"], 85_000);
    assert_eq!(tb["total_credits"], 85_000);
    assert!(find_tb_row(&tb, "1100").is_none(), "AR must be absent on cash TB");
    assert_eq!(find_tb_row(&tb, "1010").unwrap()["balance"], 85_000);
    assert_eq!(find_tb_row(&tb, "4010").unwrap()["balance"], 40_000);
    let unapplied_row =
        find_tb_row(&tb, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).expect("unapplied customer payments row must appear");
    assert_eq!(unapplied_row["account_type"], "liability");
    assert_eq!(unapplied_row["balance"], 45_000);

    // Cash balance sheet as of Jan 31 MUST tie!
    let bs = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.balance_sheet",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(bs["basis"], "cash");
    assert_eq!(bs["in_balance"], true);
    assert_eq!(bs["asset_total"], 85_000);
    assert_eq!(bs["liability_total"], 45_000);
    assert_eq!(bs["current_earnings"], 40_000);
    assert_eq!(bs["liabilities_plus_equity"], 85_000);
    assert_eq!(
        bs["liabilities"][0]["account_id"],
        UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID.to_string()
    );

    // Cash P&L recognizes ONLY the $400 applied portion (accrual recognizes $1,000).
    let cash_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(cash_pl["revenue_total"], 40_000);
    assert_eq!(cash_pl["net_income"], 40_000);

    let accrual_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "accrual" }),
        )
        .await,
    );
    assert_eq!(accrual_pl["revenue_total"], 100_000);

    // Cash snapshot agrees with BS & P&L.
    let snap = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.snapshot",
            json!({ "from": "2026-01-01", "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(snap["basis"], "cash");
    assert_eq!(snap["balance_sheet"]["in_balance"], true);
    assert_eq!(snap["balance_sheet"]["assets"], 85_000);
    assert_eq!(snap["balance_sheet"]["liabilities"], 45_000);
    assert_eq!(snap["profit_loss"]["revenue"], 40_000);

    // Drilling into the synthetic UNAPPLIED-AR account via GL and account activity works.
    let unapplied_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_number": UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "basis": "cash",
            }),
        )
        .await,
    );
    assert_eq!(unapplied_gl["opening_balance"], 0);
    assert_eq!(unapplied_gl["closing_balance"], 45_000);
    assert_eq!(unapplied_gl["line_count"], 2); // Jan 10: +25,000; Jan 15: +20,000 (60,000 - 40,000)

    let unapplied_act = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({
                "account_id": UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "basis": "cash",
            }),
        )
        .await,
    );
    assert_eq!(unapplied_act["basis"], "cash");
    assert_eq!(unapplied_act["net_change"], 45_000);
    assert_eq!(unapplied_act["range_net_change"], 45_000);

    // Ledger invariants: `trial_balance_ties` checks BOTH accrual and cash basis and PASSES!
    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
    assert!(
        inv_check["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_TRIAL_BALANCE_TIES))
    );
}

/// Multi-line invoice with tax + sales discount + partial/full clearing payments
/// (including processing fees):
/// - Largest-remainder integer-cents proration (no rounding drift).
/// - Synthetic lines keep exact `source_journal_line_id` + `cash_basis_event`
///   lineage in GL & account activity, and `ledger.lineage` resolves the invoice
///   origin and payment applications.
/// - Once fully applied, zero `UNAPPLIED-AR` row appears (matching Rails).
#[tokio::test]
async fn multi_line_proration_synthetic_lineage_and_clean_full_payment_match_rails() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Horizon Builders", "customer").await;

    // 10% tax rate (10000 millipercent)
    let tr = TestApp::ok(
        app.run(
            &owner,
            c,
            "tax_rate.create",
            json!({ "name": "Sales Tax 10%", "rate_millipercent": 10_000, "collected_account_id": a.tax }),
        )
        .await,
    );
    let tax_rate_id = tr["tax_rate"]["id"].as_str().unwrap().to_owned();

    // Invoice: Line 1 Rev A $100 + $10 tax, Line 2 Rev B $100 + $10 tax, Discount $20 => Total $200 (20_000c)
    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "discount_cents": 2_000,
                "lines": [
                    { "description": "Design", "quantity": "1", "unit_price_cents": 10_000, "revenue_account_id": a.rev_a, "tax_rate_id": tax_rate_id },
                    { "description": "Build", "quantity": "1", "unit_price_cents": 10_000, "revenue_account_id": a.rev_b, "tax_rate_id": tax_rate_id },
                ]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted_inv = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    assert_eq!(posted_inv["invoice"]["total_cents"], 20_000);
    let inv_je_id = Uuid::parse_str(posted_inv["invoice"]["journal_entry_id"].as_str().unwrap()).unwrap();

    // Before any payment (as of Jan 31): cash TB & P&L are empty.
    let jan_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan_tb["in_balance"], true);
    assert_eq!(jan_tb["accounts"].as_array().unwrap().len(), 0);

    // Partial payment #1 in clearing mode on Feb 5: $66.67 (6_667c), fee $2.00 (200c)
    let pay1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-02-05T15:00:00Z",
                "amount_cents": 6_667,
                "receipt_mode": "clearing",
                "fee_cents": 200,
                "fee_account_id": a.fees,
                "applications": [{ "invoice_id": inv_id, "amount_cents": 6_667 }],
            }),
        )
        .await,
    );
    let pay1_id = Uuid::parse_str(pay1["payment"]["id"].as_str().unwrap()).unwrap();
    let app1_id = Uuid::parse_str(pay1["applications"][0]["id"].as_str().unwrap()).unwrap();

    // As of Feb 10: cash TB ties exactly to the penny with largest-remainder proration!
    // Non-AR weights: Rev A (+10000), Rev B (+10000), Tax (+2000), Discount (-2000), sum = 20000.
    // Prorate 6667:
    //   Rev A: 3333.5 -> 3334 (pos 1 tie-break)
    //   Rev B: 3333.5 -> 3333
    //   Tax:   666.7  -> 667
    //   Disc: -666.7  -> -667 (Dr 667)
    // Sum: 3334 + 3333 + 667 - 667 = 6667!
    let feb_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-02-10", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(feb_tb["in_balance"], true);
    assert_eq!(feb_tb["difference"], 0);
    assert!(
        find_tb_row(&feb_tb, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).is_none(),
        "fully applied clearing payment must not emit UNAPPLIED-AR"
    );
    assert_eq!(find_tb_row(&feb_tb, "1050").unwrap()["balance"], 6_467);
    assert_eq!(find_tb_row(&feb_tb, "6200").unwrap()["balance"], 200);
    assert_eq!(find_tb_row(&feb_tb, "4010").unwrap()["balance"], 3_334);
    assert_eq!(find_tb_row(&feb_tb, "4020").unwrap()["balance"], 3_333);
    assert_eq!(find_tb_row(&feb_tb, "2100").unwrap()["balance"], 667);
    assert_eq!(find_tb_row(&feb_tb, "4900").unwrap()["balance"], 667);

    // Check synthetic line lineage in single-account GL & account activity.
    let rev_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": a.rev_a,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "basis": "cash",
            }),
        )
        .await,
    );
    assert_eq!(rev_gl["opening_balance"], 0);
    assert_eq!(rev_gl["closing_balance"], 3_334);
    let gl_line = &rev_gl["lines"][0];
    assert_eq!(gl_line["entry_date"], "2026-02-05");
    assert_eq!(gl_line["credit"], 3_334);
    let source_line_id = Uuid::parse_str(gl_line["source_journal_line_id"].as_str().unwrap()).unwrap();
    assert_eq!(gl_line["cash_basis_event"]["application_type"], "payment_application");
    assert_eq!(gl_line["cash_basis_event"]["application_id"], app1_id.to_string());
    assert_eq!(gl_line["cash_basis_event"]["payment_id"], pay1_id.to_string());
    assert_eq!(gl_line["cash_basis_event"]["applied_amount"], 6_667);
    assert_eq!(gl_line["cash_basis_event"]["source_total"], 20_000);
    assert_eq!(
        gl_line["cash_basis_event"]["source_journal_entry_id"],
        inv_je_id.to_string()
    );

    // `ledger.lineage` on that `source_journal_line_id` traces back to the invoice AND its payment application!
    let lineage = TestApp::ok(
        app.run(
            &owner,
            c,
            "ledger.lineage",
            json!({ "journal_line_id": source_line_id }),
        )
        .await,
    );
    assert_eq!(lineage["lineage_status"], "complete");
    assert!(
        lineage["origin"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["relationship"] == "invoice_posting" && o["record"]["id"] == inv_id.to_string())
    );
    let cb_apps = lineage["evidence"]["cash_basis_applications"].as_array().unwrap();
    assert_eq!(cb_apps.len(), 1);
    assert_eq!(cb_apps[0]["application_type"], "payment_application");
    assert_eq!(cb_apps[0]["application_id"], app1_id.to_string());
    assert_eq!(cb_apps[0]["parent"]["id"], pay1_id.to_string());
    assert_eq!(cb_apps[0]["applied_amount"], 6_667);
    assert_eq!(cb_apps[0]["source_total"], 20_000);
    assert_eq!(cb_apps[0]["cash_date"], "2026-02-05");

    // Second payment settles the rest ($133.33 = 13_333c) on Feb 20.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-02-20T09:00:00Z",
                "amount_cents": 13_333,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 13_333 }],
            }),
        )
        .await,
    );

    // Opening balance for GL range starting Feb 10 equals cash total through Feb 9 (3,334).
    let mid_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": a.rev_a,
                "from": "2026-02-10",
                "to": "2026-02-28",
                "basis": "cash",
            }),
        )
        .await,
    );
    assert_eq!(mid_gl["opening_balance"], 3_334);
    assert_eq!(mid_gl["line_count"], 1);
    assert_eq!(mid_gl["closing_balance"], 10_001); // 3334 + 6667 = 10001 vs Rev B 3333 + 6666 = 9999; combined rev = 20000!

    // Combined revenue across Rev A + Rev B is exact $200.00 (20_000c) and full TB ties cleanly with no UNAPPLIED-AR!
    let full_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(full_tb["in_balance"], true);
    assert!(find_tb_row(&full_tb, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).is_none());
    let rev_total = find_tb_row(&full_tb, "4010").unwrap()["balance"].as_i64().unwrap()
        + find_tb_row(&full_tb, "4020").unwrap()["balance"].as_i64().unwrap();
    assert_eq!(rev_total, 20_000);
}

/// Credit note applications must be dated strictly on `applied_on`, NEVER on
/// row creation timestamp (`created_at`), and cash statements must balance both
/// before and after `applied_on`.
#[tokio::test]
async fn credit_note_application_dated_on_applied_on_never_created_at() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    // Wall clock is Feb 10 when the application row is inserted (`created_at` = Feb 10),
    // but `applied_on` is Jan 25!
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 14, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Credit Customer", "customer").await;

    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "lines": [{ "description": "Retainer", "quantity": "1", "unit_price_cents": 50_000, "revenue_account_id": a.rev_a }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(inv["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    let cn = TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-12",
                "lines": [{ "description": "Billing credit", "quantity": "1", "unit_price_cents": 50_000, "revenue_account_id": a.returns }]
            }),
        )
        .await,
    );
    let cn_id = Uuid::parse_str(cn["credit_note"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "credit_note.post", json!({ "id": cn_id })).await);

    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.apply",
            json!({
                "id": cn_id,
                "applied_on": "2026-01-25",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    let cna_id = applied["applications"][0]["id"].as_str().unwrap().to_owned();

    // As of Jan 20 (after credit note posted Jan 12, before applied_on Jan 25):
    // an unapplied credit note has ZERO effect on the cash P&L and does not
    // fabricate an UNAPPLIED-AR cash liability (#242).
    let jan20_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-01-20", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan20_tb["in_balance"], true);
    assert!(jan20_tb["accounts"].as_array().unwrap().is_empty());
    let jan20_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-20", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan20_pl["revenue_total"], 0);

    // As of Jan 31 (after applied_on Jan 25, BEFORE created_at Feb 10!):
    // synthetic revenue line MUST already appear on Jan 25, netting Sales (+50k) + Sales Returns (-50k) = 0,
    // and UNAPPLIED-AR clears to zero (omitted)!
    let jan31_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan31_tb["in_balance"], true);
    assert!(find_tb_row(&jan31_tb, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).is_none());
    assert_eq!(find_tb_row(&jan31_tb, "4010").unwrap()["balance"], 50_000);
    assert_eq!(find_tb_row(&jan31_tb, "4050").unwrap()["balance"], -50_000);

    let jan_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": a.rev_a,
                "from": "2026-01-01",
                "to": "2026-01-31",
                "basis": "cash",
            }),
        )
        .await,
    );
    assert_eq!(jan_gl["line_count"], 1);
    assert_eq!(jan_gl["lines"][0]["entry_date"], "2026-01-25");
    assert_eq!(
        jan_gl["lines"][0]["cash_basis_event"]["application_type"],
        "credit_note_application"
    );
    assert_eq!(jan_gl["lines"][0]["cash_basis_event"]["application_id"], cna_id);
    assert_eq!(
        jan_gl["lines"][0]["cash_basis_event"]["credit_note_id"],
        cn_id.to_string()
    );

    // February P&L has ZERO activity (application did NOT land on created_at = Feb 10).
    let feb_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(feb_pl["revenue_total"], 0);
}

/// Vendor bills, vendor payments (dated on `paid_at`), partial applications, and
/// orphan bank outflows straight to A/P (moving unapplied vendor prepayments to
/// the synthetic asset account `UNAPPLIED-AP`).
#[tokio::test]
async fn vendor_bills_payments_and_orphan_ap_prepayments_balance_on_cash_basis() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 10, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let vendor = create_contact(&app, &owner, c, "Supply Co", "vendor").await;

    // Seed checking with $1,000 equity so cash stays positive.
    let equity = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Owner Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    post_je(
        &app,
        &owner,
        c,
        json!({
            "entry_date": "2026-01-02",
            "memo": "Capital",
            "lines": [
                { "account_id": a.bank, "side": "debit", "amount": 100_000 },
                { "account_id": equity, "side": "credit", "amount": 100_000 },
            ]
        }),
    )
    .await;

    // Bill ($300 = $200 Direct Costs + $100 Office Supplies) posted Jan 5
    let bill = TestApp::ok(
        app.run(
            &owner,
            c,
            "bill.create",
            json!({
                "contact_id": vendor,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "lines": [
                    { "description": "Materials", "account_id": a.exp_a, "quantity": "1", "unit_price_cents": 20_000 },
                    { "description": "Supplies", "account_id": a.exp_b, "quantity": "1", "unit_price_cents": 10_000 },
                ]
            }),
        )
        .await,
    );
    let bill_id = Uuid::parse_str(bill["bill"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.confirm(&owner, c, "bill.post", json!({ "id": bill_id })).await);

    // Orphan payment straight to A/P with no bill application ($75) on Jan 10
    post_je(
        &app,
        &owner,
        c,
        json!({
            "entry_date": "2026-01-10",
            "memo": "Vendor retainer",
            "lines": [
                { "account_id": a.ap, "side": "debit", "amount": 7_500 },
                { "account_id": a.bank, "side": "credit", "amount": 7_500 },
            ]
        }),
    )
    .await;

    // Vendor payment on Feb 1 ($150 applied to bill via clearing GL)
    let vp = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-02-01T11:00:00Z",
                "amount_cents": 15_000,
            }),
        )
        .await,
    );
    let vp_id = Uuid::parse_str(vp["vendor_payment"]["id"].as_str().unwrap()).unwrap();
    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "post_gl": true,
                "applications": [{ "bill_id": bill_id, "amount_cents": 15_000 }],
            }),
        )
        .await,
    );
    let ba_id = applied["applications"][0]["id"].as_str().unwrap().to_owned();

    // Jan 31 cash P&L has $0 expense; cash BS ties with $75 UNAPPLIED-AP asset!
    let jan_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan_pl["expense_total"], 0);

    let jan_bs = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.balance_sheet",
            json!({ "as_of": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan_bs["in_balance"], true);
    assert_eq!(jan_bs["asset_total"], 100_000); // Bank 92,500 + UNAPPLIED-AP 7,500
    assert!(jan_bs["assets"].as_array().unwrap().iter().any(|row| row["account_id"]
        == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID.to_string()
        && row["balance"] == 7_500));

    // Feb 28 cash P&L recognizes 50% prorated expenses: $100 Direct Costs + $50 Office Supplies = $150!
    let feb_pl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(feb_pl["expense_total"], 15_000);
    assert_eq!(feb_pl["net_income"], -15_000);

    let feb_tb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(feb_tb["in_balance"], true);
    assert_eq!(find_tb_row(&feb_tb, "5010").unwrap()["balance"], 10_000);
    assert_eq!(find_tb_row(&feb_tb, "6100").unwrap()["balance"], 5_000);
    assert_eq!(
        find_tb_row(&feb_tb, UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER).unwrap()["balance"],
        7_500
    );

    // GL synthetic expense line carries bill_application lineage & `ledger.lineage` resolves bill + application.
    let exp_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": a.exp_a, "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(exp_gl["lines"][0]["entry_date"], "2026-02-01");
    assert_eq!(exp_gl["lines"][0]["debit"], 10_000);
    assert_eq!(
        exp_gl["lines"][0]["cash_basis_event"]["application_type"],
        "bill_application"
    );
    assert_eq!(exp_gl["lines"][0]["cash_basis_event"]["application_id"], ba_id);
    assert_eq!(
        exp_gl["lines"][0]["cash_basis_event"]["vendor_payment_id"],
        vp_id.to_string()
    );
    let src_line_id = exp_gl["lines"][0]["source_journal_line_id"].as_str().unwrap();
    let lin = TestApp::ok(
        app.run(&owner, c, "ledger.lineage", json!({ "journal_line_id": src_line_id }))
            .await,
    );
    assert!(
        lin["origin"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["relationship"] == "bill_posting" && o["record"]["id"] == bill_id.to_string())
    );
    assert_eq!(lin["evidence"]["cash_basis_applications"][0]["application_id"], ba_id);
}

/// Segment/contact filters, grouped cash-basis P&L, prior-period comparison,
/// company `default_basis`, `basis_matches_the_books`, `close_readiness`, MCP
/// verbs (`get_snapshot`, `get_account_activity`, `report_trial_balance`,
/// `report_profit_loss`, `report_general_ledger`), and RLS isolation.
#[tokio::test]
async fn cash_basis_filters_grouping_default_basis_mcp_close_readiness_and_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let co_a = app.company(&owner).await;
    let co_b = app.company(&owner).await;
    app.open_books(&owner, co_a, "2026-01-01").await;
    app.open_books(&owner, co_b, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, co_a).await;

    let cust_1 = create_contact(&app, &owner, co_a, "Alpha Client", "customer").await;
    let cust_2 = create_contact(&app, &owner, co_a, "Beta Client", "customer").await;

    TestApp::ok(
        app.run(&owner, co_a, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );

    let seg_type = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co_a,
                "segment_type.create",
                json!({ "name": "Job", "code": "job" }),
            )
            .await,
        )["segment_type"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let job_1 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co_a,
                "segment.create",
                json!({ "segment_type_id": seg_type, "name": "Job One", "code": "J1" }),
            )
            .await,
        )["segment"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let job_2 = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                co_a,
                "segment.create",
                json!({ "segment_type_id": seg_type, "name": "Job Two", "code": "J2" }),
            )
            .await,
        )["segment"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    // Invoice 1 for Alpha Client ($100 split $50 Job One / $50 Job Two), paid $33 on Feb 10!
    // Verifies proration runs over FULL $100 BEFORE segment filtering (Job One gets $17, Job Two gets $16, NOT $33!).
    let inv1 = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "invoice.create",
            json!({
                "contact_id": cust_1,
                "issue_date": "2026-01-05",
                "due_date": "2026-02-04",
                "lines": [
                    { "description": "Phase 1", "quantity": "1", "unit_price_cents": 5_000, "revenue_account_id": a.rev_a, "segment_id": job_1 },
                    { "description": "Phase 2", "quantity": "1", "unit_price_cents": 5_000, "revenue_account_id": a.rev_a, "segment_id": job_2 },
                ]
            }),
        )
        .await,
    );
    let inv1_id = Uuid::parse_str(inv1["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(&owner, co_a, "invoice.post", json!({ "id": inv1_id }))
            .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "payment.apply",
            json!({
                "contact_id": cust_1,
                "received_at": "2026-02-10T10:00:00Z",
                "amount_cents": 3_300,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 3_300 }],
            }),
        )
        .await,
    );

    // Invoice 2 for Beta Client ($200 on Job Two), paid in full Jan 20 (prior period).
    let inv2 = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "invoice.create",
            json!({
                "contact_id": cust_2,
                "issue_date": "2026-01-10",
                "due_date": "2026-02-09",
                "lines": [
                    { "description": "Beta work", "quantity": "1", "unit_price_cents": 20_000, "revenue_account_id": a.rev_a, "segment_id": job_2 },
                ]
            }),
        )
        .await,
    );
    let inv2_id = Uuid::parse_str(inv2["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(&owner, co_a, "invoice.post", json!({ "id": inv2_id }))
            .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            co_a,
            "payment.apply",
            json!({
                "contact_id": cust_2,
                "received_at": "2026-01-20T10:00:00Z",
                "amount_cents": 20_000,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv2_id, "amount_cents": 20_000 }],
            }),
        )
        .await,
    );

    // Segment-filtered cash P&L for Job One in Feb: exactly 50% of 3,300 = 1,650 (NOT 3,300)!
    let job1_pl = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "basis": "cash",
                "segment_type_id": seg_type,
                "segment_id": job_1,
            }),
        )
        .await,
    );
    assert_eq!(job1_pl["revenue_total"], 1_650);

    // Segment-grouped cash P&L for Feb: Job One (1,650) + Job Two (1,650) = 3,300 with zero warnings!
    let grouped_seg = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "basis": "cash",
                "group_by": "segment_type",
                "group_by_segment_type_id": seg_type,
                "compare": "prior_period",
            }),
        )
        .await,
    );
    assert_eq!(grouped_seg["basis"], "cash");
    assert_eq!(grouped_seg["revenue_total"], 3_300);
    assert_eq!(grouped_seg["comparison"]["revenue_total"], 20_000);
    assert_eq!(grouped_seg["comparison"]["variance"]["revenue"], -16_700);
    assert!(grouped_seg["meta"].get("warnings").is_none());

    // Contact-grouped cash P&L for Jan..Feb: Alpha Client (3,300) + Beta Client (20,000) = 23,300!
    let grouped_contact = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.profit_loss",
            json!({
                "from": "2026-01-01",
                "to": "2026-02-28",
                "basis": "cash",
                "group_by": "contact",
            }),
        )
        .await,
    );
    assert_eq!(grouped_contact["revenue_total"], 23_300);
    let summaries = grouped_contact["contact_summaries"].as_array().unwrap();
    assert_eq!(summaries.len(), 2);

    // Set company default_basis = "cash" -> MCP tools default to cash basis, emit zero events,
    // and accept explicit basis="accrual" override!
    TestApp::ok(
        app.run(&owner, co_a, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );

    let (_agent, key) = app.agent(co_a, &owner, &[Permission::Read]).await;
    let events_before = TestApp::ok(app.run(&owner, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    // `get_snapshot` defaults to cash (revenue = 23,300, not accrual 30,000).
    let mcp_snap = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_snapshot",
                "arguments": { "from": "2026-01-01", "as_of": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_snap["result"]["structuredContent"]["basis"], "cash");
    assert_eq!(
        mcp_snap["result"]["structuredContent"]["profit_loss"]["revenue"],
        23_300
    );

    // `get_account_activity` defaults to cash and exposes synthetic lineage; explicit basis="accrual" overrides.
    let mcp_act_cash = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_account_activity",
                "arguments": { "account_number": "4010", "from": "2026-01-01", "to": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_act_cash["result"]["structuredContent"]["basis"], "cash");
    assert_eq!(mcp_act_cash["result"]["structuredContent"]["net_change"], 23_300);
    assert!(
        mcp_act_cash["result"]["structuredContent"]["lines"][0]
            .get("cash_basis_event")
            .is_some()
    );

    let mcp_act_accrual = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_account_activity",
                "arguments": { "account_number": "4010", "from": "2026-01-01", "to": "2026-02-28", "basis": "accrual" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_act_accrual["result"]["structuredContent"]["basis"], "accrual");
    assert_eq!(mcp_act_accrual["result"]["structuredContent"]["net_change"], 30_000);

    // `report_trial_balance` and `report_profit_loss` via MCP also honor default_basis=cash.
    let mcp_tb = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "report_trial_balance",
                "arguments": { "as_of": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_tb["result"]["structuredContent"]["basis"], "cash");
    assert_eq!(mcp_tb["result"]["structuredContent"]["in_balance"], true);

    let mcp_pl = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "report_profit_loss",
                "arguments": { "from": "2026-01-01", "to": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_pl["result"]["structuredContent"]["basis"], "cash");
    assert_eq!(mcp_pl["result"]["structuredContent"]["revenue_total"], 23_300);

    // Read calls emitted zero events.
    let events_after = TestApp::ok(app.run(&owner, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after);

    // Close readiness on cash-basis company carrying open AR surfaces `basis_matches_the_books` warning
    // while `trial_balance_ties` (including cash basis) passes and books_ok remains true!
    // (Use Feb 15 so the Jan 20 unsettled clearing payment is within the 30-day warning threshold.)
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap());
    let feb_period = TestApp::ok(app.run(&owner, co_a, "period.list", empty()).await)["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-02-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cr = TestApp::ok(
        app.run(
            &owner,
            co_a,
            "report.close_readiness",
            json!({ "period_id": feb_period }),
        )
        .await,
    );
    assert_eq!(cr["books_ok"], true);
    assert!(
        cr["summary"]["invariants_passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_TRIAL_BALANCE_TIES))
    );
    assert!(
        cr["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["category"] == format!("invariant_{CHECK_BASIS_MATCHES_THE_BOOKS}"))
    );

    // RLS isolation: Company B sees zero cash-basis activity from Company A.
    let co_b_tb = TestApp::ok(
        app.run(
            &owner,
            co_b,
            "report.trial_balance",
            json!({ "as_of": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(co_b_tb["in_balance"], true);
    assert_eq!(co_b_tb["total_debits"], 0);
    assert_eq!(co_b_tb["accounts"].as_array().unwrap().len(), 0);
}

// ── Issue #242: Voided applications preserve closed periods on cash basis ─────

async fn close_period_starting(app: &TestApp, actor: &Actor, company: Uuid, start_date: &str) {
    let list = TestApp::ok(app.run(actor, company, "period.list", empty()).await);
    let period_id = list["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == start_date)
        .unwrap_or_else(|| panic!("expected period starting {start_date} in {list}"))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(
        app.run(actor, company, "period.close", json!({ "id": period_id }))
            .await,
    );
}

async fn cash_pl_snapshot(app: &TestApp, actor: &Actor, company: Uuid, from: &str, to: &str) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "report.profit_loss",
            json!({ "from": from, "to": to, "basis": "cash" }),
        )
        .await,
    )
}

async fn cash_bs_snapshot(app: &TestApp, actor: &Actor, company: Uuid, as_of: &str) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "report.balance_sheet",
            json!({ "as_of": as_of, "basis": "cash" }),
        )
        .await,
    )
}

async fn cash_tb_snapshot(app: &TestApp, actor: &Actor, company: Uuid, as_of: &str) -> Value {
    TestApp::ok(
        app.run(
            actor,
            company,
            "report.trial_balance",
            json!({ "as_of": as_of, "basis": "cash" }),
        )
        .await,
    )
}

fn strip_meta(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("meta");
    }
    v
}

/// Issue #242 core AR refund cases:
/// - Full refund after March is closed: March cash P&L, balance sheet, trial
///   balance, snapshot, and GL are bit-for-bit unchanged; May shows the exact
///   reversal with `cash_basis_event.is_reversal == true`.
/// - Partial refund after March is closed (and subsequent `payment.refund_void`
///   in open May): March is never double-counted or reduced; May shows the net
///   partial reversal, then returns to zero when the refund is voided.
/// - Concession partial refund after March is closed: March is unchanged and
///   May nets cleanly to `-refund_amount` revenue / `-refund_amount` cash with
///   zero `UNAPPLIED-AR`.
#[tokio::test]
async fn closed_period_unchanged_after_customer_payment_refund_full_partial_and_concession() {
    let Some(app) = TestApp::new().await else {
        return;
    };

    // ── Subcase A: Full refund (with sales tax) after March close ────────────
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Northwind LLC", "customer").await;

    let tr = TestApp::ok(
        app.run(
            &owner,
            c,
            "tax_rate.create",
            json!({ "name": "State Tax 10%", "rate_millipercent": 10_000, "collected_account_id": a.tax }),
        )
        .await,
    );
    let tax_rate_id = tr["tax_rate"]["id"].as_str().unwrap().to_owned();

    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [
                    { "description": "Consulting", "quantity": "1", "unit_price_cents": 100_000, "revenue_account_id": a.rev_a, "tax_rate_id": tax_rate_id },
                ]
            }),
        )
        .await,
    );
    let inv_id: Uuid = inv["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    let pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-03-15T10:00:00Z",
                "amount_cents": 110_000,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 110_000 }],
            }),
        )
        .await,
    );
    let pay_id: Uuid = pay["payment"]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c, "2026-03-01").await;

    let mar_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c, "2026-03-01", "2026-03-31").await);
    let mar_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c, "2026-03-31").await);
    let mar_tb_before = strip_meta(cash_tb_snapshot(&app, &owner, c, "2026-03-31").await);
    let mar_snap_before = strip_meta(TestApp::ok(
        app.run(
            &owner,
            c,
            "report.snapshot",
            json!({ "from": "2026-03-01", "as_of": "2026-03-31", "basis": "cash" }),
        )
        .await,
    ));
    assert_eq!(mar_pl_before["revenue_total"], 100_000);
    assert_eq!(mar_bs_before["in_balance"], true);
    assert_eq!(mar_bs_before["asset_total"], 110_000);
    assert_eq!(mar_bs_before["liability_total"], 10_000);
    assert_eq!(mar_bs_before["current_earnings"], 100_000);

    // Advance to May and issue a full refund dated May 10.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": pay_id,
                "amount_cents": 110_000,
                "date": "2026-05-10",
                "reason": "Full post-close refund",
            }),
        )
        .await,
    );

    // Closed March reports MUST be identical to what they returned at close!
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c, "2026-03-01", "2026-03-31").await),
        mar_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c, "2026-03-31").await),
        mar_bs_before
    );
    assert_eq!(
        strip_meta(cash_tb_snapshot(&app, &owner, c, "2026-03-31").await),
        mar_tb_before
    );
    assert_eq!(
        strip_meta(TestApp::ok(
            app.run(
                &owner,
                c,
                "report.snapshot",
                json!({ "from": "2026-03-01", "as_of": "2026-03-31", "basis": "cash" }),
            )
            .await,
        )),
        mar_snap_before
    );

    // May shows the exact reversal on May 10!
    let may_pl = cash_pl_snapshot(&app, &owner, c, "2026-05-01", "2026-05-31").await;
    assert_eq!(may_pl["revenue_total"], -100_000);
    assert_eq!(may_pl["net_income"], -100_000);

    let may_bs = cash_bs_snapshot(&app, &owner, c, "2026-05-31").await;
    assert_eq!(may_bs["in_balance"], true);
    assert_eq!(may_bs["asset_total"], 0);
    assert_eq!(may_bs["liability_total"], 0);
    assert_eq!(may_bs["current_earnings"], 0);

    let may_tb = cash_tb_snapshot(&app, &owner, c, "2026-05-31").await;
    assert_eq!(may_tb["in_balance"], true);
    assert!(find_tb_row(&may_tb, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).is_none());

    let may_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": a.rev_a, "from": "2026-05-01", "to": "2026-05-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(may_gl["opening_balance"], 100_000);
    assert_eq!(may_gl["closing_balance"], 0);
    assert_eq!(may_gl["line_count"], 1);
    assert_eq!(may_gl["lines"][0]["entry_date"], "2026-05-10");
    assert_eq!(may_gl["lines"][0]["debit"], 100_000);
    assert_eq!(may_gl["lines"][0]["cash_basis_event"]["is_reversal"], true);

    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);

    // ── Subcase B: Partial refund + refund_void after March close ────────────
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c2, "2026-01-01").await;
    let a2 = setup_core_accounts(&app, &owner, c2).await;
    let cust2 = create_contact(&app, &owner, c2, "Pinecrest Builders", "customer").await;

    let inv2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "invoice.create",
            json!({
                "contact_id": cust2,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Design", "quantity": "1", "unit_price_cents": 100_000, "revenue_account_id": a2.rev_a }]
            }),
        )
        .await,
    );
    let inv2_id: Uuid = inv2["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c2, "invoice.post", json!({ "id": inv2_id })).await);
    let pay2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "payment.apply",
            json!({
                "contact_id": cust2,
                "received_at": "2026-03-15T10:00:00Z",
                "amount_cents": 100_000,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv2_id, "amount_cents": 100_000 }],
            }),
        )
        .await,
    );
    let pay2_id: Uuid = pay2["payment"]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c2, "2026-03-01").await;
    let mar2_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await);
    let mar2_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await);

    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    let partial_ref = TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "payment.refund",
            json!({
                "payment_id": pay2_id,
                "amount_cents": 30_000,
                "date": "2026-05-10",
                "reason": "Partial scope reduction",
                "concession": false,
            }),
        )
        .await,
    );
    let refund_id: Uuid = partial_ref["refund"]["id"].as_str().unwrap().parse().unwrap();

    // March is UNCHANGED (not reduced AND not double-counted by the replacement app!).
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await),
        mar2_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await),
        mar2_bs_before
    );

    // May shows exactly -$300 net revenue, May BS shows $700 cash & $700 earnings, zero UNAPPLIED-AR.
    let may2_pl = cash_pl_snapshot(&app, &owner, c2, "2026-05-01", "2026-05-31").await;
    assert_eq!(may2_pl["revenue_total"], -30_000);
    let may2_bs = cash_bs_snapshot(&app, &owner, c2, "2026-05-31").await;
    assert_eq!(may2_bs["in_balance"], true);
    assert_eq!(may2_bs["asset_total"], 70_000);
    assert_eq!(may2_bs["liability_total"], 0);
    assert_eq!(may2_bs["current_earnings"], 70_000);

    // Void the May refund while May is still open: March STILL unchanged, May returns to $0.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 15, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "payment.refund_void",
            json!({ "refund_id": refund_id, "reason": "Entered in error" }),
        )
        .await,
    );
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await),
        mar2_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await),
        mar2_bs_before
    );
    let may2_pl_after_void = cash_pl_snapshot(&app, &owner, c2, "2026-05-01", "2026-05-31").await;
    assert_eq!(may2_pl_after_void["revenue_total"], 0);
    let may2_bs_after_void = cash_bs_snapshot(&app, &owner, c2, "2026-05-31").await;
    assert_eq!(may2_bs_after_void["in_balance"], true);
    assert_eq!(may2_bs_after_void["asset_total"], 100_000);
    assert_eq!(may2_bs_after_void["liability_total"], 0);
    assert_eq!(may2_bs_after_void["current_earnings"], 100_000);

    // ── Subcase C: Concession partial refund after March close ───────────────
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 20, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "payment.refund",
            json!({
                "payment_id": pay2_id,
                "amount_cents": 40_000,
                "date": "2026-05-20",
                "reason": "Goodwill concession",
                "concession": true,
            }),
        )
        .await,
    );
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await),
        mar2_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await),
        mar2_bs_before
    );
    let may2_pl_conc = cash_pl_snapshot(&app, &owner, c2, "2026-05-01", "2026-05-31").await;
    assert_eq!(may2_pl_conc["revenue_total"], -40_000);
    let may2_bs_conc = cash_bs_snapshot(&app, &owner, c2, "2026-05-31").await;
    assert_eq!(may2_bs_conc["in_balance"], true);
    assert_eq!(may2_bs_conc["asset_total"], 60_000);
    assert_eq!(may2_bs_conc["liability_total"], 0);
    assert_eq!(may2_bs_conc["current_earnings"], 60_000);

    let inv_check2 = TestApp::ok(app.run(&owner, c2, "ledger.check_invariants", empty()).await);
    assert!(
        inv_check2["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_TRIAL_BALANCE_TIES)),
        "expected trial_balance_ties to pass: {inv_check2}"
    );
}

/// Issue #242 AR `payment.unapply` and `payment.void` after period close:
/// - Unapplying a `bank_deposit` payment while the clock is in a closed period
///   is refused (`period_locked`); unapplying in May keeps March unchanged and
///   shows the reversal + `UNAPPLIED-AR` liability in May.
/// - Voiding a `clearing` payment (with processing fee) in May keeps March
///   unchanged (even if the invoice itself is subsequently voided in May) and
///   reverses both revenue and processing fee in May.
#[tokio::test]
async fn closed_period_unchanged_after_customer_payment_unapply_and_payment_void() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;

    // ── Subcase A: `payment.unapply` (bank_deposit) after March close ────────
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let c1 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    let a1 = setup_core_accounts(&app, &owner, c1).await;
    let cust1 = create_contact(&app, &owner, c1, "Redwood Services", "customer").await;

    let inv1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "invoice.create",
            json!({
                "contact_id": cust1,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Audit", "quantity": "1", "unit_price_cents": 80_000, "revenue_account_id": a1.rev_a }]
            }),
        )
        .await,
    );
    let inv1_id: Uuid = inv1["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c1, "invoice.post", json!({ "id": inv1_id })).await);

    // Bank deposit JE (Dr Bank, Cr A/R) + bank_deposit payment applied Mar 15.
    post_je(
        &app,
        &owner,
        c1,
        json!({
            "entry_date": "2026-03-15",
            "memo": "Customer deposit",
            "contact_id": cust1,
            "lines": [
                { "account_id": a1.bank, "side": "debit", "amount": 80_000 },
                { "account_id": a1.ar, "side": "credit", "amount": 80_000 },
            ]
        }),
    )
    .await;
    let pay1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "payment.apply",
            json!({
                "contact_id": cust1,
                "received_at": "2026-03-15T10:00:00Z",
                "amount_cents": 80_000,
                "receipt_mode": "bank_deposit",
                "applications": [{ "invoice_id": inv1_id, "amount_cents": 80_000 }],
            }),
        )
        .await,
    );
    let app1_id: Uuid = pay1["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c1, "2026-03-01").await;
    let mar1_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c1, "2026-03-01", "2026-03-31").await);
    let mar1_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c1, "2026-03-31").await);
    assert_eq!(mar1_pl_before["revenue_total"], 80_000);
    assert_eq!(mar1_bs_before["asset_total"], 80_000);
    assert_eq!(mar1_bs_before["liability_total"], 0);
    assert_eq!(mar1_bs_before["current_earnings"], 80_000);

    // Unapplying while clock is still inside closed March is refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "payment.unapply",
                json!({ "application_id": app1_id, "reason": "Attempt inside closed period" }),
            )
            .await
        ),
        "period_locked"
    );

    // Advance to May and unapply.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            c1,
            "payment.unapply",
            json!({ "application_id": app1_id, "reason": "Applied to wrong invoice" }),
        )
        .await,
    );
    assert_eq!(unapplied["voided_application"]["voided_on"], "2026-05-10");

    // Closed March unchanged.
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c1, "2026-03-01", "2026-03-31").await),
        mar1_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c1, "2026-03-31").await),
        mar1_bs_before
    );

    // May shows -$800 revenue reversal and $800 UNAPPLIED-AR liability (cash still in bank).
    let may1_pl = cash_pl_snapshot(&app, &owner, c1, "2026-05-01", "2026-05-31").await;
    assert_eq!(may1_pl["revenue_total"], -80_000);
    let may1_bs = cash_bs_snapshot(&app, &owner, c1, "2026-05-31").await;
    assert_eq!(may1_bs["in_balance"], true);
    assert_eq!(may1_bs["asset_total"], 80_000);
    assert_eq!(may1_bs["liability_total"], 80_000);
    assert_eq!(may1_bs["current_earnings"], 0);
    assert_eq!(
        may1_bs["liabilities"][0]["account_id"],
        UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID.to_string()
    );

    // ── Subcase B: `payment.void` (clearing + fee) then `invoice.void` ───────
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c2, "2026-01-01").await;
    let a2 = setup_core_accounts(&app, &owner, c2).await;
    let cust2 = create_contact(&app, &owner, c2, "Cedar Ridge Co", "customer").await;

    let inv2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "invoice.create",
            json!({
                "contact_id": cust2,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Implementation", "quantity": "1", "unit_price_cents": 50_000, "revenue_account_id": a2.rev_a }]
            }),
        )
        .await,
    );
    let inv2_id: Uuid = inv2["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c2, "invoice.post", json!({ "id": inv2_id })).await);

    let pay2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "payment.apply",
            json!({
                "contact_id": cust2,
                "received_at": "2026-03-15T10:00:00Z",
                "amount_cents": 50_000,
                "fee_cents": 1_500,
                "fee_account_id": a2.fees,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv2_id, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    let pay2_id: Uuid = pay2["payment"]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c2, "2026-03-01").await;
    let mar2_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await);
    let mar2_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await);
    assert_eq!(mar2_pl_before["revenue_total"], 50_000);
    assert_eq!(mar2_pl_before["expense_total"], 1_500);
    assert_eq!(mar2_pl_before["net_income"], 48_500);

    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(
            &owner,
            c2,
            "payment.void",
            json!({ "id": pay2_id, "reason": "Returned check" }),
        )
        .await,
    );

    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await),
        mar2_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await),
        mar2_bs_before
    );

    let may2_pl = cash_pl_snapshot(&app, &owner, c2, "2026-05-01", "2026-05-31").await;
    assert_eq!(may2_pl["revenue_total"], -50_000);
    assert_eq!(may2_pl["expense_total"], -1_500);
    assert_eq!(may2_pl["net_income"], -48_500);
    let may2_bs = cash_bs_snapshot(&app, &owner, c2, "2026-05-31").await;
    assert_eq!(may2_bs["in_balance"], true);
    assert_eq!(may2_bs["asset_total"], 0);
    assert_eq!(may2_bs["liability_total"], 0);
    assert_eq!(may2_bs["current_earnings"], 0);

    let inv_check = TestApp::ok(app.run(&owner, c2, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
}

/// Issue #242 AP matching cases: `vendor_payment.void` (with clearing GL) and
/// `vendor_payment.unapply` (bank outflow without clearing GL) after March is
/// closed keep March's cash P&L and balance sheet identical and recognise the
/// exact expense reversal in May.
#[tokio::test]
async fn closed_period_unchanged_after_vendor_payment_unapply_and_void() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;

    // ── Subcase A: `vendor_payment.void` (post_gl: true) after March close ───
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let c1 = app.company(&owner).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    let a1 = setup_core_accounts(&app, &owner, c1).await;
    let eq1 = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "3010", "name": "Owner Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let vendor1 = create_contact(&app, &owner, c1, "Cascadia Supply", "vendor").await;

    post_je(
        &app,
        &owner,
        c1,
        json!({
            "entry_date": "2026-03-01",
            "memo": "Seed capital",
            "lines": [
                { "account_id": a1.bank, "side": "debit", "amount": 100_000 },
                { "account_id": eq1, "side": "credit", "amount": 100_000 },
            ]
        }),
    )
    .await;

    let bill1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "bill.create",
            json!({
                "contact_id": vendor1,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [
                    { "description": "Materials", "account_id": a1.exp_a, "quantity": "1", "unit_price_cents": 40_000 },
                    { "description": "Supplies", "account_id": a1.exp_b, "quantity": "1", "unit_price_cents": 20_000 },
                ]
            }),
        )
        .await,
    );
    let bill1_id: Uuid = bill1["bill"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c1, "bill.post", json!({ "id": bill1_id })).await);

    let vp1 = TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.record",
            json!({
                "contact_id": vendor1,
                "paid_at": "2026-03-15T10:00:00Z",
                "amount_cents": 60_000,
            }),
        )
        .await,
    );
    let vp1_id: Uuid = vp1["vendor_payment"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp1_id,
                "post_gl": true,
                "applications": [{ "bill_id": bill1_id, "amount_cents": 60_000 }],
            }),
        )
        .await,
    );

    close_period_starting(&app, &owner, c1, "2026-03-01").await;
    let mar1_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c1, "2026-03-01", "2026-03-31").await);
    let mar1_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c1, "2026-03-31").await);
    assert_eq!(mar1_pl_before["expense_total"], 60_000);
    assert_eq!(mar1_pl_before["net_income"], -60_000);
    assert_eq!(mar1_bs_before["in_balance"], true);
    assert_eq!(mar1_bs_before["current_earnings"], -60_000);

    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(
            &owner,
            c1,
            "vendor_payment.void",
            json!({ "id": vp1_id, "reason": "Stopped check" }),
        )
        .await,
    );
    // Also void the bill in May — closed March MUST remain identical!
    TestApp::ok(app.confirm(&owner, c1, "bill.void", json!({ "id": bill1_id })).await);

    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c1, "2026-03-01", "2026-03-31").await),
        mar1_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c1, "2026-03-31").await),
        mar1_bs_before
    );

    let may1_pl = cash_pl_snapshot(&app, &owner, c1, "2026-05-01", "2026-05-31").await;
    assert_eq!(may1_pl["expense_total"], -60_000);
    assert_eq!(may1_pl["net_income"], 60_000);
    let may1_bs = cash_bs_snapshot(&app, &owner, c1, "2026-05-31").await;
    assert_eq!(may1_bs["in_balance"], true);
    assert_eq!(may1_bs["asset_total"], 100_000);
    assert_eq!(may1_bs["current_earnings"], 0);
    let may1_tb = cash_tb_snapshot(&app, &owner, c1, "2026-05-31").await;
    assert!(find_tb_row(&may1_tb, UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER).is_none());

    // ── Subcase B: `vendor_payment.unapply` (post_gl: false) after March close ─
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let c2 = app.company(&owner).await;
    app.open_books(&owner, c2, "2026-01-01").await;
    let a2 = setup_core_accounts(&app, &owner, c2).await;
    let eq2 = create_account(
        &app,
        &owner,
        c2,
        json!({ "number": "3010", "name": "Owner Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let vendor2 = create_contact(&app, &owner, c2, "Evergreen Materials", "vendor").await;

    post_je(
        &app,
        &owner,
        c2,
        json!({
            "entry_date": "2026-03-01",
            "memo": "Seed capital",
            "lines": [
                { "account_id": a2.bank, "side": "debit", "amount": 100_000 },
                { "account_id": eq2, "side": "credit", "amount": 100_000 },
            ]
        }),
    )
    .await;

    let bill2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "bill.create",
            json!({
                "contact_id": vendor2,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Tools", "account_id": a2.exp_a, "quantity": "1", "unit_price_cents": 40_000 }]
            }),
        )
        .await,
    );
    let bill2_id: Uuid = bill2["bill"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c2, "bill.post", json!({ "id": bill2_id })).await);

    post_je(
        &app,
        &owner,
        c2,
        json!({
            "entry_date": "2026-03-15",
            "memo": "Vendor wire",
            "contact_id": vendor2,
            "lines": [
                { "account_id": a2.ap, "side": "debit", "amount": 40_000 },
                { "account_id": a2.bank, "side": "credit", "amount": 40_000 },
            ]
        }),
    )
    .await;
    let vp2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "vendor_payment.record",
            json!({
                "contact_id": vendor2,
                "paid_at": "2026-03-15T10:00:00Z",
                "amount_cents": 40_000,
            }),
        )
        .await,
    );
    let vp2_id: Uuid = vp2["vendor_payment"]["id"].as_str().unwrap().parse().unwrap();
    let ba2 = TestApp::ok(
        app.run(
            &owner,
            c2,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp2_id,
                "post_gl": false,
                "applications": [{ "bill_id": bill2_id, "amount_cents": 40_000 }],
            }),
        )
        .await,
    );
    let ba2_id: Uuid = ba2["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c2, "2026-03-01").await;
    let mar2_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await);
    let mar2_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await);
    assert_eq!(mar2_pl_before["expense_total"], 40_000);

    // Refused inside closed March.
    assert_eq!(
        code(
            app.run(
                &owner,
                c2,
                "vendor_payment.unapply",
                json!({ "application_id": ba2_id, "reason": "Too early" }),
            )
            .await
        ),
        "period_locked"
    );

    // Advance to May and unapply.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            c2,
            "vendor_payment.unapply",
            json!({ "application_id": ba2_id, "reason": "Reallocate to another bill" }),
        )
        .await,
    );
    assert_eq!(unapplied["voided_application"]["voided_on"], "2026-05-10");

    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c2, "2026-03-01", "2026-03-31").await),
        mar2_pl_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c2, "2026-03-31").await),
        mar2_bs_before
    );

    let may2_pl = cash_pl_snapshot(&app, &owner, c2, "2026-05-01", "2026-05-31").await;
    assert_eq!(may2_pl["expense_total"], -40_000);
    assert_eq!(may2_pl["net_income"], 40_000);
    let may2_bs = cash_bs_snapshot(&app, &owner, c2, "2026-05-31").await;
    assert_eq!(may2_bs["in_balance"], true);
    assert_eq!(may2_bs["asset_total"], 100_000); // Bank 60,000 + UNAPPLIED-AP 40,000
    assert_eq!(may2_bs["current_earnings"], 0);
    assert!(may2_bs["assets"].as_array().unwrap().iter().any(|row| row["account_id"]
        == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID.to_string()
        && row["balance"] == 40_000));

    let inv_check = TestApp::ok(app.run(&owner, c2, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
}

/// Issue #242 credit-note & debit-note applications + unapplied notes rule:
/// - Unapplied credit notes and unapplied debit notes have ZERO effect on the
///   cash P&L and do NOT fabricate `UNAPPLIED-AR` / `UNAPPLIED-AP` balances.
/// - Applying in March, closing March, and unapplying (and voiding the note)
///   in May leaves closed March's cash P&L, trial balance, and balance sheet
///   identical while showing the exact reversal in May.
#[tokio::test]
async fn closed_period_unchanged_after_credit_note_and_debit_note_unapply_and_unapplied_notes_zero_on_cash_pl() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Summit Client", "customer").await;
    let vendor = create_contact(&app, &owner, c, "Alpine Vendor", "vendor").await;

    // Post invoice ($700) + credit note ($700) and bill ($500) + debit note ($500).
    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Consulting", "quantity": "1", "unit_price_cents": 70_000, "revenue_account_id": a.rev_a }]
            }),
        )
        .await,
    );
    let inv_id: Uuid = inv["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    let cn = TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-03-10",
                "lines": [{ "description": "Credit adjustment", "quantity": "1", "unit_price_cents": 70_000, "revenue_account_id": a.returns }]
            }),
        )
        .await,
    );
    let cn_id: Uuid = cn["credit_note"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "credit_note.post", json!({ "id": cn_id })).await);

    let bill = TestApp::ok(
        app.run(
            &owner,
            c,
            "bill.create",
            json!({
                "contact_id": vendor,
                "issue_date": "2026-03-05",
                "due_date": "2026-04-04",
                "lines": [{ "description": "Materials", "account_id": a.exp_a, "quantity": "1", "unit_price_cents": 50_000 }]
            }),
        )
        .await,
    );
    let bill_id: Uuid = bill["bill"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "bill.post", json!({ "id": bill_id })).await);

    let dn = TestApp::ok(
        app.run(
            &owner,
            c,
            "debit_note.create",
            json!({
                "contact_id": vendor,
                "issue_date": "2026-03-10",
                "lines": [{ "description": "Vendor credit", "account_id": a.exp_b, "quantity": "1", "unit_price_cents": 50_000 }]
            }),
        )
        .await,
    );
    let dn_id: Uuid = dn["debit_note"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "debit_note.post", json!({ "id": dn_id })).await);

    // BEFORE applying either note: cash P&L and cash TB MUST be completely empty!
    let unapplied_pl = cash_pl_snapshot(&app, &owner, c, "2026-03-01", "2026-03-31").await;
    assert_eq!(unapplied_pl["revenue_total"], 0);
    assert_eq!(unapplied_pl["expense_total"], 0);
    assert_eq!(unapplied_pl["net_income"], 0);
    let unapplied_tb = cash_tb_snapshot(&app, &owner, c, "2026-03-31").await;
    assert_eq!(unapplied_tb["in_balance"], true);
    assert!(unapplied_tb["accounts"].as_array().unwrap().is_empty());

    // Apply both notes on March 15.
    let cna = TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.apply",
            json!({
                "id": cn_id,
                "applied_on": "2026-03-15",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 70_000 }],
            }),
        )
        .await,
    );
    let cna_id: Uuid = cna["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    let dna = TestApp::ok(
        app.run(
            &owner,
            c,
            "debit_note.apply",
            json!({
                "id": dn_id,
                "applied_on": "2026-03-15",
                "applications": [{ "bill_id": bill_id, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    let dna_id: Uuid = dna["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    close_period_starting(&app, &owner, c, "2026-03-01").await;

    let mar_pl_before = strip_meta(cash_pl_snapshot(&app, &owner, c, "2026-03-01", "2026-03-31").await);
    let mar_tb_before = strip_meta(cash_tb_snapshot(&app, &owner, c, "2026-03-31").await);
    let mar_bs_before = strip_meta(cash_bs_snapshot(&app, &owner, c, "2026-03-31").await);
    assert_eq!(find_tb_row(&mar_tb_before, "4010").unwrap()["balance"], 70_000);
    assert_eq!(find_tb_row(&mar_tb_before, "4050").unwrap()["balance"], -70_000);
    assert_eq!(find_tb_row(&mar_tb_before, "5010").unwrap()["balance"], 50_000);
    assert_eq!(find_tb_row(&mar_tb_before, "6100").unwrap()["balance"], -50_000);
    assert!(find_tb_row(&mar_tb_before, UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER).is_none());
    assert!(find_tb_row(&mar_tb_before, UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER).is_none());

    // Unapplying inside closed March is refused for both credit notes and debit notes.
    assert_eq!(
        code(
            app.run(&owner, c, "credit_note.unapply", json!({ "application_id": cna_id }))
                .await
        ),
        "period_locked"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "debit_note.unapply", json!({ "application_id": dna_id }))
                .await
        ),
        "period_locked"
    );

    // Advance to May: unapply and void both the credit note and the debit note.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 10, 12, 0, 0).unwrap());
    let cn_unapp = TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.unapply",
            json!({ "application_id": cna_id, "reason": "Reversing credit" }),
        )
        .await,
    );
    assert_eq!(cn_unapp["voided_application"]["voided_on"], "2026-05-10");
    TestApp::ok(app.confirm(&owner, c, "credit_note.void", json!({ "id": cn_id })).await);

    let dn_unapp = TestApp::ok(
        app.run(
            &owner,
            c,
            "debit_note.unapply",
            json!({ "application_id": dna_id, "reason": "Reversing vendor credit" }),
        )
        .await,
    );
    assert_eq!(dn_unapp["voided_application"]["voided_on"], "2026-05-10");
    TestApp::ok(app.confirm(&owner, c, "debit_note.void", json!({ "id": dn_id })).await);

    // Closed March cash P&L, TB, and BS are UNCHANGED!
    assert_eq!(
        strip_meta(cash_pl_snapshot(&app, &owner, c, "2026-03-01", "2026-03-31").await),
        mar_pl_before
    );
    assert_eq!(
        strip_meta(cash_tb_snapshot(&app, &owner, c, "2026-03-31").await),
        mar_tb_before
    );
    assert_eq!(
        strip_meta(cash_bs_snapshot(&app, &owner, c, "2026-03-31").await),
        mar_bs_before
    );

    // May GL shows the exact reversals on 2026-05-10 for both Service Revenue and Direct Costs,
    // and May 31 cash BS & TB tie cleanly with zero balances and zero UNAPPLIED buckets!
    let may_rev_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": a.rev_a, "from": "2026-05-01", "to": "2026-05-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(may_rev_gl["opening_balance"], 70_000);
    assert_eq!(may_rev_gl["closing_balance"], 0);
    assert_eq!(may_rev_gl["lines"][0]["entry_date"], "2026-05-10");
    assert_eq!(may_rev_gl["lines"][0]["debit"], 70_000);
    assert_eq!(may_rev_gl["lines"][0]["cash_basis_event"]["is_reversal"], true);

    let may_exp_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": a.exp_a, "from": "2026-05-01", "to": "2026-05-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(may_exp_gl["opening_balance"], 50_000);
    assert_eq!(may_exp_gl["closing_balance"], 0);
    assert_eq!(may_exp_gl["lines"][0]["entry_date"], "2026-05-10");
    assert_eq!(may_exp_gl["lines"][0]["credit"], 50_000);
    assert_eq!(may_exp_gl["lines"][0]["cash_basis_event"]["is_reversal"], true);

    let may_bs = cash_bs_snapshot(&app, &owner, c, "2026-05-31").await;
    assert_eq!(may_bs["in_balance"], true);
    assert_eq!(may_bs["asset_total"], 0);
    assert_eq!(may_bs["liability_total"], 0);
    assert_eq!(may_bs["current_earnings"], 0);

    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
}

/// Issue #242 closing entries interaction:
/// Accrual year-end closing entries (`entry_type: closing`) are excluded from
/// cash-basis P&L reports (so closed-year and new-year cash P&L figures are
/// exact) and retained on as-of cash-basis balance sheets so total equity
/// (`equity_plus_earnings`) always equals true cumulative cash-basis equity and
/// the balance sheet always ties.
#[tokio::test]
async fn accrual_closing_entry_interaction_with_cash_basis_reports() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 25, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    let a = setup_core_accounts(&app, &owner, c).await;
    let retained = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3200", "name": "Retained Earnings", "account_type": "equity", "sub_type": "retained_earnings" }),
    )
    .await;
    let customer = create_contact(&app, &owner, c, "Harbor Client", "customer").await;
    let (agent, _key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 2025: Cash sale $500 on Dec 15 + unpaid Invoice $1,000 on Dec 20.
    post_je(
        &app,
        &owner,
        c,
        json!({
            "entry_date": "2025-12-15",
            "memo": "Cash sale",
            "lines": [
                { "account_id": a.bank, "side": "debit", "amount": 50_000 },
                { "account_id": a.rev_a, "side": "credit", "amount": 50_000 },
            ]
        }),
    )
    .await;
    let inv = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2025-12-20",
                "due_date": "2026-01-19",
                "lines": [{ "description": "Year-end project", "quantity": "1", "unit_price_cents": 100_000, "revenue_account_id": a.rev_a }]
            }),
        )
        .await,
    );
    let inv_id: Uuid = inv["invoice"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    // Create the January 2026 period so `proposal.approve` (which never auto-creates periods) can post on 2026-01-01.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "January 2026", "start_date": "2026-01-01", "end_date": "2026-01-31" }),
        )
        .await,
    );

    // Post accrual year-end closing entry on 2026-01-01 ($1,500 accrual income -> Retained Earnings).
    let prop = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "title": "Close 2025",
                "rationale": "Annual year-end close.",
                "payload": {
                    "close_date": "2025-12-31",
                    "splits": [{ "account_id": retained, "percent": "100" }],
                }
            }),
        )
        .await,
    );
    let prop_id: Uuid = prop["proposal"]["id"].as_str().unwrap().parse().unwrap();
    let approved = TestApp::ok(app.run(&owner, c, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(approved["proposal"]["status"], "approved");

    // Customer pays the 2025 invoice in 2026 (Jan 20).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-01-20T10:00:00Z",
                "amount_cents": 100_000,
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 100_000 }],
            }),
        )
        .await,
    );

    // Cash P&L excludes EntryType::Closing -> 2025 = $500, 2026 = $1,000.
    let pl_2025 = cash_pl_snapshot(&app, &owner, c, "2025-01-01", "2025-12-31").await;
    assert_eq!(pl_2025["revenue_total"], 50_000);
    let pl_2026 = cash_pl_snapshot(&app, &owner, c, "2026-01-01", "2026-01-31").await;
    assert_eq!(pl_2026["revenue_total"], 100_000);

    // As-of Cash Balance Sheets tie on every date; total equity (`equity_plus_earnings`)
    // matches cumulative cash earnings ($500 before payment, $1,500 after payment).
    let bs_2025 = cash_bs_snapshot(&app, &owner, c, "2025-12-31").await;
    assert_eq!(bs_2025["in_balance"], true);
    assert_eq!(bs_2025["asset_total"], 50_000);
    assert_eq!(bs_2025["equity_plus_earnings"], 50_000);

    let bs_jan1 = cash_bs_snapshot(&app, &owner, c, "2026-01-01").await;
    assert_eq!(bs_jan1["in_balance"], true);
    assert_eq!(bs_jan1["asset_total"], 50_000);
    assert_eq!(bs_jan1["equity_total"], 150_000);
    assert_eq!(bs_jan1["current_earnings"], -100_000);
    assert_eq!(bs_jan1["equity_plus_earnings"], 50_000);

    let bs_jan31 = cash_bs_snapshot(&app, &owner, c, "2026-01-31").await;
    assert_eq!(bs_jan31["in_balance"], true);
    assert_eq!(bs_jan31["asset_total"], 150_000);
    assert_eq!(bs_jan31["equity_total"], 150_000);
    assert_eq!(bs_jan31["current_earnings"], 0);
    assert_eq!(bs_jan31["equity_plus_earnings"], 150_000);

    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_check["ok"], true);
}
