mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::{accounts, reports};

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
    memo: Option<&str>,
    contact_id: Option<Uuid>,
    lines: Value,
) -> Uuid {
    let mut input = json!({
        "entry_date": entry_date,
        "lines": lines,
    });
    if let Some(m) = memo {
        input["memo"] = json!(m);
    }
    if let Some(cid) = contact_id {
        input["contact_id"] = json!(cid);
    }
    let created = TestApp::ok(app.run(actor, company, "journal.create", input).await);
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
}

#[allow(clippy::too_many_arguments)]
async fn insert_posted_workflow_entry(
    app: &TestApp,
    company: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    entry_type: &str,
    memo: &str,
    reversal_of_id: Option<Uuid>,
    lines: &[(Uuid, &str, i64)],
) -> Uuid {
    let entry_id = visibooks_store::new_id();
    let now = app.now();
    let mut tx = app.store.begin(company).await.unwrap();
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, reversal_of_id,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', $6, 'manual', 'normal', $7, 0, $8, $8)",
    )
    .bind(entry_id)
    .bind(company)
    .bind(period_id)
    .bind(entry_date)
    .bind(memo)
    .bind(entry_type)
    .bind(reversal_of_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();

    for (idx, (account_id, side, amount_cents)) in lines.iter().enumerate() {
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id,
                 side, amount_cents, position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(visibooks_store::new_id())
        .bind(company)
        .bind(entry_id)
        .bind(*account_id)
        .bind(*side)
        .bind(*amount_cents)
        .bind((idx + 1) as i32)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
    }

    sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2, updated_at = $2 WHERE id = $1")
        .bind(entry_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();

    if let Some(orig_id) = reversal_of_id {
        sqlx::query(
            "UPDATE journal_entries SET status = 'reversed', reversed_by_id = $2, updated_at = $3 WHERE id = $1",
        )
        .bind(orig_id)
        .bind(entry_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
    }

    tx.commit().await.unwrap();
    entry_id
}

fn find_tb_row<'a>(report: &'a Value, account_number: &str) -> Option<&'a Value> {
    report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_number"] == account_number)
}

fn find_bs_row<'a>(report: &'a Value, section: &str, account_number: &str) -> Option<&'a Value> {
    report[section]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_number"] == account_number)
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

/// Ported from Rails `spec/services/books/reports/general_ledger_spec.rb` and
/// `spec/requests/api/books/report_drilldown_spec.rb`:
/// - Single-account GL by id and by number with opening, running, closing balances
/// - Memo fallback (line memo else entry memo), draft exclusion, ordering
/// - Empty activity account returns 0/0/[]
/// - Credit-normal & contra accounts sign balances to normal_balance
/// - Ties exactly to `report.trial_balance` and `report.balance_sheet`
#[tokio::test]
async fn single_account_gl_ties_to_trial_balance_and_balance_sheet() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let accum_dep = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "1590",
            "name": "Accumulated Depreciation",
            "account_type": "asset",
            "sub_type": "contra_asset",
            "normal_balance": "credit",
        }),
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
    let unused = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1090", "name": "Unused Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    // Pre-range entry (forms opening balance for Feb).
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some("January sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 100_000 },
            { "account_id": rev, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;

    // In-range entries (Feb 1 and Feb 15).
    let feb_sale_id = post_entry(
        &app,
        &owner,
        c,
        "2026-02-01",
        Some("Feb customer payment"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 50_000, "memo": "Wire transfer" },
            { "account_id": rev, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;
    let feb_rent_id = post_entry(
        &app,
        &owner,
        c,
        "2026-02-15",
        Some("Office rent"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 30_000 },
            { "account_id": cash, "side": "credit", "amount": 30_000 },
        ]),
    )
    .await;
    // Contra-asset depreciation entry on Feb 20.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-20",
        Some("Monthly depreciation"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 5_000 },
            { "account_id": accum_dep, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;

    // Draft entry in Feb: must never appear.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-10",
                "memo": "Unposted draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 77_700 },
                    { "account_id": rev, "side": "credit", "amount": 77_700 },
                ]
            }),
        )
        .await,
    );

    // Post-range entry in March: must not appear in Feb GL.
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-05",
        Some("March sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 88_800 },
            { "account_id": rev, "side": "credit", "amount": 88_800 },
        ]),
    )
    .await;

    // Query Cash by account_id and by account_number: both produce identical results.
    let cash_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": cash, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    let cash_gl_by_num = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_number": "1010", "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(cash_gl["opening_balance"], cash_gl_by_num["opening_balance"]);
    assert_eq!(cash_gl["closing_balance"], cash_gl_by_num["closing_balance"]);
    assert_eq!(cash_gl["lines"], cash_gl_by_num["lines"]);

    assert_eq!(cash_gl["account"]["id"], cash.to_string());
    assert_eq!(cash_gl["account"]["number"], "1010");
    assert_eq!(cash_gl["opening_balance"], 100_000);
    assert_eq!(cash_gl["closing_balance"], 120_000);
    assert_eq!(cash_gl["line_count"], 2);

    let lines = cash_gl["lines"].as_array().unwrap();
    // Line 1 uses line memo over entry memo.
    assert_eq!(lines[0]["journal_entry_id"], feb_sale_id.to_string());
    assert_eq!(lines[0]["entry_date"], "2026-02-01");
    assert_eq!(lines[0]["memo"], "Wire transfer");
    assert_eq!(lines[0]["debit"], 50_000);
    assert_eq!(lines[0]["credit"], 0);
    assert_eq!(lines[0]["running_balance"], 150_000);

    // Line 2 falls back to entry memo.
    assert_eq!(lines[1]["journal_entry_id"], feb_rent_id.to_string());
    assert_eq!(lines[1]["entry_date"], "2026-02-15");
    assert_eq!(lines[1]["memo"], "Office rent");
    assert_eq!(lines[1]["debit"], 0);
    assert_eq!(lines[1]["credit"], 30_000);
    assert_eq!(lines[1]["running_balance"], 120_000);

    // Credit-normal account (Revenue) reports positive opening, running, closing.
    let rev_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": rev, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(rev_gl["opening_balance"], 100_000);
    assert_eq!(rev_gl["line_count"], 1);
    assert_eq!(rev_gl["lines"][0]["memo"], "Feb customer payment");
    assert_eq!(rev_gl["lines"][0]["running_balance"], 150_000);
    assert_eq!(rev_gl["closing_balance"], 150_000);

    // Contra asset (credit-normal) reports positive normal-side balance in GL & TB,
    // and negated section balance in Balance Sheet.
    let dep_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": accum_dep, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(dep_gl["opening_balance"], 0);
    assert_eq!(dep_gl["closing_balance"], 5_000);

    // Unused account returns empty lines and zero opening/closing.
    let empty_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": unused, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(empty_gl["opening_balance"], 0);
    assert_eq!(empty_gl["closing_balance"], 0);
    assert_eq!(empty_gl["line_count"], 0);
    assert_eq!(empty_gl["lines"], json!([]));

    // Verify exact tie to report.trial_balance and report.balance_sheet as of 2026-02-28!
    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    let bs = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    assert_eq!(cash_gl["closing_balance"], find_tb_row(&tb, "1010").unwrap()["balance"]);
    assert_eq!(
        cash_gl["closing_balance"],
        find_bs_row(&bs, "assets", "1010").unwrap()["balance"]
    );
    assert_eq!(rev_gl["closing_balance"], find_tb_row(&tb, "4010").unwrap()["balance"]);
    assert_eq!(dep_gl["closing_balance"], find_tb_row(&tb, "1590").unwrap()["balance"]);
    assert_eq!(
        -dep_gl["closing_balance"].as_i64().unwrap(),
        find_bs_row(&bs, "assets", "1590").unwrap()["balance"].as_i64().unwrap()
    );

    // Don't carry over: legacy source_report parameter is rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.general_ledger",
                json!({ "account_id": cash, "source_report": "balance_sheet" }),
            )
            .await
        ),
        "invalid_input"
    );
}

