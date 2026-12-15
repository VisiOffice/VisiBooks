mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{NaiveDate, TimeZone, Utc};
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

/// Inserts and posts a workflow entry (`closing` or `reversing`) through
/// company-scoped SQL so all Postgres balance/immutability triggers and RLS run.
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

fn find_row<'a>(report: &'a Value, account_number: &str) -> Option<&'a Value> {
    report["accounts"]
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

/// Ported from Rails `spec/services/books/reports/date_boundary_spec.rb`, plus
/// default `as_of` from `cx.now` and draft exclusion.
#[tokio::test]
async fn date_boundary_default_as_of_and_draft_exclusion() {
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
    let equity = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;

    // Entry on boundary date (2026-01-31).
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-31",
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": equity, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;

    // Entry one day after boundary (2026-02-01).
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-01",
        json!([
            { "account_id": cash, "side": "debit", "amount": 99_900 },
            { "account_id": equity, "side": "credit", "amount": 99_900 },
        ]),
    )
    .await;

    // Draft entry on 2026-01-15: must never appear in trial balance.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-01-15",
                "memo": "Unposted draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 55_500 },
                    { "account_id": equity, "side": "credit", "amount": 55_500 },
                ]
            }),
        )
        .await,
    );

    // Before any posted entry: empty and balanced.
    let before = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-30" }))
            .await,
    );
    assert_eq!(before["as_of"], "2026-01-30");
    assert_eq!(before["basis"], "accrual");
    assert_eq!(before["total_debits"], 0);
    assert_eq!(before["total_credits"], 0);
    assert_eq!(before["difference"], 0);
    assert_eq!(before["in_balance"], true);
    assert_eq!(before["accounts"].as_array().unwrap().len(), 0);

    // On boundary: includes Jan 31, excludes Feb 1 and draft.
    let on_boundary = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(on_boundary["total_debits"], 10_000);
    assert_eq!(on_boundary["total_credits"], 10_000);
    assert_eq!(on_boundary["difference"], 0);
    assert_eq!(on_boundary["in_balance"], true);
    assert_eq!(find_row(&on_boundary, "1010").unwrap()["balance"], 10_000);
    assert_eq!(find_row(&on_boundary, "3010").unwrap()["balance"], 10_000);

    // Omitting as_of defaults to cx.now's date.
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 1, 18, 30, 0).unwrap());
    let defaulted = TestApp::ok(app.run(&owner, c, "report.trial_balance", empty()).await);
    assert_eq!(defaulted["as_of"], "2026-02-01");
    assert_eq!(defaulted["total_debits"], 109_900);
    assert_eq!(defaulted["total_credits"], 109_900);
    assert_eq!(defaulted["in_balance"], true);
    assert_eq!(defaulted["meta"]["generated_at"], "2026-02-01T18:30:00Z");
    assert_eq!(defaulted["meta"]["schema_version"], 1);
    assert_eq!(
        defaulted["meta"]["params"],
        json!({ "as_of": "2026-02-01", "basis": "accrual" })
    );
    // Don't carry over: no null ledger_fingerprint in meta.
    assert!(defaulted["meta"].get("ledger_fingerprint").is_none());
}

