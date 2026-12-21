mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_period(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    name: &str,
    start: &str,
    end: &str,
) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    );
    Uuid::parse_str(v["period"]["id"].as_str().unwrap()).unwrap()
}

async fn post_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    entry_date: &str,
    lines: Value,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": entry_date,
                "lines": lines,
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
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

fn assert_reconciles(report: &Value) {
    let op_net = report["operating"]["net"].as_i64().unwrap();
    let inv_net = report["investing"]["net"].as_i64().unwrap();
    let fin_net = report["financing"]["net"].as_i64().unwrap();
    let oth_net = report["other"]["net"].as_i64().unwrap();
    let net_change = report["net_change"].as_i64().unwrap();
    let cash_start = report["cash_start"].as_i64().unwrap();
    let cash_end = report["cash_end"].as_i64().unwrap();

    assert_eq!(report["method"], "direct");
    assert_eq!(report["in_balance"], true, "report out of balance: {report}");
    assert_eq!(net_change, op_net + inv_net + fin_net + oth_net);
    assert_eq!(net_change, cash_end - cash_start);
    assert!(report["meta"].get("warnings").is_none());

    for section in ["operating", "investing", "financing", "other"] {
        let bucket = &report[section];
        let inflows = bucket["inflows"].as_i64().unwrap();
        let outflows = bucket["outflows"].as_i64().unwrap();
        let net = bucket["net"].as_i64().unwrap();
        assert_eq!(net, inflows - outflows);

        let rows = bucket["accounts"].as_array().unwrap();
        let sum_in: i64 = rows.iter().map(|r| r["inflows"].as_i64().unwrap()).sum();
        let sum_out: i64 = rows.iter().map(|r| r["outflows"].as_i64().unwrap()).sum();
        let sum_net: i64 = rows.iter().map(|r| r["net"].as_i64().unwrap()).sum();
        assert_eq!(sum_in, inflows);
        assert_eq!(sum_out, outflows);
        assert_eq!(sum_net, net);
    }
}