/// Reversals (same-date and later-date void-reversal) appear on both dates
/// under VisiBooks' single inclusion rule, and GL ties to TB, BS, and P&L.
#[tokio::test]
async fn reversals_appear_on_both_dates_and_tie_to_all_statements() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let jan = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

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
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    // Original entry on Jan 5, void-reversed on Feb 5.
    let orig_id = post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some("January invoice"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": rev, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    let rev_id = insert_posted_workflow_entry(
        &app,
        c,
        feb,
        NaiveDate::from_ymd_opt(2026, 2, 5).unwrap(),
        "reversing",
        "Void reversal of: January invoice",
        Some(orig_id),
        &[(rev, "debit", 10_000), (cash, "credit", 10_000)],
    )
    .await;

    // Also test a same-date reversal in Jan (Jan 20).
    let same_day_orig = post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        Some("Mistaken entry"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 5_000 },
            { "account_id": rev, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    let same_day_rev = insert_posted_workflow_entry(
        &app,
        c,
        jan,
        NaiveDate::from_ymd_opt(2026, 1, 20).unwrap(),
        "reversing",
        "Reversal of: Mistaken entry",
        Some(same_day_orig),
        &[(rev, "debit", 5_000), (cash, "credit", 5_000)],
    )
    .await;

    // Jan GL: shows Jan 5 original (+10k), Jan 20 original (+5k), Jan 20 reversal (-5k) -> closes at 10k.
    let jan_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": cash, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(jan_gl["opening_balance"], 0);
    assert_eq!(jan_gl["closing_balance"], 10_000);
    assert_eq!(jan_gl["line_count"], 3);
    assert_eq!(jan_gl["lines"][0]["journal_entry_id"], orig_id.to_string());
    assert_eq!(jan_gl["lines"][0]["status"], "reversed");
    assert_eq!(jan_gl["lines"][1]["journal_entry_id"], same_day_orig.to_string());
    assert_eq!(jan_gl["lines"][2]["journal_entry_id"], same_day_rev.to_string());
    assert_eq!(jan_gl["lines"][2]["entry_type"], "reversing");
    assert_eq!(jan_gl["lines"][2]["running_balance"], 10_000);

    // Feb GL: opening balance is 10k (preserving Jan history!), Feb 5 reversal brings closing to 0.
    let feb_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": cash, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(feb_gl["opening_balance"], 10_000);
    assert_eq!(feb_gl["line_count"], 1);
    assert_eq!(feb_gl["lines"][0]["journal_entry_id"], rev_id.to_string());
    assert_eq!(feb_gl["lines"][0]["entry_type"], "reversing");
    assert_eq!(feb_gl["closing_balance"], 0);

    // Full Jan..Feb GL shows BOTH original and reversal dates.
    let full_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": cash, "from": "2026-01-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(full_gl["line_count"], 4);
    assert_eq!(full_gl["closing_balance"], 0);

    // Ties to trial_balance & balance_sheet on both Jan 31 and Feb 28!
    let tb_jan = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let bs_jan = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(
        jan_gl["closing_balance"],
        find_tb_row(&tb_jan, "1010").unwrap()["balance"]
    );
    assert_eq!(
        jan_gl["closing_balance"],
        find_bs_row(&bs_jan, "assets", "1010").unwrap()["balance"]
    );

    let tb_feb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    let bs_feb = TestApp::ok(
        app.run(&owner, c, "report.balance_sheet", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    assert_eq!(
        feb_gl["closing_balance"],
        find_tb_row(&tb_feb, "1010").unwrap()["balance"]
    );
    assert_eq!(
        feb_gl["closing_balance"],
        find_bs_row(&bs_feb, "assets", "1010").unwrap()["balance"]
    );

    // Account activity also includes both original and reversal dates.
    let activity = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_number": "1010", "from": "2026-01-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(activity["line_count"], 4);
    assert_eq!(activity["net_change"], 0);
}

/// P&L drill-down (`exclude_closing: true`) forces opening_balance to 0,
/// excludes closing entries, and ties to `ledger::profit_loss_totals` (and
/// `report.snapshot` P&L totals).
#[tokio::test]
async fn pnl_drilldown_excludes_closing_and_ties_to_profit_loss_totals() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let _jan = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let equity = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Retained Earnings", "account_type": "equity" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    // Pre-range Jan activity: $100 rev, $20 exp.
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some("Jan sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": rev, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-12",
        Some("Jan supplies"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 2_000 },
            { "account_id": cash, "side": "credit", "amount": 2_000 },
        ]),
    )
    .await;

    // In-range Feb activity: $250 rev, $75 exp.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        Some("Feb sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 25_000 },
            { "account_id": rev, "side": "credit", "amount": 25_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-14",
        Some("Feb supplies"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 7_500 },
            { "account_id": cash, "side": "credit", "amount": 7_500 },
        ]),
    )
    .await;

    // Closing entry on Feb 28 zeroing out cumulative P&L into Retained Earnings.
    let closing_id = insert_posted_workflow_entry(
        &app,
        c,
        feb,
        NaiveDate::from_ymd_opt(2026, 2, 28).unwrap(),
        "closing",
        "Close revenue and expenses",
        None,
        &[
            (rev, "debit", 35_000),
            (exp, "credit", 9_500),
            (equity, "credit", 25_500),
        ],
    )
    .await;

    // P&L drill-down for Revenue and Expense in Feb:
    let rev_pnl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": rev,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "exclude_closing": true,
            }),
        )
        .await,
    );
    let exp_pnl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": exp,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "exclude_closing": true,
            }),
        )
        .await,
    );

    assert_eq!(rev_pnl["exclude_closing"], true);
    assert_eq!(rev_pnl["opening_balance"], 0);
    assert_eq!(rev_pnl["closing_balance"], 25_000);
    assert_eq!(rev_pnl["line_count"], 1);
    assert!(
        !rev_pnl["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["journal_entry_id"] == closing_id.to_string())
    );

    assert_eq!(exp_pnl["opening_balance"], 0);
    assert_eq!(exp_pnl["closing_balance"], 7_500);
    assert_eq!(exp_pnl["line_count"], 1);

    // Compare directly against `ledger::profit_loss_totals` computed from store rows!
    let pl_totals = {
        let mut tx = app.store.begin(c).await.unwrap();
        let accts: Vec<TrialBalanceAccount> = accounts::list(&mut tx, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|a| TrialBalanceAccount {
                id: a.id,
                number: a.number,
                name: a.name,
                account_type: a.account_type,
                normal_balance: a.normal_balance,
                active: a.active,
            })
            .collect();
        let posted = reports::posted_lines_as_of(&mut tx, NaiveDate::from_ymd_opt(2026, 2, 28).unwrap(), None)
            .await
            .unwrap();
        ledger::profit_loss_totals(
            &posted,
            &accts,
            NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 2, 28).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(Cents(rev_pnl["closing_balance"].as_i64().unwrap()), pl_totals.revenue);
    assert_eq!(Cents(exp_pnl["closing_balance"].as_i64().unwrap()), pl_totals.expenses);
    assert_eq!(
        Cents(rev_pnl["closing_balance"].as_i64().unwrap() - exp_pnl["closing_balance"].as_i64().unwrap()),
        pl_totals.net_income
    );

    // Without exclude_closing, Revenue GL includes opening + closing and ties to TB (0).
    let rev_std = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": rev, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(rev_std["opening_balance"], 10_000);
    assert_eq!(rev_std["closing_balance"], 0);
    assert_eq!(rev_std["line_count"], 2);
}

/// Ported from Rails `spec/requests/api/v1/books/agent_ledger_detail_spec.rb`:
/// All-accounts `report.general_ledger` returns flat lines with account metadata
/// and entry contact, refuses with `report_too_large` over the line cap, and
/// rejects backwards date ranges.
#[tokio::test]
async fn all_accounts_gl_returns_flat_lines_with_contact_and_enforces_cap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let sales = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    let contact_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "GL Customer", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let jan_id = post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some("January sale"),
        Some(contact_id),
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": sales, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    let feb_id = post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        Some("February sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 25_050 },
            { "account_id": sales, "side": "credit", "amount": 25_050 },
        ]),
    )
    .await;
    // Out-of-range March entry + unposted draft in Feb: both excluded.
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-05",
        Some("March sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 100 },
            { "account_id": sales, "side": "credit", "amount": 100 },
        ]),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-10",
                "memo": "Draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 500 },
                    { "account_id": sales, "side": "credit", "amount": 500 },
                ]
            }),
        )
        .await,
    );

    let all_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "from": "2026-01-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(all_gl["basis"], "accrual");
    assert_eq!(all_gl["line_count"], 4);
    assert_eq!(all_gl["max_lines"], 200_000);

    let lines = all_gl["lines"].as_array().unwrap();
    assert_eq!(lines[0]["journal_entry_id"], jan_id.to_string());
    assert_eq!(lines[0]["entry_date"], "2026-01-05");
    assert_eq!(lines[0]["account_number"], "1010");
    assert_eq!(lines[0]["account_name"], "Cash");
    assert_eq!(lines[0]["account_type"], "asset");
    assert_eq!(lines[0]["memo"], "January sale");
    assert_eq!(lines[0]["contact_id"], contact_id.to_string());
    assert_eq!(lines[0]["debit"], 10_000);
    assert_eq!(lines[0]["credit"], 0);

    assert_eq!(lines[3]["journal_entry_id"], feb_id.to_string());
    assert_eq!(lines[3]["account_number"], "4010");
    assert_eq!(lines[3]["account_type"], "revenue");
    assert_eq!(lines[3]["contact_id"], Value::Null);
    assert_eq!(lines[3]["credit"], 25_050);

    // Total debits equal total credits across the flat ledger.
    let net: i64 = lines
        .iter()
        .map(|l| l["debit"].as_i64().unwrap() - l["credit"].as_i64().unwrap())
        .sum();
    assert_eq!(net, 0);

    // Refuses with `report_too_large` rather than returning a partial ledger.
    let err = app
        .run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "from": "2026-01-01", "to": "2026-02-28", "max_lines": 3 }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "report_too_large");

    // Backwards period and invalid max_lines rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.general_ledger",
                json!({ "from": "2026-02-01", "to": "2026-01-01" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "report.general_ledger", json!({ "max_lines": 0 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "report.general_ledger", json!({ "max_lines": 200_001 }))
                .await
        ),
        "invalid_input"
    );
}