/// Ported from Rails `spec/services/books/reports/owner_isolation_spec.rb`.
/// Deliberately identical account numbers and names across two companies.
#[tokio::test]
async fn owner_isolation_zero_cross_company_leakage() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner_a = app.person("Owner A").await;
    let owner_b = app.person("Owner B").await;
    let co_a = app.company(&owner_a).await;
    app.open_books(&owner_a, co_a, "2000-01-01").await;
    let co_b = app.company(&owner_b).await;
    app.open_books(&owner_b, co_b, "2000-01-01").await;

    let cash_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let eq_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let rev_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "5010", "name": "Expense", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    let cash_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let eq_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let rev_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp_b = create_account(
        &app,
        &owner_b,
        co_b,
        json!({ "number": "5010", "name": "Expense", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    let b_ids = [cash_b, eq_b, rev_b, exp_b];

    // Company A: fund 1000, earn 500, spend 200 -> total debits = credits = 1700.
    post_entry(
        &app,
        &owner_a,
        co_a,
        "2026-01-01",
        json!([
            { "account_id": cash_a, "side": "debit", "amount": 100_000 },
            { "account_id": eq_a, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner_a,
        co_a,
        "2026-01-10",
        json!([
            { "account_id": cash_a, "side": "debit", "amount": 50_000 },
            { "account_id": rev_a, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner_a,
        co_a,
        "2026-01-15",
        json!([
            { "account_id": exp_a, "side": "debit", "amount": 20_000 },
            { "account_id": cash_a, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;

    // Company B: very different amounts to catch any leakage.
    post_entry(
        &app,
        &owner_b,
        co_b,
        "2026-01-01",
        json!([
            { "account_id": cash_b, "side": "debit", "amount": 999_900 },
            { "account_id": eq_b, "side": "credit", "amount": 999_900 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner_b,
        co_b,
        "2026-01-05",
        json!([
            { "account_id": cash_b, "side": "debit", "amount": 777_700 },
            { "account_id": rev_b, "side": "credit", "amount": 777_700 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner_b,
        co_b,
        "2026-01-20",
        json!([
            { "account_id": exp_b, "side": "debit", "amount": 333_300 },
            { "account_id": cash_b, "side": "credit", "amount": 333_300 },
        ]),
    )
    .await;

    let report = TestApp::ok(
        app.run(&owner_a, co_a, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(report["in_balance"], true);
    assert_eq!(report["difference"], 0);
    assert_eq!(report["total_debits"], 170_000);
    assert_eq!(report["total_credits"], 170_000);

    let returned_ids: Vec<Uuid> = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Uuid::parse_str(r["account_id"].as_str().unwrap()).unwrap())
        .collect();
    for b_id in b_ids {
        assert!(!returned_ids.contains(&b_id), "leaked company B account {b_id}");
    }
    assert_eq!(returned_ids, vec![cash_a, eq_a, rev_a, exp_a]);
}

/// Ported from Rails `spec/services/books/reports/currency_guardrail_spec.rb`.
#[tokio::test]
async fn currency_guardrail_single_currency_consistency_and_row_shape() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    // Create out of number order to verify deterministic sort by account_number.
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Rent", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let eq = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    // Unused account should be omitted.
    let _unused = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Unused Liability", "account_type": "liability" }),
    )
    .await;

    post_entry(
        &app,
        &owner,
        c,
        "2026-01-05",
        json!([
            { "account_id": cash, "side": "debit", "amount": 1_000_000 },
            { "account_id": eq, "side": "credit", "amount": 1_000_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 300_000 },
            { "account_id": rev, "side": "credit", "amount": 300_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-15",
        json!([
            { "account_id": exp, "side": "debit", "amount": 100_000 },
            { "account_id": cash, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;

    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(tb["in_balance"], true);
    assert_eq!(tb["difference"], 0);
    assert_eq!(tb["total_debits"], 1_400_000);
    assert_eq!(tb["total_credits"], 1_400_000);

    let rows = tb["accounts"].as_array().unwrap();
    let numbers: Vec<&str> = rows.iter().map(|r| r["account_number"].as_str().unwrap()).collect();
    assert_eq!(numbers, vec!["1010", "3010", "4010", "5010"]);

    assert_eq!(
        rows[0],
        json!({
            "account_id": cash,
            "account_number": "1010",
            "account_name": "Cash",
            "account_type": "asset",
            "normal_balance": "debit",
            "active": true,
            "debit_total": 1_300_000,
            "credit_total": 100_000,
            "balance": 1_200_000,
        })
    );
    assert_eq!(rows[1]["balance"], 1_000_000);
    assert_eq!(rows[2]["balance"], 300_000);
    assert_eq!(rows[3]["balance"], 100_000);
}

/// Ported from Rails `spec/services/books/reports/closing_entry_spec.rb`.
#[tokio::test]
async fn closing_entries_are_included_and_zero_prior_year_pl_accounts() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let _py_period = create_period(&app, &owner, c, "Dec 2025", "2025-12-01", "2025-12-31").await;
    let jan_period = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
    )
    .await;
    let capital = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3240", "name": "Partner Capital", "account_type": "equity", "sub_type": "owners_equity" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Rent Income", "account_type": "revenue" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Repairs", "account_type": "expense" }),
    )
    .await;

    // Prior-year activity: $1,000 revenue, $400 expense -> NI $600.
    post_entry(
        &app,
        &owner,
        c,
        "2025-12-15",
        json!([
            { "account_id": cash, "side": "debit", "amount": 100_000 },
            { "account_id": revenue, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2025-12-20",
        json!([
            { "account_id": expense, "side": "debit", "amount": 40_000 },
            { "account_id": cash, "side": "credit", "amount": 40_000 },
        ]),
    )
    .await;

    // Year-end closing entry dated 2026-01-01: zeroes P&L accounts into Partner Capital.
    insert_posted_workflow_entry(
        &app,
        c,
        jan_period,
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        "closing",
        "Close 2025 income to Partner Capital",
        None,
        &[
            (revenue, "debit", 100_000),
            (expense, "credit", 40_000),
            (capital, "credit", 60_000),
        ],
    )
    .await;

    // New-year activity on 2026-01-10: $250 revenue.
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 25_000 },
            { "account_id": revenue, "side": "credit", "amount": 25_000 },
        ]),
    )
    .await;

    // Post-closing trial balance on 2026-01-05: prior-year P&L accounts zeroed into capital.
    let post_close = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-05" }))
            .await,
    );
    assert_eq!(post_close["in_balance"], true);
    assert_eq!(post_close["difference"], 0);
    assert_eq!(post_close["total_debits"], 240_000);
    assert_eq!(post_close["total_credits"], 240_000);

    let rev_row = find_row(&post_close, "4010").unwrap();
    assert_eq!(rev_row["debit_total"], 100_000);
    assert_eq!(rev_row["credit_total"], 100_000);
    assert_eq!(rev_row["balance"], 0);

    let exp_row = find_row(&post_close, "5010").unwrap();
    assert_eq!(exp_row["debit_total"], 40_000);
    assert_eq!(exp_row["credit_total"], 40_000);
    assert_eq!(exp_row["balance"], 0);

    assert_eq!(find_row(&post_close, "3240").unwrap()["balance"], 60_000);
    assert_eq!(find_row(&post_close, "1010").unwrap()["balance"], 60_000);

    // After 2026-01-10 revenue: revenue reflects only 2026 income ($250).
    let end_jan = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(end_jan["in_balance"], true);
    assert_eq!(find_row(&end_jan, "4010").unwrap()["balance"], 25_000);
}

/// Fixes Rails "Don't carry over" #1 (inactive accounts with balances were
/// dropped, making the trial balance go out of balance) and verifies contra
/// accounts sign balances using explicit `normal_balance`.
#[tokio::test]
async fn inactive_accounts_and_contra_accounts_stay_in_balance() {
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
    let dep_exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5200", "name": "Depreciation", "account_type": "expense" }),
    )
    .await;

    // Fund petty cash on Jan 10, then sweep it back to cash on Jan 20 so it can be deactivated.
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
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
        "2026-01-12",
        json!([
            { "account_id": dep_exp, "side": "debit", "amount": 5_000 },
            { "account_id": accum_dep, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        json!([
            { "account_id": cash, "side": "debit", "amount": 10_000 },
            { "account_id": petty, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;
    TestApp::ok(app.run(&owner, c, "account.deactivate", json!({ "id": petty })).await);

    // As of Jan 15, Petty Cash is now inactive but carried a $100 balance on Jan 15.
    // It MUST remain in the report so totals stay balanced.
    let mid_jan = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-15" }))
            .await,
    );
    assert_eq!(mid_jan["in_balance"], true);
    assert_eq!(mid_jan["difference"], 0);
    assert_eq!(mid_jan["total_debits"], 15_000);
    assert_eq!(mid_jan["total_credits"], 15_000);

    let petty_row = find_row(&mid_jan, "1020").unwrap();
    assert_eq!(petty_row["active"], false);
    assert_eq!(petty_row["balance"], 10_000);

    // Contra asset (credit-normal) reports positive credit balance.
    let dep_row = find_row(&mid_jan, "1590").unwrap();
    assert_eq!(dep_row["account_type"], "asset");
    assert_eq!(dep_row["normal_balance"], "credit");
    assert_eq!(dep_row["credit_total"], 5_000);
    assert_eq!(dep_row["balance"], 5_000);
}

/// Fixes Rails "Don't carry over" #2: reversed originals and reversing entries
/// are each counted on their own date, preserving closed-period history while
/// netting to zero on and after the reversal date.
#[tokio::test]
async fn reversals_preserve_historical_periods_and_net_to_zero_on_reversal_date() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let jan_period = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let feb_period = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;

    // 1. Entry posted on Jan 15, then void-reversed on Feb 10.
    let voided_orig = post_entry(
        &app,
        &owner,
        c,
        "2026-01-15",
        json!([
            { "account_id": cash, "side": "debit", "amount": 50_000 },
            { "account_id": revenue, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;
    insert_posted_workflow_entry(
        &app,
        c,
        feb_period,
        NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
        "reversing",
        "Void reversal of Jan 15 entry",
        Some(voided_orig),
        &[(cash, "credit", 50_000), (revenue, "debit", 50_000)],
    )
    .await;

    // 2. Entry posted on Jan 20 and reversed on the same date (Jan 20).
    let same_day_orig = post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        json!([
            { "account_id": cash, "side": "debit", "amount": 12_500 },
            { "account_id": revenue, "side": "credit", "amount": 12_500 },
        ]),
    )
    .await;
    insert_posted_workflow_entry(
        &app,
        c,
        jan_period,
        NaiveDate::from_ymd_opt(2026, 1, 20).unwrap(),
        "reversing",
        "Reversal of Jan 20 entry",
        Some(same_day_orig),
        &[(cash, "credit", 12_500), (revenue, "debit", 12_500)],
    )
    .await;

    // As of Jan 31: Jan 15 entry is STILL reflected (history not rewritten);
    // Jan 20 same-date reversal nets to zero.
    let jan_tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    assert_eq!(jan_tb["in_balance"], true);
    assert_eq!(jan_tb["difference"], 0);
    assert_eq!(find_row(&jan_tb, "1010").unwrap()["balance"], 50_000);
    assert_eq!(find_row(&jan_tb, "4010").unwrap()["balance"], 50_000);

    // As of Feb 10: void reversal takes effect and both accounts net to zero.
    let feb_tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-02-10" }))
            .await,
    );
    assert_eq!(feb_tb["in_balance"], true);
    assert_eq!(feb_tb["difference"], 0);
    assert_eq!(find_row(&feb_tb, "1010").unwrap()["balance"], 0);
    assert_eq!(find_row(&feb_tb, "4010").unwrap()["balance"], 0);
}

#[tokio::test]
async fn basis_defaults_cash_and_segment_refusals_and_input_validation() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    // Explicit basis=cash is refused with cash_basis_not_yet_supported (issue #39).
    let err = app
        .run(&owner, c, "report.trial_balance", json!({ "basis": "cash" }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "cash_basis_not_yet_supported");
    assert!(
        err.to_string().contains("#39"),
        "expected cash refusal to reference issue #39, got: {err}"
    );

    // Company default_basis=cash is honored when basis is omitted, and can be overridden with basis=accrual.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    assert_eq!(
        code(app.run(&owner, c, "report.trial_balance", empty()).await),
        "cash_basis_not_yet_supported"
    );
    let override_ok = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "basis": "accrual" }))
            .await,
    );
    assert_eq!(override_ok["basis"], "accrual");

    // Reset default_basis to accrual and verify segment filter refusals.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );
    let seg_type_err = app
        .run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "segment_type_id": Uuid::new_v4() }),
        )
        .await
        .unwrap_err();
    assert_eq!(seg_type_err.code(), "not_yet_supported");
    assert!(
        seg_type_err.to_string().contains("#12"),
        "expected segment_type_id refusal to reference issue #12, got: {seg_type_err}"
    );

    let seg_err = app
        .run(
            &owner,
            c,
            "report.trial_balance",
            json!({ "segment_id": Uuid::new_v4() }),
        )
        .await
        .unwrap_err();
    assert_eq!(seg_err.code(), "not_yet_supported");
    assert!(
        seg_err.to_string().contains("#12"),
        "expected segment_id refusal to reference issue #12, got: {seg_err}"
    );

    // Unknown fields and malformed inputs are refused as invalid_input.
    assert_eq!(
        code(
            app.run(&owner, c, "report.trial_balance", json!({ "unknown": true }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "report.trial_balance", json!({ "as_of": "not-a-date" }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "report.trial_balance", json!({ "basis": "modified" }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn permissions_rest_mcp_and_zero_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    let other_c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;

    let (read_agent, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (prepare_only_agent, _) = app.agent(c, &owner, &[Permission::Prepare]).await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset" }),
    )
    .await;
    let eq = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "3010", "name": "Equity", "account_type": "equity" }),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 42_000 },
            { "account_id": eq, "side": "credit", "amount": 42_000 },
        ]),
    )
    .await;

    // Pause agents: Read commands must still succeed for read-scoped agents.
    TestApp::ok(app.run(&owner, c, "agents.pause", empty()).await);

    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    // Viewer, Owner, and Read agent can all run report.trial_balance.
    for actor in [&owner, &viewer, &read_agent] {
        let tb = TestApp::ok(
            app.run(actor, c, "report.trial_balance", json!({ "as_of": "2026-01-31" }))
                .await,
        );
        assert_eq!(tb["total_debits"], 42_000);
        assert_eq!(tb["in_balance"], true);
    }

    // Strangers, agents without Read scope, and cross-company agents are refused.
    assert_eq!(
        code(app.run(&stranger, c, "report.trial_balance", empty()).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&prepare_only_agent, c, "report.trial_balance", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, other_c, "report.trial_balance", empty()).await),
        "forbidden"
    );

    // REST route works.
    let req = Request::post(format!("/api/companies/{c}/commands/report.trial_balance"))
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "input": { "as_of": "2026-01-31" } }).to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["total_debits"], 42_000);
    assert_eq!(body["in_balance"], true);

    // MCP tools/list exposes report_trial_balance with readOnlyHint=true, and tools/call runs it.
    let listed = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "report_trial_balance")
        .expect("report_trial_balance tool present in MCP tools/list");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let called = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_trial_balance",
                "arguments": { "as_of": "2026-01-31" }
            }
        }),
    )
    .await;
    assert_eq!(called["result"]["structuredContent"]["total_debits"], 42_000);
    assert_eq!(called["result"]["structuredContent"]["in_balance"], true);

    // Read command must emit zero events.
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
}