/// Ported from Rails `spec/services/books/reports/cash_flow_ties_spec.rb`:
/// reconciles across operating, investing, financing, inter-cash transfers,
/// non-cash entries, and zero-cash-account companies, and agrees with
/// `report.balance_sheet` cash balances.
#[tokio::test]
async fn cash_flow_ties_and_matches_balance_sheet() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    create_period(&app, &owner, c, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let eq = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Rent Expense", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;
    let fa = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1510", "name": "Equipment", "account_type": "asset", "sub_type": "fixed_asset" }),
    )
    .await;
    let loan = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2510", "name": "Bank Loan", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;

    // Pre-period: owner funds business ($5,000 into bank on Jan 1).
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-01",
        json!([
            { "account_id": bank, "side": "debit", "amount": 500_000 },
            { "account_id": eq, "side": "credit", "amount": 500_000 },
        ]),
    )
    .await;

    // Operating: revenue received in cash ($800).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        json!([
            { "account_id": cash, "side": "debit", "amount": 80_000 },
            { "account_id": rev, "side": "credit", "amount": 80_000 },
        ]),
    )
    .await;

    // Operating: rent paid from bank ($300).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": exp, "side": "debit", "amount": 30_000 },
            { "account_id": bank, "side": "credit", "amount": 30_000 },
        ]),
    )
    .await;

    // Non-cash expense on credit (must NOT appear in cash flow).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-12",
        json!([
            { "account_id": exp, "side": "debit", "amount": 50_000 },
            { "account_id": ap, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;

    // Investing: buy equipment with cash ($1,000).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-15",
        json!([
            { "account_id": fa, "side": "debit", "amount": 100_000 },
            { "account_id": cash, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;

    // Financing: receive loan proceeds into bank ($2,000).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-20",
        json!([
            { "account_id": bank, "side": "debit", "amount": 200_000 },
            { "account_id": loan, "side": "credit", "amount": 200_000 },
        ]),
    )
    .await;

    // Inter-cash transfer: bank -> cash ($500) classified as `other`, net 0.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-22",
        json!([
            { "account_id": cash, "side": "debit", "amount": 50_000 },
            { "account_id": bank, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;

    // Draft entry must be ignored completely.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-25",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 999_999 },
                    { "account_id": rev, "side": "credit", "amount": 999_999 },
                ],
            }),
        )
        .await,
    );

    let report = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );

    assert_reconciles(&report);
    assert_eq!(report["cash_start"], 500_000);
    assert_eq!(report["cash_end"], 650_000);
    assert_eq!(report["net_change"], 150_000);

    assert_eq!(report["operating"]["inflows"], 80_000);
    assert_eq!(report["operating"]["outflows"], 30_000);
    assert_eq!(report["operating"]["net"], 50_000);
    assert_eq!(report["operating"]["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(report["operating"]["accounts"][0]["account_number"], "4010");
    assert_eq!(report["operating"]["accounts"][1]["account_number"], "5010");

    assert_eq!(report["investing"]["inflows"], 0);
    assert_eq!(report["investing"]["outflows"], 100_000);
    assert_eq!(report["investing"]["net"], -100_000);

    assert_eq!(report["financing"]["inflows"], 200_000);
    assert_eq!(report["financing"]["outflows"], 0);
    assert_eq!(report["financing"]["net"], 200_000);

    assert_eq!(report["other"]["inflows"], 50_000);
    assert_eq!(report["other"]["outflows"], 50_000);
    assert_eq!(report["other"]["net"], 0);
    assert_eq!(report["other"]["accounts"].as_array().unwrap().len(), 2);

    // Cross-check cash_start and cash_end against report.balance_sheet.
    let bs_start = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let bs_end = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    let bs_cash_sum = |bs: &Value| -> i64 {
        bs["assets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["account_number"] == "1010" || a["account_number"] == "1020")
            .map(|a| a["balance"].as_i64().unwrap())
            .sum()
    };
    assert_eq!(report["cash_start"], bs_cash_sum(&bs_start));
    assert_eq!(report["cash_end"], bs_cash_sum(&bs_end));

    // Company with no cash accounts returns zeros and reconciles.
    let c_no_cash = app.company(&owner).await;
    app.open_books(&owner, c_no_cash, "2000-01-01").await;
    create_period(&app, &owner, c_no_cash, "Q1 2026", "2026-01-01", "2026-03-31").await;
    let nc_eq = create_account(
        &app,
        &owner,
        c_no_cash,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let nc_rev = create_account(
        &app,
        &owner,
        c_no_cash,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c_no_cash,
        "2026-01-15",
        json!([
            { "account_id": nc_eq, "side": "debit", "amount": 10_000 },
            { "account_id": nc_rev, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    let empty_report = TestApp::ok(
        app.run(
            &owner,
            c_no_cash,
            "report.cash_flow",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_reconciles(&empty_report);
    assert_eq!(empty_report["net_change"], 0);
    assert_eq!(empty_report["cash_start"], 0);
    assert_eq!(empty_report["cash_end"], 0);
}

/// Ported from Rails `spec/services/books/reports/cash_flow_override_spec.rb`.
#[tokio::test]
async fn cash_flow_category_overrides_and_fallback() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    create_period(&app, &owner, c, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    // AP normally falls into "operating"; override to "financing".
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "2010",
            "name": "AP",
            "account_type": "liability",
            "sub_type": "accounts_payable",
            "cash_flow_category": "financing"
        }),
    )
    .await;
    // Fixed asset normally falls into "investing"; override to "operating".
    let supplies = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "1510",
            "name": "Office Supplies",
            "account_type": "asset",
            "sub_type": "fixed_asset",
            "cash_flow_category": "operating"
        }),
    )
    .await;
    // Fixed asset with no override -> falls back to "investing".
    let equip = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "1520",
            "name": "Equipment",
            "account_type": "asset",
            "sub_type": "fixed_asset"
        }),
    )
    .await;

    post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        json!([
            { "account_id": ap, "side": "debit", "amount": 50_000 },
            { "account_id": cash, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": supplies, "side": "debit", "amount": 20_000 },
            { "account_id": cash, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-15",
        json!([
            { "account_id": equip, "side": "debit", "amount": 100_000 },
            { "account_id": cash, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;

    let r = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&r);
    assert_eq!(r["operating"]["outflows"], 20_000); // 20_000 Supplies
    assert_eq!(r["financing"]["outflows"], 50_000); // 50_000 AP (overridden)
    assert_eq!(r["investing"]["outflows"], 100_000); // 100_000 Equipment
    assert_eq!(r["other"]["net"], 0);

    // Clear the override on `supplies` -> it reverts to investing immediately.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "account.update",
            json!({ "id": supplies, "cash_flow_category": null }),
        )
        .await,
    );
    let r2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&r2);
    assert_eq!(r2["operating"]["outflows"], 0);
    assert_eq!(r2["financing"]["outflows"], 50_000);
    assert_eq!(r2["investing"]["outflows"], 120_000);
}

/// Ported from Rails `spec/services/books/reports/date_boundary_spec.rb`, plus
/// default `from`/`to` from `cx.now`, invalid range check, and inactive cash
/// accounts with activity.
#[tokio::test]
async fn date_boundaries_defaults_and_inactive_cash_accounts() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    create_period(&app, &owner, c, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let old_bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Closed Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    // One day before from (Jan 31): goes into cash_start, excluded from Feb inflows.
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-31",
        json!([
            { "account_id": cash, "side": "debit", "amount": 11_100 },
            { "account_id": rev, "side": "credit", "amount": 11_100 },
        ]),
    )
    .await;
    // On from date (Feb 1): included.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-01",
        json!([
            { "account_id": cash, "side": "debit", "amount": 20_000 },
            { "account_id": rev, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;
    // Activity on a bank account that is later swept out (Mar 2, after Feb)
    // and deactivated: Feb cash flow must STILL include this inactive bank!
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-15",
        json!([
            { "account_id": old_bank, "side": "debit", "amount": 5_000 },
            { "account_id": rev, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-02",
        json!([
            { "account_id": cash, "side": "debit", "amount": 5_000 },
            { "account_id": old_bank, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    TestApp::ok(
        app.run(&owner, c, "account.deactivate", json!({ "id": old_bank }))
            .await,
    );

    // On to date (Feb 28): included.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-28",
        json!([
            { "account_id": cash, "side": "debit", "amount": 30_000 },
            { "account_id": rev, "side": "credit", "amount": 30_000 },
        ]),
    )
    .await;
    // One day after to (Mar 1): excluded from Feb flows and cash_end.
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-01",
        json!([
            { "account_id": cash, "side": "debit", "amount": 44_400 },
            { "account_id": rev, "side": "credit", "amount": 44_400 },
        ]),
    )
    .await;

    let feb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&feb);
    assert_eq!(feb["cash_start"], 11_100);
    assert_eq!(feb["operating"]["inflows"], 55_000); // 20_000 + 5_000 (inactive bank) + 30_000
    assert_eq!(feb["net_change"], 55_000);
    assert_eq!(feb["cash_end"], 66_100);

    // Defaults to first of current month through today via cx.now.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 14, 0, 0).unwrap());
    let defaulted = TestApp::ok(app.run(&owner, c, "report.cash_flow", empty()).await);
    assert_reconciles(&defaulted);
    assert_eq!(defaulted["from"], "2026-02-01");
    assert_eq!(defaulted["to"], "2026-02-20");
    assert_eq!(defaulted["operating"]["inflows"], 25_000); // Feb 1 + Feb 15 only
    assert_eq!(defaulted["cash_end"], 36_100);

    // from > to refused as invalid_input.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.cash_flow",
                json!({ "from": "2026-02-28", "to": "2026-02-01" }),
            )
            .await
        ),
        "invalid_input"
    );
}

/// Verifies the "Don't carry over" fix: compound entries with several
/// counterpart accounts split cash lines pro rata in integer cents
/// (largest-remainder, deterministic order by account number then id) instead
/// of assigning the whole cash line to a single category.
#[tokio::test]
async fn compound_entries_split_pro_rata_with_largest_remainder() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    create_period(&app, &owner, c, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let equip = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1510", "name": "Equipment", "account_type": "asset", "sub_type": "fixed_asset" }),
    )
    .await;
    let loan = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2510", "name": "Loan", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let rent = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Rent", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;

    // Entry 1: Single $1.00 (100 cents) cash outflow split evenly across 3
    // equal-weight counterparts in Investing (1510), Financing (2510), and
    // Operating (5010) -> 34 / 33 / 33 cents by account_number tie-break!
    // (Use a 100-cent cash line + 200-cent non-cash AP credit so the 3 debit
    // counterparts are 100 cents each = 300 total, and cash is 100 cents.)
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "AP", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": equip, "side": "debit", "amount": 100 },
            { "account_id": loan, "side": "debit", "amount": 100 },
            { "account_id": rent, "side": "debit", "amount": 100 },
            { "account_id": cash, "side": "credit", "amount": 100 },
            { "account_id": ap, "side": "credit", "amount": 200 },
        ]),
    )
    .await;

    let r = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&r);
    // 1510 < 2510 < 5010 -> 1510 (Investing) wins the tied remainder cent.
    assert_eq!(r["investing"]["outflows"], 34);
    assert_eq!(r["financing"]["outflows"], 33);
    assert_eq!(r["operating"]["outflows"], 33);
    assert_eq!(r["other"]["outflows"], 0);
    assert_eq!(r["net_change"], -100);
}

/// Reversals on both dates: same-period reversal and cross-period void reversal
/// follow the single inclusion rule (`status IN ('posted', 'reversed')`, each
/// entry on its own date) and reconcile in both periods.
#[tokio::test]
async fn reversals_on_same_and_different_dates_reconcile() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let jan_period = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let _feb_period = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Expense", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;

    // Cross-period void reversal: post $500 revenue in Jan, close Jan, void-reverse on Feb 5.
    let jan_entry = post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        json!([
            { "account_id": cash, "side": "debit", "amount": 50_000 },
            { "account_id": rev, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period })).await);
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({
                "id": jan_entry,
                "void_date": "2026-02-05"
            }),
        )
        .await,
    );

    // Same-period reversal: post $200 expense on Feb 10, reverse on same date.
    let feb_entry = post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": exp, "side": "debit", "amount": 20_000 },
            { "account_id": cash, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.reverse",
            json!({
                "id": feb_entry
            }),
        )
        .await,
    );

    // January shows the original $500 inflow and reconciles.
    let jan = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_reconciles(&jan);
    assert_eq!(jan["cash_start"], 0);
    assert_eq!(jan["operating"]["inflows"], 50_000);
    assert_eq!(jan["operating"]["outflows"], 0);
    assert_eq!(jan["net_change"], 50_000);
    assert_eq!(jan["cash_end"], 50_000);

    // February starts at $500, sees the -$500 void reversal plus the +/-$200
    // same-period reversal (net 0 for expense), ends at $0, and reconciles.
    let feb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&feb);
    assert_eq!(feb["cash_start"], 50_000);
    assert_eq!(feb["cash_end"], 0);
    assert_eq!(feb["net_change"], -50_000);
    assert_eq!(feb["operating"]["inflows"], 20_000);
    assert_eq!(feb["operating"]["outflows"], 70_000); // 50_000 rev reversal + 20_000 exp
    assert_eq!(feb["operating"]["net"], -50_000);
}