/// `report.account_activity`:
/// - Defaults to January 1 of `cx.now`'s year through today
/// - Truncates memos safely at 80 Unicode chars
/// - Never truncates silently: returns `truncated: true` + `next_cursor` and
///   paginates cleanly across same-date and multi-date lines without duplicates or skips.
#[tokio::test]
async fn account_activity_defaults_truncation_flag_cursor_pagination_and_memo_cap() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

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
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue" }),
    )
    .await;

    // Prior-year entry (2025-12-20): must be excluded when `from` defaults to 2026-01-01.
    post_entry(
        &app,
        &owner,
        c,
        "2025-12-20",
        Some("Prior year"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 99_000 },
            { "account_id": rev, "side": "credit", "amount": 99_000 },
        ]),
    )
    .await;

    // Five in-year entries (including two on the exact same date 2026-01-10 to test tie-breaking).
    let long_memo = "é".repeat(95);
    let e1 = post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some(&long_memo),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 1_000 },
            { "account_id": rev, "side": "credit", "amount": 1_000 },
        ]),
    )
    .await;
    let e2 = post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        Some("Second"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 2_000 },
            { "account_id": rev, "side": "credit", "amount": 2_000 },
        ]),
    )
    .await;
    let e3 = post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        Some("Third same day"),
        None,
        json!([
            { "account_id": rev, "side": "debit", "amount": 500 },
            { "account_id": cash, "side": "credit", "amount": 500 },
        ]),
    )
    .await;
    let e4 = post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        Some("Fourth"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 4_000 },
            { "account_id": rev, "side": "credit", "amount": 4_000 },
        ]),
    )
    .await;
    let e5 = post_entry(
        &app,
        &owner,
        c,
        "2026-02-01",
        Some("Fifth"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 5_000 },
            { "account_id": rev, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    // Future entry after `cx.now` (2026-02-15): excluded by default `to`.
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-01",
        Some("Future"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 7_000 },
            { "account_id": rev, "side": "credit", "amount": 7_000 },
        ]),
    )
    .await;

    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 10, 0, 0).unwrap());

    // Default range (Jan 1 of cx.now's year .. today): all 5 lines, not truncated.
    let full = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_number": "1010" }),
        )
        .await,
    );
    assert_eq!(full["from"], "2026-01-01");
    assert_eq!(full["to"], "2026-02-15");
    assert_eq!(full["line_count"], 5);
    assert_eq!(full["net_change"], 11_500);
    assert_eq!(full["range_net_change"], 11_500);
    assert_eq!(full["truncated"], false);
    assert_eq!(full["next_cursor"], Value::Null);
    let first_memo = full["lines"][0]["memo"].as_str().unwrap();
    assert_eq!(first_memo.chars().count(), 80);
    assert!(first_memo.ends_with("..."));

    // Paginate with limit = 2 across 3 pages: truncated=true on pages 1 & 2, false on page 3.
    // Every page reports its own page `net_change` AND the whole-range `range_net_change`.
    let p1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_id": cash, "limit": 2 }),
        )
        .await,
    );
    assert_eq!(p1["line_count"], 2);
    assert_eq!(p1["net_change"], 3_000);
    assert_eq!(p1["range_net_change"], 11_500);
    assert_eq!(p1["truncated"], true);
    let cursor1 = p1["next_cursor"].as_str().unwrap().to_owned();

    let p2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_id": cash, "limit": 2, "cursor": cursor1 }),
        )
        .await,
    );
    assert_eq!(p2["line_count"], 2);
    assert_eq!(p2["net_change"], 3_500);
    assert_eq!(p2["range_net_change"], 11_500);
    assert_eq!(p2["truncated"], true);
    let cursor2 = p2["next_cursor"].as_str().unwrap().to_owned();

    let p3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_id": cash, "limit": 2, "cursor": cursor2 }),
        )
        .await,
    );
    assert_eq!(p3["line_count"], 1);
    assert_eq!(p3["net_change"], 5_000);
    assert_eq!(p3["range_net_change"], 11_500);
    assert_eq!(p3["truncated"], false);
    assert_eq!(p3["next_cursor"], Value::Null);

    // Cursor past the final line returns an empty page whose range_net_change still reflects from..to.
    let last_line = &p3["lines"][0];
    let end_cursor = format!(
        "{}:{}",
        last_line["entry_date"].as_str().unwrap(),
        last_line["id"].as_str().unwrap()
    );
    let p_empty = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_id": cash, "limit": 2, "cursor": end_cursor }),
        )
        .await,
    );
    assert_eq!(p_empty["line_count"], 0);
    assert_eq!(p_empty["net_change"], 0);
    assert_eq!(p_empty["range_net_change"], 11_500);
    assert_eq!(p_empty["truncated"], false);
    assert_eq!(p_empty["next_cursor"], Value::Null);

    let collected_entries: Vec<String> = [&p1, &p2, &p3]
        .into_iter()
        .flat_map(|p| p["lines"].as_array().unwrap().iter())
        .map(|l| l["journal_entry_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        collected_entries,
        vec![
            e1.to_string(),
            e2.to_string(),
            e3.to_string(),
            e4.to_string(),
            e5.to_string()
        ]
    );
    let total_net: i64 = [&p1, &p2, &p3]
        .into_iter()
        .map(|p| p["net_change"].as_i64().unwrap())
        .sum();
    assert_eq!(total_net, full["net_change"].as_i64().unwrap());

    // Credit-normal account net_change matches GL closing - opening.
    let rev_act = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({ "account_number": "4010" }),
        )
        .await,
    );
    let rev_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({ "account_id": rev, "from": "2026-01-01", "to": "2026-02-15" }),
        )
        .await,
    );
    assert_eq!(
        rev_act["net_change"].as_i64().unwrap(),
        rev_gl["closing_balance"].as_i64().unwrap() - rev_gl["opening_balance"].as_i64().unwrap()
    );
    assert_eq!(
        rev_act["range_net_change"].as_i64().unwrap(),
        rev_gl["closing_balance"].as_i64().unwrap() - rev_gl["opening_balance"].as_i64().unwrap()
    );

    // Input validation: missing account, both account_id & account_number, bad cursor, bad limit.
    assert_eq!(
        code(app.run(&owner, c, "report.account_activity", empty()).await),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.account_activity",
                json!({ "account_id": cash, "account_number": "1010" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.account_activity",
                json!({ "account_id": cash, "cursor": "garbage" }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.account_activity",
                json!({ "account_id": cash, "limit": 0 }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.account_activity",
                json!({ "account_id": cash, "limit": 501 }),
            )
            .await
        ),
        "invalid_input"
    );
}

/// Segment filtering in `report.general_ledger` (single & all accounts) and
/// `report.account_activity`: no double-counting on multi-segment lines,
/// opening + in-range lines both honor the filter, and GL ties to TB & BS.
#[tokio::test]
async fn segment_filtering_works_without_double_counting_and_ties_to_tb_and_bs() {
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

    let prop_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Property", "code": "property", "position": 0 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dept_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "department", "position": 1 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let oak = TestApp::ok(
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
        .to_owned();
    let elm = TestApp::ok(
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
        .to_owned();
    let ops = TestApp::ok(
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
        .to_owned();

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;

    // Jan entry tagged with Oak + Ops (two segment types: verify zero double-counting).
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        Some("Oak Jan"),
        None,
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 50_000,
                "segments": [
                    { "segment_type_id": prop_type, "segment_id": oak },
                    { "segment_type_id": dept_type, "segment_id": ops },
                ]
            },
            {
                "account_id": rev, "side": "credit", "amount": 50_000,
                "segments": [
                    { "segment_type_id": prop_type, "segment_id": oak },
                    { "segment_type_id": dept_type, "segment_id": ops },
                ]
            },
        ]),
    )
    .await;
    // Feb entry tagged with Oak.
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        Some("Oak Feb"),
        None,
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 25_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": rev, "side": "credit", "amount": 25_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
        ]),
    )
    .await;
    // Feb entry tagged with Elm (must be excluded when filtering to Oak).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-08",
        Some("Elm Feb"),
        None,
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 90_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": elm }]
            },
            {
                "account_id": rev, "side": "credit", "amount": 90_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": elm }]
            },
        ]),
    )
    .await;

    let gl_oak = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.general_ledger",
            json!({
                "account_id": cash,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "segment_id": oak,
            }),
        )
        .await,
    );
    assert_eq!(gl_oak["opening_balance"], 50_000);
    assert_eq!(gl_oak["line_count"], 1);
    assert_eq!(gl_oak["closing_balance"], 75_000);

    let tb_oak = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "as_of": "2026-02-28", "segment_id": oak }),
        )
        .await,
    );
    let bs_oak = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.balance_sheet",
            json!({ "as_of": "2026-02-28", "segment_id": oak }),
        )
        .await,
    );
    assert_eq!(
        gl_oak["closing_balance"],
        find_tb_row(&tb_oak, "1010").unwrap()["balance"]
    );
    assert_eq!(
        gl_oak["closing_balance"],
        find_bs_row(&bs_oak, "assets", "1010").unwrap()["balance"]
    );

    // Account activity with segment_type_id = Property includes Oak + Elm without double-counting.
    let act_prop = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.account_activity",
            json!({
                "account_id": cash,
                "from": "2026-01-01",
                "to": "2026-02-28",
                "segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert_eq!(act_prop["line_count"], 3);
    assert_eq!(act_prop["net_change"], 165_000);
    assert_eq!(act_prop["range_net_change"], 165_000);

    // Mismatched segment_type_id + segment_id refused with segment_wrong_type.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.general_ledger",
                json!({ "account_id": cash, "segment_type_id": dept_type, "segment_id": oak }),
            )
            .await
        ),
        "segment_wrong_type"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.account_activity",
                json!({ "account_id": cash, "segment_type_id": dept_type, "segment_id": oak }),
            )
            .await
        ),
        "segment_wrong_type"
    );
}