/// Segment filtering restricts cash lines and cash_start/cash_end without
/// double-counting multi-segment lines, retains counterpart category inference
/// even when only the cash line is tagged, and validates foreign/mismatched
/// segment filters.
#[tokio::test]
async fn segment_filtering_reconciles_and_validates() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    create_period(&app, &owner, c, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Rent", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;

    let prop_type: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Property", "code": "property" }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let dept_type: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "department" }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let oak: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": prop_type, "name": "Oak", "code": "oak" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let elm: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": prop_type, "name": "Elm", "code": "elm" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let ops: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": dept_type, "name": "Ops", "code": "ops" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Jan pre-period balance for Oak: +$400.
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-15",
        json!([
            { "account_id": cash, "side": "debit", "amount": 40_000, "segments": [{ "segment_type_id": prop_type, "segment_id": oak }] },
            { "account_id": rev, "side": "credit", "amount": 40_000, "segments": [{ "segment_type_id": prop_type, "segment_id": oak }] },
        ]),
    )
    .await;

    // Feb Entry 1: Cash line tagged with BOTH Oak and Ops (must not double-count),
    // while counterpart Rev line is intentionally untagged (still infers Operating!).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            {
                "account_id": cash,
                "side": "debit",
                "amount": 50_000,
                "segments": [
                    { "segment_type_id": prop_type, "segment_id": oak },
                    { "segment_type_id": dept_type, "segment_id": ops },
                ]
            },
            { "account_id": rev, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;

    // Feb Entry 2: Elm only (-$200).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-12",
        json!([
            { "account_id": exp, "side": "debit", "amount": 20_000, "segments": [{ "segment_type_id": prop_type, "segment_id": elm }] },
            { "account_id": cash, "side": "credit", "amount": 20_000, "segments": [{ "segment_type_id": prop_type, "segment_id": elm }] },
        ]),
    )
    .await;

    // Filter by Oak: cash_start = 40_000, Feb inflow = 50_000 (Operating), cash_end = 90_000.
    let oak_cf = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "segment_id": oak }),
        )
        .await,
    );
    assert_reconciles(&oak_cf);
    assert_eq!(oak_cf["cash_start"], 40_000);
    assert_eq!(oak_cf["operating"]["inflows"], 50_000);
    assert_eq!(oak_cf["operating"]["outflows"], 0);
    assert_eq!(oak_cf["cash_end"], 90_000);
    assert_eq!(oak_cf["meta"]["params"]["segment_id"], oak.to_string());

    // Filter by segment_type_id = Property: Oak (+50k) and Elm (-20k).
    let prop_cf = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "segment_type_id": prop_type }),
        )
        .await,
    );
    assert_reconciles(&prop_cf);
    assert_eq!(prop_cf["cash_start"], 40_000);
    assert_eq!(prop_cf["operating"]["inflows"], 50_000);
    assert_eq!(prop_cf["operating"]["outflows"], 20_000);
    assert_eq!(prop_cf["net_change"], 30_000);
    assert_eq!(prop_cf["cash_end"], 70_000);

    // Mismatched segment_type_id + segment_id refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.cash_flow",
                json!({ "segment_type_id": dept_type, "segment_id": oak }),
            )
            .await
        ),
        "segment_wrong_type"
    );
    // Unknown segment_id / segment_type_id return not_found.
    assert_eq!(
        code(
            app.run(&owner, c, "report.cash_flow", json!({ "segment_id": Uuid::new_v4() }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.cash_flow",
                json!({ "segment_type_id": Uuid::new_v4() }),
            )
            .await
        ),
        "not_found"
    );

    // Foreign company's segment_id / segment_type_id return not_found (RLS).
    let other_c = app.company(&owner).await;
    TestApp::ok(
        app.run(
            &owner,
            other_c,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );
    let foreign_type: Uuid = TestApp::ok(
        app.run(
            &owner,
            other_c,
            "segment_type.create",
            json!({ "name": "Other", "code": "other" }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let foreign_seg: Uuid = TestApp::ok(
        app.run(
            &owner,
            other_c,
            "segment.create",
            json!({ "segment_type_id": foreign_type, "name": "Foreign", "code": "for" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        code(
            app.run(&owner, c, "report.cash_flow", json!({ "segment_id": foreign_seg }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.cash_flow",
                json!({ "segment_type_id": foreign_type }),
            )
            .await
        ),
        "not_found"
    );
}

/// Basis resolution, permissions, agents, MCP, REST, zero event emission, and
/// strict company isolation.
#[tokio::test]
async fn basis_auth_mcp_rest_events_and_company_isolation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.open_books(&owner, c1, "2000-01-01").await;
    app.open_books(&owner, c2, "2000-01-01").await;
    create_period(&app, &owner, c1, "Q1 2026", "2026-01-01", "2026-03-31").await;
    create_period(&app, &owner, c2, "Q1 2026", "2026-01-01", "2026-03-31").await;

    let c1_cash = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let c1_rev = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c1,
        "2026-02-10",
        json!([
            { "account_id": c1_cash, "side": "debit", "amount": 75_000 },
            { "account_id": c1_rev, "side": "credit", "amount": 75_000 },
        ]),
    )
    .await;

    // Company 2 has its own separate cash flow (empty) and cannot see Company 1.
    let c2_cf = TestApp::ok(
        app.run(
            &owner,
            c2,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_reconciles(&c2_cf);
    assert_eq!(c2_cf["net_change"], 0);
    assert_eq!(c2_cf["cash_start"], 0);
    assert_eq!(c2_cf["cash_end"], 0);

    // Basis handling: cash succeeds explicitly and via company default_basis,
    // and explicit accrual overrides.
    let cash_ok = TestApp::ok(
        app.run(
            &owner,
            c1,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(cash_ok["basis"], "cash");
    assert_eq!(cash_ok["net_change"], 75_000);
    TestApp::ok(
        app.run(&owner, c1, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    let default_cash = TestApp::ok(
        app.run(
            &owner,
            c1,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(default_cash["basis"], "cash");
    let accrual_ok = TestApp::ok(
        app.run(
            &owner,
            c1,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "accrual" }),
        )
        .await,
    );
    assert_eq!(accrual_ok["basis"], "accrual");
    assert_eq!(accrual_ok["net_change"], 75_000);
    // Restore default_basis to accrual.
    TestApp::ok(
        app.run(&owner, c1, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );

    // Unknown fields refused.
    assert_eq!(
        code(app.run(&owner, c1, "report.cash_flow", json!({ "extra": 1 })).await),
        "invalid_input"
    );

    // Auth & roles: viewer allowed, stranger not_found, read agent allowed,
    // prepare-only agent forbidden, cross-company agent forbidden.
    let events_before = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    TestApp::ok(
        app.run(
            &viewer,
            c1,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    let events_after = TestApp::ok(app.run(&owner, c1, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after, "read command must emit no events");

    assert_eq!(
        code(app.run(&stranger, c1, "report.cash_flow", empty()).await),
        "not_found"
    );

    let (read_agent, read_key) = app.agent(c1, &owner, &[Permission::Read]).await;
    let (prepare_agent, _) = app.agent(c1, &owner, &[Permission::Prepare]).await;
    let agent_res = TestApp::ok(
        app.run(
            &read_agent,
            c1,
            "report.cash_flow",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(agent_res["net_change"], 75_000);
    assert_eq!(
        code(app.run(&prepare_agent, c1, "report.cash_flow", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, c2, "report.cash_flow", empty()).await),
        "forbidden"
    );

    // REST route works.
    let req = Request::post(format!("/api/companies/{c1}/commands/report.cash_flow"))
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "input": { "from": "2026-02-01", "to": "2026-02-28" } }).to_string(),
        ))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["net_change"], 75_000);

    // MCP exposes report_cash_flow with readOnlyHint=true and runs it.
    let list = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "report_cash_flow")
        .expect("report_cash_flow missing from MCP tools/list");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_cash_flow",
                "arguments": { "from": "2026-02-01", "to": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["net_change"], 75_000);
    assert_eq!(call["result"]["structuredContent"]["in_balance"], true);
}