/// Company isolation, basis refusal, permissions, paused agents, REST, MCP, and
/// zero emitted events for both `report.general_ledger` and `report.account_activity`.
#[tokio::test]
async fn isolation_basis_permissions_rest_mcp_and_zero_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner_a = app.person("Owner A").await;
    let owner_b = app.person("Owner B").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;

    let co_a = app.company(&owner_a).await;
    let co_b = app.company(&owner_b).await;
    app.open_books(&owner_a, co_a, "2000-01-01").await;
    app.open_books(&owner_b, co_b, "2000-01-01").await;
    app.grant(co_a, &viewer, Role::Viewer).await;

    let (read_agent, read_key) = app.agent(co_a, &owner_a, &[Permission::Read]).await;
    let (prepare_agent, _) = app.agent(co_a, &owner_a, &[Permission::Prepare]).await;

    let cash_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let rev_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;
    let cash_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let rev_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;

    post_entry(
        &app,
        &owner_a,
        co_a,
        "2026-01-10",
        Some("Company A"),
        None,
        json!([
            { "account_id": cash_a, "side": "debit", "amount": 12_300 },
            { "account_id": rev_a, "side": "credit", "amount": 12_300 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner_b,
        co_b,
        "2026-01-10",
        Some("Company B"),
        None,
        json!([
            { "account_id": cash_b, "side": "debit", "amount": 999_900 },
            { "account_id": rev_b, "side": "credit", "amount": 999_900 },
        ]),
    )
    .await;

    // Cross-company account_id returns not_found (RLS).
    assert_eq!(
        code(
            app.run(
                &owner_a,
                co_a,
                "report.general_ledger",
                json!({ "account_id": cash_b, "from": "2026-01-01", "to": "2026-01-31" }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner_a,
                co_a,
                "report.account_activity",
                json!({ "account_id": cash_b, "from": "2026-01-01", "to": "2026-01-31" }),
            )
            .await
        ),
        "not_found"
    );

    // Company A all-accounts GL and account_activity never see Company B's 999_900 lines.
    let all_a = TestApp::ok(
        app.run(
            &owner_a,
            co_a,
            "report.general_ledger",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(all_a["line_count"], 2);
    assert_eq!(all_a["lines"][0]["debit"], 12_300);

    // Cash basis refusal (explicit + via default_basis) and accrual override.
    let cash_err = app
        .run(
            &owner_a,
            co_a,
            "report.general_ledger",
            json!({ "account_id": cash_a, "from": "2026-01-01", "to": "2026-01-31", "basis": "cash" }),
        )
        .await
        .unwrap_err();
    assert_eq!(cash_err.code(), "cash_basis_not_yet_supported");
    assert!(cash_err.to_string().contains("#39"));

    TestApp::ok(
        app.run(&owner_a, co_a, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner_a,
                co_a,
                "report.general_ledger",
                json!({ "from": "2026-01-01", "to": "2026-01-31" }),
            )
            .await
        ),
        "cash_basis_not_yet_supported"
    );
    let override_ok = TestApp::ok(
        app.run(
            &owner_a,
            co_a,
            "report.general_ledger",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "accrual" }),
        )
        .await,
    );
    assert_eq!(override_ok["basis"], "accrual");
    TestApp::ok(
        app.run(&owner_a, co_a, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );

    // Pause agents: agent reads are refused with `agents_paused`, while people still succeed.
    TestApp::ok(app.run(&owner_a, co_a, "agents.pause", empty()).await);

    let gl_input = json!({ "account_id": cash_a, "from": "2026-01-01", "to": "2026-01-31" });
    let act_input = json!({ "account_number": "1010", "from": "2026-01-01", "to": "2026-01-31" });
    for (cmd, input) in [
        ("report.general_ledger", &gl_input),
        ("report.account_activity", &act_input),
    ] {
        assert_eq!(
            code(app.run(&read_agent, co_a, cmd, input.clone()).await),
            "agents_paused"
        );
        for actor in [&owner_a, &viewer] {
            TestApp::ok(app.run(actor, co_a, cmd, input.clone()).await);
        }
    }
    TestApp::ok(app.run(&owner_a, co_a, "agents.resume", empty()).await);

    let events_before = TestApp::ok(app.run(&owner_a, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    for (cmd, input) in [
        ("report.general_ledger", &gl_input),
        ("report.account_activity", &act_input),
    ] {
        for actor in [&owner_a, &viewer, &read_agent] {
            TestApp::ok(app.run(actor, co_a, cmd, input.clone()).await);
        }
        assert_eq!(code(app.run(&stranger, co_a, cmd, input.clone()).await), "not_found");
        assert_eq!(
            code(app.run(&prepare_agent, co_a, cmd, input.clone()).await),
            "forbidden"
        );
        assert_eq!(code(app.run(&read_agent, co_b, cmd, input.clone()).await), "forbidden");
    }

    // REST routes work.
    for (cmd, input, key, expected) in [
        ("report.general_ledger", &gl_input, "closing_balance", json!(12_300)),
        ("report.account_activity", &act_input, "net_change", json!(12_300)),
    ] {
        let req = Request::post(format!("/api/companies/{co_a}/commands/{cmd}"))
            .header("authorization", format!("Bearer {read_key}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "input": input }).to_string()))
            .unwrap();
        let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body[key], expected);
    }

    // MCP exposes both tools as readOnlyHint=true and tools/call executes them.
    let listed = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    for tool_name in ["report_general_ledger", "report_account_activity"] {
        let tool = tools
            .iter()
            .find(|t| t["name"] == tool_name)
            .unwrap_or_else(|| panic!("{tool_name} missing from MCP tools/list"));
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
    }

    let gl_call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "report_general_ledger", "arguments": gl_input }
        }),
    )
    .await;
    assert_eq!(gl_call["result"]["structuredContent"]["closing_balance"], 12_300);

    let act_call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "report_account_activity", "arguments": act_input }
        }),
    )
    .await;
    assert_eq!(act_call["result"]["structuredContent"]["net_change"], 12_300);
    assert_eq!(act_call["result"]["structuredContent"]["range_net_change"], 12_300);
    assert_eq!(act_call["result"]["structuredContent"]["truncated"], false);

    // Zero events emitted by read commands.
    let events_after = TestApp::ok(app.run(&owner_a, co_a, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
}

/// Inactive accounts with historical activity remain drillable in both
/// `report.general_ledger` and `report.account_activity`, default dates use
/// `cx.now`, and `journal.set_contact` is reflected in all-accounts GL.
#[tokio::test]
async fn inactive_account_history_default_dates_and_set_contact() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let petty = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Petty Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;

    let e1 = post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        Some("Fund petty cash"),
        None,
        json!([
            { "account_id": petty, "side": "debit", "amount": 10_000 },
            { "account_id": cash, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        Some("Sweep petty cash"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": petty, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": petty })).await);

    // Assign contact after posting via journal.set_contact.
    let contact_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "GL Vendor", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.set_contact",
            json!({ "id": e1, "contact_id": contact_id }),
        )
        .await,
    );

    // Default `from` / `to` for general_ledger uses first of cx.now's month through cx.now.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 15, 14, 0, 0).unwrap());
    let petty_gl = TestApp::ok(
        app.run(&owner, c, "report.general_ledger", json!({ "account_id": petty }))
            .await,
    );
    assert_eq!(petty_gl["from"], "2026-01-01");
    assert_eq!(petty_gl["to"], "2026-01-15");
    assert_eq!(petty_gl["account"]["active"], false);
    assert_eq!(petty_gl["closing_balance"], 10_000);

    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-15" }))
            .await,
    );
    assert_eq!(
        petty_gl["closing_balance"],
        find_tb_row(&tb, "1020").unwrap()["balance"]
    );

    // All-accounts GL reflects the updated contact_id from journal.set_contact.
    let all_gl = TestApp::ok(app.run(&owner, c, "report.general_ledger", empty()).await);
    assert_eq!(all_gl["from"], "2026-01-01");
    assert_eq!(all_gl["to"], "2026-01-15");
    assert_eq!(all_gl["line_count"], 2);
    assert_eq!(all_gl["lines"][0]["contact_id"], contact_id.to_string());
    assert_eq!(all_gl["lines"][1]["contact_id"], contact_id.to_string());
}

/// End-to-end drill-down consistency across `report.trial_balance`,
/// `report.balance_sheet`, `report.general_ledger`, and paginated
/// `report.account_activity` (`range_net_change` + page `net_change` sums)
/// for one company combining segments (including multi-segment lines),
/// same-date & cross-period reversals, a real closing entry, drafts, and
/// pre/post-range activity.
#[tokio::test]
async fn drilldown_consistency_with_segments_reversals_and_closing_entry() {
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

    let _jan = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;
    let _mar = create_period(&app, &owner, c, "Mar 2026", "2026-03-01", "2026-03-31").await;

    let prop_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Property", "code": "property", "position": 0 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dept_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "department", "position": 1 }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let oak = TestApp::ok(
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
        .to_owned();
    let elm = TestApp::ok(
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
        .to_owned();
    let ops = TestApp::ok(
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
        .to_owned();

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let equity = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Retained Earnings", "account_type": "equity", "sub_type": "retained_earnings" }),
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

    let oak_ops = json!([
        { "segment_type_id": prop_type, "segment_id": oak },
        { "segment_type_id": dept_type, "segment_id": ops },
    ]);
    let oak_only = json!([{ "segment_type_id": prop_type, "segment_id": oak }]);
    let elm_only = json!([{ "segment_type_id": prop_type, "segment_id": elm }]);

    // ── Pre-range (January): establishes non-zero opening balances ───────────
    // 1. Jan 5: Oak + Ops revenue ($1,000)
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        Some("Jan Oak sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 100_000, "segments": oak_ops },
            { "account_id": rev, "side": "credit", "amount": 100_000, "segments": oak_ops },
        ]),
    )
    .await;
    // 2. Jan 12: Oak + Ops expense on credit ($250), later void-reversed in Feb!
    let jan_to_void = post_entry(
        &app,
        &owner,
        c,
        "2026-01-12",
        Some("Jan duplicate rent bill"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 25_000, "segments": oak_ops },
            { "account_id": ap, "side": "credit", "amount": 25_000, "segments": oak_ops },
        ]),
    )
    .await;
    // 3. Jan 20: Elm expense paid in cash ($150)
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        Some("Jan Elm rent"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 15_000, "segments": elm_only },
            { "account_id": cash, "side": "credit", "amount": 15_000, "segments": elm_only },
        ]),
    )
    .await;

    // ── In-range (February): enough lines per account to span multiple pages ─
    // 4. Feb 2: Void-reverse the Jan 12 Oak+Ops bill (cross-period reversal preserves segments)
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({
                "id": jan_to_void,
                "void_date": "2026-02-02",
                "period_id": feb,
            }),
        )
        .await,
    );

    // 5. Feb 5: Oak + Ops revenue ($600)
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-05",
        Some("Feb Oak sale 1"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 60_000, "segments": oak_ops },
            { "account_id": rev, "side": "credit", "amount": 60_000, "segments": oak_ops },
        ]),
    )
    .await;

    // 6. Feb 8: Oak sale ($300) reversed on the same date via journal.reverse
    let feb_to_reverse = post_entry(
        &app,
        &owner,
        c,
        "2026-02-08",
        Some("Feb erroneous Oak sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 30_000, "segments": oak_only },
            { "account_id": rev, "side": "credit", "amount": 30_000, "segments": oak_only },
        ]),
    )
    .await;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": feb_to_reverse }))
            .await,
    );

    // 7. Feb 12: Oak expense paid in cash ($120)
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-12",
        Some("Feb Oak rent"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 12_000, "segments": oak_only },
            { "account_id": cash, "side": "credit", "amount": 12_000, "segments": oak_only },
        ]),
    )
    .await;

    // 8. Feb 15: Elm revenue ($400)
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-15",
        Some("Feb Elm sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 40_000, "segments": elm_only },
            { "account_id": rev, "side": "credit", "amount": 40_000, "segments": elm_only },
        ]),
    )
    .await;

    // 9. Feb 18: Unsegmented AP accrual ($80) and unsegmented Cash deposit ($50)
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-18",
        Some("Feb general overhead"),
        None,
        json!([
            { "account_id": exp, "side": "debit", "amount": 8_000 },
            { "account_id": ap, "side": "credit", "amount": 8_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-20",
        Some("Feb unsegmented sale"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 5_000 },
            { "account_id": rev, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;

    // 10. Feb 28: Real closing entry via proposal.create + proposal.approve
    //     Closes cumulative Revenue ($205,000) and Expense ($35,000) into Retained Earnings (+$170,000).
    let (agent, _) = app.agent(c, &owner, &[Permission::Prepare, Permission::Read]).await;
    let proposal = TestApp::ok(
        app.run(
            &agent,
            c,
            "proposal.create",
            json!({
                "kind": "closing_entry",
                "title": "Close Feb 2026 books",
                "rationale": "Close revenue and expense balances into retained earnings as of 2026-02-28.",
                "payload": {
                    "close_date": "2026-02-28",
                    "entry_date": "2026-02-28",
                    "memo": "Feb 2026 closing entry",
                    "splits": [
                        { "account_id": equity, "percent": "100" }
                    ]
                }
            }),
        )
        .await,
    );
    let proposal_id = proposal["proposal"]["id"].as_str().unwrap();
    TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );

    // 11. Draft in Feb (must be ignored by every report) and post-range March entry (must be ignored).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-25",
                "memo": "Unposted draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 99_900, "segments": oak_only },
                    { "account_id": rev, "side": "credit", "amount": 99_900, "segments": oak_only },
                ]
            }),
        )
        .await,
    );
    post_entry(
        &app,
        &owner,
        c,
        "2026-03-05",
        Some("March activity"),
        None,
        json!([
            { "account_id": cash, "side": "debit", "amount": 77_700, "segments": oak_only },
            { "account_id": rev, "side": "credit", "amount": 77_700, "segments": oak_only },
        ]),
    )
    .await;

    let accounts = [
        (cash, "1010", Some("assets")),
        (ap, "2010", Some("liabilities")),
        (equity, "3010", Some("equity")),
        (rev, "4010", None),
        (exp, "5010", None),
    ];

    let filters: [(&str, Option<&str>, Option<&str>); 4] = [
        ("unfiltered", None, None),
        ("segment_id=oak", None, Some(oak.as_str())),
        ("segment_type_id=property", Some(prop_type.as_str()), None),
        (
            "segment_type_id=property+segment_id=oak",
            Some(prop_type.as_str()),
            Some(oak.as_str()),
        ),
    ];

    let mut saw_paginated_account = false;

    for (label, seg_type_opt, seg_id_opt) in filters {
        let mut as_of_input = json!({ "as_of": "2026-02-28" });
        if let Some(st) = seg_type_opt {
            as_of_input["segment_type_id"] = json!(st);
        }
        if let Some(sid) = seg_id_opt {
            as_of_input["segment_id"] = json!(sid);
        }

        let tb = TestApp::ok(app.run(&owner, c, "report.trial_balance", as_of_input.clone()).await);
        let bs = TestApp::ok(app.run(&owner, c, "report.balance_sheet", as_of_input).await);
        assert_eq!(tb["in_balance"], true, "trial balance out of balance for {label}");
        assert_eq!(bs["in_balance"], true, "balance sheet out of balance for {label}");

        for (acct_id, acct_num, bs_section) in accounts {
            let mut gl_input = json!({
                "account_id": acct_id,
                "from": "2026-02-01",
                "to": "2026-02-28",
            });
            if let Some(st) = seg_type_opt {
                gl_input["segment_type_id"] = json!(st);
            }
            if let Some(sid) = seg_id_opt {
                gl_input["segment_id"] = json!(sid);
            }
            let gl = TestApp::ok(app.run(&owner, c, "report.general_ledger", gl_input).await);
            let opening = gl["opening_balance"].as_i64().unwrap();
            let closing = gl["closing_balance"].as_i64().unwrap();

            // 1) Trial balance row equals GL closing balance.
            let tb_balance = find_tb_row(&tb, acct_num)
                .map(|r| r["balance"].as_i64().unwrap())
                .unwrap_or(0);
            assert_eq!(tb_balance, closing, "TB != GL closing for account {acct_num} ({label})");

            // 2) Balance sheet row (for standard-normal B/S accounts) equals GL closing balance.
            if let Some(section) = bs_section {
                let bs_balance = find_bs_row(&bs, section, acct_num)
                    .map(|r| r["balance"].as_i64().unwrap())
                    .unwrap_or(0);
                assert_eq!(bs_balance, closing, "BS != GL closing for account {acct_num} ({label})");
            }

            // 3) Paginated report.account_activity (limit=2):
            //    - Every page's `range_net_change` equals `closing - opening`.
            //    - Sum of page `net_change` across all pages equals `range_net_change`.
            //    - `opening + range_net_change == opening + sum(page.net_change) == closing == tb_balance`.
            //    - Collected line IDs match `gl.lines` IDs in exact order.
            let mut cursor: Option<String> = None;
            let mut page_count = 0usize;
            let mut sum_page_net_change = 0i64;
            let mut seen_line_ids: Vec<String> = Vec::new();
            let mut observed_range_net: Option<i64> = None;

            loop {
                let mut act_input = json!({
                    "account_id": acct_id,
                    "from": "2026-02-01",
                    "to": "2026-02-28",
                    "limit": 2,
                });
                if let Some(st) = seg_type_opt {
                    act_input["segment_type_id"] = json!(st);
                }
                if let Some(sid) = seg_id_opt {
                    act_input["segment_id"] = json!(sid);
                }
                if let Some(ref cur) = cursor {
                    act_input["cursor"] = json!(cur);
                }

                let page = TestApp::ok(app.run(&owner, c, "report.account_activity", act_input).await);
                page_count += 1;

                let page_range_net = page["range_net_change"].as_i64().unwrap();
                assert_eq!(
                    page_range_net,
                    closing - opening,
                    "page {page_count} range_net_change != GL closing - opening for {acct_num} ({label})"
                );
                if let Some(prev) = observed_range_net {
                    assert_eq!(
                        page_range_net, prev,
                        "range_net_change drifted across pages for {acct_num} ({label})"
                    );
                } else {
                    observed_range_net = Some(page_range_net);
                }

                sum_page_net_change += page["net_change"].as_i64().unwrap();
                for line in page["lines"].as_array().unwrap() {
                    seen_line_ids.push(line["id"].as_str().unwrap().to_owned());
                }

                if page["truncated"].as_bool().unwrap() {
                    cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
                } else {
                    assert_eq!(page["next_cursor"], Value::Null);
                    break;
                }
            }

            if page_count > 1 {
                saw_paginated_account = true;
            }

            let range_net = observed_range_net.unwrap();
            assert_eq!(
                sum_page_net_change, range_net,
                "sum(page.net_change) != range_net_change for {acct_num} ({label})"
            );
            assert_eq!(
                opening + range_net,
                tb_balance,
                "opening + range_net_change != TB balance for {acct_num} ({label})"
            );
            assert_eq!(
                opening + sum_page_net_change,
                tb_balance,
                "opening + sum(page.net_change) != TB balance for {acct_num} ({label})"
            );

            let gl_line_ids: Vec<String> = gl["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["id"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(
                seen_line_ids, gl_line_ids,
                "activity line IDs != GL line IDs for {acct_num} ({label})"
            );
        }
    }

    assert!(
        saw_paginated_account,
        "expected at least one account/filter combination to span multiple pages"
    );

    // Spot-check unfiltered closing-entry effect: Revenue & Expense closed to 0 into Retained Earnings (+170_000).
    let tb_all = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    assert_eq!(find_tb_row(&tb_all, "4010").unwrap()["balance"], 0);
    assert_eq!(find_tb_row(&tb_all, "5010").unwrap()["balance"], 0);
    assert_eq!(find_tb_row(&tb_all, "3010").unwrap()["balance"], 170_000);
}
