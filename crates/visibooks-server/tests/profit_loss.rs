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
    post_entry_with_contact(app, actor, company, entry_date, None, lines).await
}

async fn post_entry_with_contact(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    entry_date: &str,
    contact_id: Option<Uuid>,
    lines: Value,
) -> Uuid {
    let mut payload = json!({
        "entry_date": entry_date,
        "lines": lines,
    });
    if let Some(cid) = contact_id {
        payload["contact_id"] = json!(cid);
    }
    let created = TestApp::ok(app.run(actor, company, "journal.create", payload).await);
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
    lines: &[(Uuid, &str, i64)],
) -> Uuid {
    let entry_id = visibooks_store::new_id();
    let now = app.now();
    let mut tx = app.store.begin(company).await.unwrap();
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', $6, 'manual', 'normal', 0, $7, $7)",
    )
    .bind(entry_id)
    .bind(company)
    .bind(period_id)
    .bind(entry_date)
    .bind(memo)
    .bind(entry_type)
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

    tx.commit().await.unwrap();
    entry_id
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
/// default `from`/`to` from `cx.now`, draft exclusion, inactive accounts with
/// activity (Don't carry over fix), contra accounts, same-date and cross-period
/// reversals (ONE inclusion rule), and exact agreement with `report.snapshot`.
#[tokio::test]
async fn date_boundaries_defaults_inactive_contra_reversals_and_snapshot_agreement() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;

    let jan_period = create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;
    let _feb_period = create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;
    let mar_period = create_period(&app, &owner, c, "Mar 2026", "2026-03-01", "2026-03-31").await;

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
        json!({ "number": "3010", "name": "Retained Earnings", "account_type": "equity", "sub_type": "retained_earnings" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let contra_rev = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "4090",
            "name": "Sales Discounts",
            "account_type": "revenue",
            "sub_type": "income",
            "normal_balance": "debit"
        }),
    )
    .await;
    let legacy_rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4900", "name": "Legacy Revenue", "account_type": "revenue", "sub_type": "other_income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Rent Expense", "account_type": "expense", "sub_type": "rent" }),
    )
    .await;
    let contra_exp = create_account(
        &app,
        &owner,
        c,
        json!({
            "number": "5090",
            "name": "Vendor Rebates",
            "account_type": "expense",
            "sub_type": "other_expense",
            "normal_balance": "credit"
        }),
    )
    .await;

    // One day before Feb 1 (excluded from Feb P&L)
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

    // Cross-period void reversal setup: post $50 expense in Jan, close Jan, void-reverse on Feb 5
    let jan_exp_entry = post_entry(
        &app,
        &owner,
        c,
        "2026-01-20",
        json!([
            { "account_id": exp, "side": "debit", "amount": 5_000 },
            { "account_id": cash, "side": "credit", "amount": 5_000 },
        ]),
    )
    .await;
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period })).await);
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "journal.void_reverse",
            json!({ "id": jan_exp_entry, "void_date": "2026-02-05" }),
        )
        .await,
    );

    // On `from` boundary (2026-02-01): +$200 revenue, -$25 contra-revenue
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-01",
        json!([
            { "account_id": cash, "side": "debit", "amount": 17_500 },
            { "account_id": contra_rev, "side": "debit", "amount": 2_500 },
            { "account_id": rev, "side": "credit", "amount": 20_000 },
        ]),
    )
    .await;

    // Same-date reversal on 2026-02-10: must net to zero on its own date
    let reversed_same_day = post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 9_000 },
            { "account_id": rev, "side": "credit", "amount": 9_000 },
        ]),
    )
    .await;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": reversed_same_day }))
            .await,
    );

    // Inactive account with Feb activity: post in Feb, close to equity on Mar 1
    // (bringing overall posted balance to 0), then deactivate. Historical Feb P&L
    // must still include this inactive account!
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-12",
        json!([
            { "account_id": cash, "side": "debit", "amount": 15_000 },
            { "account_id": legacy_rev, "side": "credit", "amount": 15_000 },
        ]),
    )
    .await;
    insert_posted_workflow_entry(
        &app,
        c,
        mar_period,
        NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
        "closing",
        "Close legacy revenue before retirement",
        &[(legacy_rev, "debit", 15_000), (equity, "credit", 15_000)],
    )
    .await;
    TestApp::ok(
        app.run(&owner, c, "account.deactivate", json!({ "id": legacy_rev }))
            .await,
    );

    // Draft in Feb: must NEVER appear
    TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-02-14",
                "memo": "Unposted draft",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 88_800 },
                    { "account_id": rev, "side": "credit", "amount": 88_800 },
                ]
            }),
        )
        .await,
    );

    // On `to` boundary (2026-02-28): +$300 revenue, +$120 rent expense, -$20 contra-expense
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
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-28",
        json!([
            { "account_id": exp, "side": "debit", "amount": 12_000 },
            { "account_id": contra_exp, "side": "credit", "amount": 2_000 },
            { "account_id": cash, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;

    // One day after `to` (2026-03-01): excluded from Feb P&L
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
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );

    assert_eq!(feb["from"], "2026-02-01");
    assert_eq!(feb["to"], "2026-02-28");
    assert_eq!(feb["basis"], "accrual");

    // Revenue: 4010 ($200 + $300 + $90 - $90 = $500), 4090 (-$25), 4900 inactive (+$150) => $625
    let rev_rows = feb["revenue"].as_array().unwrap();
    assert_eq!(rev_rows.len(), 3);
    assert_eq!(rev_rows[0]["account_number"], "4010");
    assert_eq!(rev_rows[0]["sub_type"], "income");
    assert_eq!(rev_rows[0]["active"], true);
    assert_eq!(rev_rows[0]["balance"], 50_000);
    assert_eq!(rev_rows[1]["account_number"], "4090");
    assert_eq!(rev_rows[1]["balance"], -2_500);
    assert_eq!(rev_rows[2]["account_number"], "4900");
    assert_eq!(rev_rows[2]["sub_type"], "other_income");
    assert_eq!(rev_rows[2]["active"], false);
    assert_eq!(rev_rows[2]["balance"], 15_000);
    assert_eq!(feb["revenue_total"], 62_500);

    // Expenses: 5010 ($120 - $50 Feb void reversal = $70), 5090 (-$20) => $50
    let exp_rows = feb["expenses"].as_array().unwrap();
    assert_eq!(exp_rows.len(), 2);
    assert_eq!(exp_rows[0]["account_number"], "5010");
    assert_eq!(exp_rows[0]["sub_type"], "rent");
    assert_eq!(exp_rows[0]["balance"], 7_000);
    assert_eq!(exp_rows[1]["account_number"], "5090");
    assert_eq!(exp_rows[1]["balance"], -2_000);
    assert_eq!(feb["expense_total"], 5_000);
    assert_eq!(feb["net_income"], 57_500);

    // Jan P&L still preserves the original Jan 20 $50 expense + Jan 31 $111 revenue
    let jan = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(jan["revenue_total"], 11_100);
    assert_eq!(jan["expense_total"], 5_000);
    assert_eq!(jan["net_income"], 6_100);

    // Exact agreement with `report.snapshot` for the same range
    let snap = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.snapshot",
            json!({ "from": "2026-02-01", "as_of": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(snap["profit_loss"]["revenue"], feb["revenue_total"]);
    assert_eq!(snap["profit_loss"]["expenses"], feb["expense_total"]);
    assert_eq!(snap["profit_loss"]["net_income"], feb["net_income"]);

    // Default from/to: first of current month through today (from cx.now)
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 15, 14, 0, 0).unwrap());
    let defaulted = TestApp::ok(app.run(&owner, c, "report.profit_loss", empty()).await);
    assert_eq!(defaulted["from"], "2026-02-01");
    assert_eq!(defaulted["to"], "2026-02-15");
    // By Feb 15: rev = 200 - 25 + 150 = 325; exp = -50 (Feb 5 void reversal); net = 375
    assert_eq!(defaulted["revenue_total"], 32_500);
    assert_eq!(defaulted["expense_total"], -5_000);
    assert_eq!(defaulted["net_income"], 37_500);
    assert_eq!(defaulted["meta"]["generated_at"], "2026-02-15T14:00:00Z");
    assert_eq!(defaulted["meta"]["schema_version"], 1);
    assert_eq!(
        defaulted["meta"]["params"],
        json!({ "from": "2026-02-01", "to": "2026-02-15", "basis": "accrual" })
    );
}

/// Ported from Rails `spec/services/books/reports/closing_entry_spec.rb`.
/// Year-end closing entries are excluded from P&L for the new year while the
/// closed year's P&L remains unchanged.
#[tokio::test]
async fn closing_entries_are_excluded_from_profit_loss() {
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
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Rent Income", "account_type": "revenue" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Repairs", "account_type": "expense" }),
    )
    .await;

    // 2025 activity: $1,000 revenue, $400 expense -> NI $600
    post_entry(
        &app,
        &owner,
        c,
        "2025-12-15",
        json!([
            { "account_id": cash, "side": "debit", "amount": 100_000 },
            { "account_id": rev, "side": "credit", "amount": 100_000 },
        ]),
    )
    .await;
    post_entry(
        &app,
        &owner,
        c,
        "2025-12-20",
        json!([
            { "account_id": exp, "side": "debit", "amount": 40_000 },
            { "account_id": cash, "side": "credit", "amount": 40_000 },
        ]),
    )
    .await;

    // Closing entry dated 2026-01-01 zeroing 2025 P&L into Partner Capital
    insert_posted_workflow_entry(
        &app,
        c,
        jan_period,
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        "closing",
        "Close 2025 income to Partner Capital",
        &[
            (rev, "debit", 100_000),
            (exp, "credit", 40_000),
            (capital, "credit", 60_000),
        ],
    )
    .await;

    // Real 2026 activity: $250 revenue
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 25_000 },
            { "account_id": rev, "side": "credit", "amount": 25_000 },
        ]),
    )
    .await;

    // New year P&L excludes closing entry
    let pl_2026 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(pl_2026["revenue_total"], 25_000);
    assert_eq!(pl_2026["expense_total"], 0);
    assert_eq!(pl_2026["net_income"], 25_000);

    // Closed year P&L is unchanged
    let pl_2025 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2025-12-01", "to": "2025-12-31" }),
        )
        .await,
    );
    assert_eq!(pl_2025["revenue_total"], 100_000);
    assert_eq!(pl_2025["expense_total"], 40_000);
    assert_eq!(pl_2025["net_income"], 60_000);
}

/// Ported from Rails `spec/services/books/reports/owner_isolation_spec.rb`, plus
/// the "Don't carry over" fix proving `group_by_segment_type_id` is scoped to
/// the company (RLS) and refuses foreign segment types with `not_found`.
#[tokio::test]
async fn owner_isolation_and_company_scoped_segment_type_grouping() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner_a = app.person("Owner A").await;
    let owner_b = app.person("Owner B").await;
    let co_a = app.company(&owner_a).await;
    let co_b = app.company(&owner_b).await;
    app.open_books(&owner_a, co_a, "2000-01-01").await;
    app.open_books(&owner_b, co_b, "2000-01-01").await;

    let cash_a = create_account(
        &app,
        &owner_a,
        co_a,
        json!({ "number": "1010", "name": "Cash", "account_type": "asset", "sub_type": "cash" }),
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
    let b_ids = [cash_b.to_string(), rev_b.to_string(), exp_b.to_string()];

    // Company A: $500 rev, $200 exp -> $300 net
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

    // Company B: $7,777 rev, $3,333 exp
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

    // Company B creates a segment type; Company A must NEVER be able to group by it.
    TestApp::ok(
        app.run(
            &owner_b,
            co_b,
            "settings.update",
            json!({ "segmentation_enabled": true }),
        )
        .await,
    );
    let foreign_seg_type = TestApp::ok(
        app.run(
            &owner_b,
            co_b,
            "segment_type.create",
            json!({ "name": "Secret", "code": "secret" }),
        )
        .await,
    )["segment_type"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let foreign_seg = TestApp::ok(
        app.run(
            &owner_b,
            co_b,
            "segment.create",
            json!({ "segment_type_id": foreign_seg_type, "name": "Secret Unit", "code": "secret_unit" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let foreign_contact = TestApp::ok(
        app.run(
            &owner_b,
            co_b,
            "contact.create",
            json!({ "name": "Secret Customer", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let pl_a = TestApp::ok(
        app.run(
            &owner_a,
            co_a,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await,
    );
    for section in ["revenue", "expenses"] {
        for row in pl_a[section].as_array().unwrap() {
            let id = row["account_id"].as_str().unwrap();
            assert!(!b_ids.contains(&id.to_owned()), "leaked company B account {id}");
        }
    }
    assert_eq!(pl_a["revenue_total"], 50_000);
    assert_eq!(pl_a["expense_total"], 20_000);
    assert_eq!(pl_a["net_income"], 30_000);

    // Grouping or filtering Company A's P&L by Company B's segment type,
    // segment, or contact (or an unknown contact) returns not_found via RLS.
    for payload in [
        json!({
            "from": "2026-01-01",
            "to": "2026-01-31",
            "group_by": "segment_type",
            "group_by_segment_type_id": foreign_seg_type,
        }),
        json!({
            "from": "2026-01-01",
            "to": "2026-01-31",
            "segment_type_id": foreign_seg_type,
        }),
        json!({
            "from": "2026-01-01",
            "to": "2026-01-31",
            "segment_id": foreign_seg,
        }),
        json!({
            "from": "2026-01-01",
            "to": "2026-01-31",
            "contact_id": foreign_contact,
        }),
        json!({
            "from": "2026-01-01",
            "to": "2026-01-31",
            "contact_id": Uuid::now_v7(),
        }),
    ] {
        assert_eq!(
            code(app.run(&owner_a, co_a, "report.profit_loss", payload).await),
            "not_found"
        );
    }
}

/// Tests segment and contact filtering, segment-grouped and contact-grouped
/// views, summary ordering (alphabetical with Unassigned last), inactive
/// segments retaining their names, reconciliation, and `require_full_classification`.
#[tokio::test]
async fn segment_and_contact_filters_grouping_and_require_full_classification() {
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
    let aspen = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment.create",
            json!({ "segment_type_id": prop_type, "name": "aspen", "code": "aspen" }),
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
        json!({ "number": "4010", "name": "Rent Income", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Repairs", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    // Deliberately choose mixed-case names (`Zebra Co`, `acme Supply`) to prove
    // case-insensitive alphabetical ordering (`acme Supply` before `Zebra Co`,
    // `Unassigned` last) using resolved names from `contacts`.
    let contact_a: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Zebra Co", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let contact_b: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "acme Supply", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let line_only_contact: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Line Override Only", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Entry 1: Zebra Co, Oak + Ops ($500 rev) — two segment types on same line (no double count!)
    // Line-level contact override (`line_only_contact`) is intentionally placed on the
    // revenue line to verify P&L contact filtering & grouping key on the entry's contact
    // (`journal_entries.contact_id`), matching Rails.
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-02-05",
        Some(contact_a),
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
                "contact_id": line_only_contact,
                "segments": [
                    { "segment_type_id": prop_type, "segment_id": oak },
                    { "segment_type_id": dept_type, "segment_id": ops },
                ]
            },
        ]),
    )
    .await;

    // Entry 2: acme Supply, aspen ($200 exp); deactivate `aspen` AND archive `contact_b`
    // afterward to verify historical reports retain both the segment name and contact name.
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-02-10",
        Some(contact_b),
        json!([
            {
                "account_id": exp, "side": "debit", "amount": 20_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": aspen }]
            },
            {
                "account_id": cash, "side": "credit", "amount": 20_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": aspen }]
            },
        ]),
    )
    .await;
    TestApp::ok(
        app.run(&owner, c, "segment.update", json!({ "id": aspen, "active": false }))
            .await,
    );
    TestApp::ok(app.run(&owner, c, "contact.archive", json!({ "id": contact_b })).await);

    // Entry 3: Unassigned contact & unassigned property ($100 rev, $30 exp -> 2 unassigned P&L lines + 1 unassigned Cash line)
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-12",
        json!([
            { "account_id": cash, "side": "debit", "amount": 7_000 },
            { "account_id": exp, "side": "debit", "amount": 3_000 },
            { "account_id": rev, "side": "credit", "amount": 10_000 },
        ]),
    )
    .await;

    // Filter by segment_id = oak -> only $500 rev
    let filtered_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "segment_id": oak }),
        )
        .await,
    );
    assert_eq!(filtered_seg["revenue_total"], 50_000);
    assert_eq!(filtered_seg["expense_total"], 0);
    assert_eq!(filtered_seg["net_income"], 50_000);
    assert_eq!(filtered_seg["meta"]["params"]["segment_id"], oak);

    // Filter by segment_type_id = prop_type -> Entry 1 ($500 rev) + Entry 2 ($200 exp) = $300 net
    let filtered_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "segment_type_id": prop_type }),
        )
        .await,
    );
    assert_eq!(filtered_type["revenue_total"], 50_000);
    assert_eq!(filtered_type["expense_total"], 20_000);
    assert_eq!(filtered_type["net_income"], 30_000);
    assert_eq!(filtered_type["meta"]["params"]["segment_type_id"], prop_type);

    // Mismatched segment_type_id + segment_id refused with segment_wrong_type
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "report.profit_loss",
                json!({
                    "from": "2026-02-01",
                    "to": "2026-02-28",
                    "segment_type_id": dept_type,
                    "segment_id": oak,
                }),
            )
            .await
        ),
        "segment_wrong_type"
    );

    // Filter by archived contact_id = contact_b -> still works and returns $200 exp
    let filtered_contact = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "contact_id": contact_b }),
        )
        .await,
    );
    assert_eq!(filtered_contact["revenue_total"], 0);
    assert_eq!(filtered_contact["expense_total"], 20_000);
    assert_eq!(filtered_contact["net_income"], -20_000);
    assert_eq!(filtered_contact["meta"]["params"]["contact_id"], contact_b.to_string());

    // Filter by contact_id = line_only_contact -> $0 because P&L filters by entry's contact, not line overrides
    let filtered_line_only = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "contact_id": line_only_contact }),
        )
        .await,
    );
    assert_eq!(filtered_line_only["revenue_total"], 0);
    assert_eq!(filtered_line_only["expense_total"], 0);
    assert_eq!(filtered_line_only["net_income"], 0);

    // Filter by contact_id = contact_a -> includes Entry 1 ($500 rev) even though line had override
    let filtered_contact_a = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "contact_id": contact_a }),
        )
        .await,
    );
    assert_eq!(filtered_contact_a["revenue_total"], 50_000);
    assert_eq!(filtered_contact_a["expense_total"], 0);
    assert_eq!(filtered_contact_a["net_income"], 50_000);

    // Grouped by Property (require_full_classification = false)
    let by_prop = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert_eq!(
        by_prop["grouped_by"],
        json!({
            "type": "segment_type",
            "segment_type_id": prop_type,
            "segment_type_name": "Property",
        })
    );
    assert_eq!(by_prop["revenue_total"], 60_000);
    assert_eq!(by_prop["expense_total"], 23_000);
    assert_eq!(by_prop["net_income"], 37_000);
    assert!(by_prop.get("classification_incomplete").is_none());
    assert!(by_prop.get("unassigned_count").is_none());
    assert!(by_prop["meta"].get("warnings").is_none());

    let summaries = by_prop["segment_summaries"].as_array().unwrap();
    let seg_names: Vec<&str> = summaries.iter().map(|s| s["segment_name"].as_str().unwrap()).collect();
    // Alphabetical case-insensitive (`aspen` before `Oak`), `Unassigned` last!
    assert_eq!(seg_names, vec!["aspen", "Oak", "Unassigned"]);
    assert_eq!(summaries[0]["segment_id"], aspen);
    assert_eq!(summaries[0]["expenses"], 20_000);
    assert_eq!(summaries[0]["net_income"], -20_000);
    assert_eq!(summaries[1]["segment_id"], oak);
    assert_eq!(summaries[1]["revenue"], 50_000);
    assert_eq!(summaries[1]["net_income"], 50_000);
    assert!(summaries[2]["segment_id"].is_null());
    assert_eq!(summaries[2]["revenue"], 10_000);
    assert_eq!(summaries[2]["expenses"], 3_000);
    assert_eq!(summaries[2]["net_income"], 7_000);

    // Verify per-(account, segment) detail rows match summaries
    let prop_rev_rows = by_prop["revenue"].as_array().unwrap();
    assert_eq!(prop_rev_rows.len(), 2);
    assert_eq!(prop_rev_rows[0]["segment_name"], "Oak");
    assert_eq!(prop_rev_rows[0]["balance"], 50_000);
    assert_eq!(prop_rev_rows[1]["segment_name"], "Unassigned");
    assert!(prop_rev_rows[1]["segment_id"].is_null());
    assert_eq!(prop_rev_rows[1]["balance"], 10_000);
    let prop_exp_rows = by_prop["expenses"].as_array().unwrap();
    assert_eq!(prop_exp_rows.len(), 2);
    assert_eq!(prop_exp_rows[0]["segment_name"], "aspen");
    assert_eq!(prop_exp_rows[0]["balance"], 20_000);
    assert_eq!(prop_exp_rows[1]["segment_name"], "Unassigned");
    assert_eq!(prop_exp_rows[1]["balance"], 3_000);

    // Combine filter (Department = Ops) + group_by (Property) -> only Oak ($500 rev), no unassigned!
    let filtered_grouped = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "segment_id": ops,
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert_eq!(filtered_grouped["revenue_total"], 50_000);
    assert_eq!(filtered_grouped["segment_summaries"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_grouped["segment_summaries"][0]["segment_name"], "Oak");

    // Turn on `require_full_classification` -> classification_incomplete: true, unassigned_count: 2 (only P&L lines, not Cash!)
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "require_full_classification": true }),
        )
        .await,
    );
    let strict_prop = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert_eq!(strict_prop["classification_incomplete"], true);
    assert_eq!(strict_prop["unassigned_count"], 2);

    // Filtered to Ops (zero unassigned lines) -> classification_incomplete omitted even with setting on
    let strict_clean = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "segment_id": ops,
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert!(strict_clean.get("classification_incomplete").is_none());
    assert!(strict_clean.get("unassigned_count").is_none());

    // Grouped by contact
    let by_contact = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "group_by": "contact",
            }),
        )
        .await,
    );
    assert_eq!(by_contact["grouped_by"], json!({ "type": "contact" }));
    assert_eq!(by_contact["revenue_total"], 60_000);
    assert_eq!(by_contact["expense_total"], 23_000);
    assert_eq!(by_contact["net_income"], 37_000);
    assert!(by_contact["meta"].get("warnings").is_none());

    let c_summaries = by_contact["contact_summaries"].as_array().unwrap();
    assert_eq!(c_summaries.len(), 3);
    // Resolved names from `contacts` (including archived `acme Supply`), sorted
    // case-insensitively alphabetically with `Unassigned` last!
    let contact_names: Vec<&str> = c_summaries
        .iter()
        .map(|s| s["contact_name"].as_str().unwrap())
        .collect();
    assert_eq!(contact_names, vec!["acme Supply", "Zebra Co", "Unassigned"]);

    assert_eq!(c_summaries[0]["contact_id"], contact_b.to_string());
    assert_eq!(c_summaries[0]["revenue"], 0);
    assert_eq!(c_summaries[0]["expenses"], 20_000);
    assert_eq!(c_summaries[0]["net_income"], -20_000);

    assert_eq!(c_summaries[1]["contact_id"], contact_a.to_string());
    assert_eq!(c_summaries[1]["revenue"], 50_000);
    assert_eq!(c_summaries[1]["expenses"], 0);
    assert_eq!(c_summaries[1]["net_income"], 50_000);

    assert!(c_summaries[2]["contact_id"].is_null());
    assert_eq!(c_summaries[2]["contact_name"], "Unassigned");
    assert_eq!(c_summaries[2]["revenue"], 10_000);
    assert_eq!(c_summaries[2]["expenses"], 3_000);
    assert_eq!(c_summaries[2]["net_income"], 7_000);

    // Detail rows also carry resolved contact names (and line_only_contact never appears)
    let c_rev_rows = by_contact["revenue"].as_array().unwrap();
    assert_eq!(c_rev_rows.len(), 2);
    assert_eq!(c_rev_rows[0]["contact_id"], contact_a.to_string());
    assert_eq!(c_rev_rows[0]["contact_name"], "Zebra Co");
    assert_eq!(c_rev_rows[0]["balance"], 50_000);
    assert!(c_rev_rows[1]["contact_id"].is_null());
    assert_eq!(c_rev_rows[1]["contact_name"], "Unassigned");
    assert_eq!(c_rev_rows[1]["balance"], 10_000);

    let c_exp_rows = by_contact["expenses"].as_array().unwrap();
    assert_eq!(c_exp_rows.len(), 2);
    assert_eq!(c_exp_rows[0]["contact_id"], contact_b.to_string());
    assert_eq!(c_exp_rows[0]["contact_name"], "acme Supply");
    assert_eq!(c_exp_rows[0]["balance"], 20_000);
    assert!(c_exp_rows[1]["contact_id"].is_null());
    assert_eq!(c_exp_rows[1]["contact_name"], "Unassigned");
    assert_eq!(c_exp_rows[1]["balance"], 3_000);

    // Combine contact_id filter + group_by: segment_type
    let contact_and_seg = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "contact_id": contact_b,
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
            }),
        )
        .await,
    );
    assert_eq!(contact_and_seg["revenue_total"], 0);
    assert_eq!(contact_and_seg["expense_total"], 20_000);
    assert_eq!(contact_and_seg["segment_summaries"].as_array().unwrap().len(), 1);
    assert_eq!(contact_and_seg["segment_summaries"][0]["segment_name"], "aspen");
    assert!(contact_and_seg.get("classification_incomplete").is_none());

    // Empty date range returns empty arrays and zero totals cleanly across all views
    for payload in [
        json!({ "from": "2025-01-01", "to": "2025-01-31" }),
        json!({
            "from": "2025-01-01",
            "to": "2025-01-31",
            "group_by": "segment_type",
            "group_by_segment_type_id": prop_type,
        }),
        json!({ "from": "2025-01-01", "to": "2025-01-31", "group_by": "contact" }),
    ] {
        let empty_rep = TestApp::ok(app.run(&owner, c, "report.profit_loss", payload).await);
        assert_eq!(empty_rep["revenue_total"], 0);
        assert_eq!(empty_rep["expense_total"], 0);
        assert_eq!(empty_rep["net_income"], 0);
        assert!(empty_rep["revenue"].as_array().unwrap().is_empty());
        assert!(empty_rep["expenses"].as_array().unwrap().is_empty());
    }
}

/// Tests server-side `compare: "prior_period"` across ungrouped, segment-grouped,
/// and contact-grouped views with exact same-length date range boundaries.
#[tokio::test]
async fn server_side_prior_period_comparison() {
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
            json!({ "name": "Property", "code": "property" }),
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
    let exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Expense", "account_type": "expense" }),
    )
    .await;

    let contact_a: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Contact A", "contact_type": "both" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let contact_prior_only: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "contact.create",
            json!({ "name": "Alpha Prior", "contact_type": "customer" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Current range: 2026-02-01..=2026-02-28 (28 days)
    // Prior range:   2026-01-04..=2026-01-31 (28 days)
    // Entry on 2026-01-03 (one day BEFORE prior range -> excluded!)
    post_entry(
        &app,
        &owner,
        c,
        "2026-01-03",
        json!([
            { "account_id": cash, "side": "debit", "amount": 99_900 },
            { "account_id": rev, "side": "credit", "amount": 99_900 },
        ]),
    )
    .await;

    // Prior period boundary start (2026-01-04): $400 rev (Oak, contact_a)
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-01-04",
        Some(contact_a),
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 40_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": rev, "side": "credit", "amount": 40_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
        ]),
    )
    .await;
    // Prior period boundary end (2026-01-31): $150 exp (Oak, contact_a)
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-01-31",
        Some(contact_a),
        json!([
            {
                "account_id": exp, "side": "debit", "amount": 15_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": cash, "side": "credit", "amount": 15_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
        ]),
    )
    .await;
    // Prior-period-only contact (2026-01-10): $50 rev (Oak, contact_prior_only)
    // Verifies contact names are resolved across BOTH current and prior ranges.
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-01-10",
        Some(contact_prior_only),
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 5_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": rev, "side": "credit", "amount": 5_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
        ]),
    )
    .await;

    // Current period (2026-02-15): $650 rev, $100 exp (Oak, contact_a)
    post_entry_with_contact(
        &app,
        &owner,
        c,
        "2026-02-15",
        Some(contact_a),
        json!([
            {
                "account_id": cash, "side": "debit", "amount": 55_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": exp, "side": "debit", "amount": 10_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
            {
                "account_id": rev, "side": "credit", "amount": 65_000,
                "segments": [{ "segment_type_id": prop_type, "segment_id": oak }]
            },
        ]),
    )
    .await;

    // Ungrouped comparison
    let rep = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "compare": "prior_period",
            }),
        )
        .await,
    );
    assert_eq!(rep["revenue_total"], 65_000);
    assert_eq!(rep["expense_total"], 10_000);
    assert_eq!(rep["net_income"], 55_000);
    assert_eq!(rep["comparison"]["mode"], "prior_period");
    assert_eq!(rep["comparison"]["from"], "2026-01-04");
    assert_eq!(rep["comparison"]["to"], "2026-01-31");
    assert_eq!(rep["comparison"]["revenue_total"], 45_000);
    assert_eq!(rep["comparison"]["expense_total"], 15_000);
    assert_eq!(rep["comparison"]["net_income"], 30_000);
    assert_eq!(
        rep["comparison"]["variance"],
        json!({ "revenue": 20_000, "expenses": -5_000, "net_income": 25_000 })
    );
    assert_eq!(rep["meta"]["params"]["compare"], "prior_period");

    // Segment-grouped comparison
    let seg_rep = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "group_by": "segment_type",
                "group_by_segment_type_id": prop_type,
                "compare": "prior_period",
            }),
        )
        .await,
    );
    assert_eq!(seg_rep["comparison"]["from"], "2026-01-04");
    assert_eq!(seg_rep["comparison"]["to"], "2026-01-31");
    assert_eq!(seg_rep["comparison"]["segment_summaries"][0]["segment_name"], "Oak");
    assert_eq!(seg_rep["comparison"]["segment_summaries"][0]["net_income"], 30_000);
    assert_eq!(seg_rep["comparison"]["variance"]["net_income"], 25_000);

    // Contact-grouped comparison: resolves names in BOTH current and prior ranges
    let contact_rep = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({
                "from": "2026-02-01",
                "to": "2026-02-28",
                "group_by": "contact",
                "compare": "prior_period",
            }),
        )
        .await,
    );
    assert_eq!(contact_rep["contact_summaries"][0]["contact_id"], contact_a.to_string());
    assert_eq!(contact_rep["contact_summaries"][0]["contact_name"], "Contact A");
    let prior_c = contact_rep["comparison"]["contact_summaries"].as_array().unwrap();
    assert_eq!(prior_c.len(), 2);
    assert_eq!(prior_c[0]["contact_id"], contact_prior_only.to_string());
    assert_eq!(prior_c[0]["contact_name"], "Alpha Prior");
    assert_eq!(prior_c[0]["revenue"], 5_000);
    assert_eq!(prior_c[0]["net_income"], 5_000);
    assert_eq!(prior_c[1]["contact_id"], contact_a.to_string());
    assert_eq!(prior_c[1]["contact_name"], "Contact A");
    assert_eq!(prior_c[1]["net_income"], 25_000);
    assert_eq!(contact_rep["comparison"]["variance"]["net_income"], 25_000);
}

/// Tests cash-basis refusal across ungrouped AND grouped views (Don't carry over:
/// grouped views must NEVER silently fall back to accrual), input validation,
/// permissions, REST, MCP, and zero emitted events.
#[tokio::test]
async fn cash_basis_refusal_validation_permissions_rest_mcp_and_zero_events() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    app.open_books(&owner, c, "2000-01-01").await;
    app.grant(c, &viewer, Role::Viewer).await;

    let (read_agent, read_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (prepare_only_agent, _) = app.agent(c, &owner, &[Permission::Prepare]).await;

    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let seg_type = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Dept", "code": "dept" }),
        )
        .await,
    )["segment_type"]["id"]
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
    post_entry(
        &app,
        &owner,
        c,
        "2026-02-10",
        json!([
            { "account_id": cash, "side": "debit", "amount": 50_000 },
            { "account_id": rev, "side": "credit", "amount": 50_000 },
        ]),
    )
    .await;

    // Explicit basis="cash" succeeds for ungrouped, segment-grouped, and contact-grouped views.
    for payload in [
        json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash", "group_by": "segment_type", "group_by_segment_type_id": seg_type }),
        json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash", "group_by": "contact" }),
    ] {
        let res = TestApp::ok(app.run(&owner, c, "report.profit_loss", payload).await);
        assert_eq!(res["basis"], "cash");
        assert_eq!(res["revenue_total"], 50_000);
    }

    // Company default_basis="cash" honors cash across ungrouped and grouped views, and basis="accrual" overrides.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "default_basis": "cash" }))
            .await,
    );
    for payload in [
        json!({ "from": "2026-02-01", "to": "2026-02-28" }),
        json!({ "from": "2026-02-01", "to": "2026-02-28", "group_by": "segment_type", "group_by_segment_type_id": seg_type }),
        json!({ "from": "2026-02-01", "to": "2026-02-28", "group_by": "contact" }),
    ] {
        let res = TestApp::ok(app.run(&owner, c, "report.profit_loss", payload).await);
        assert_eq!(res["basis"], "cash");
        assert_eq!(res["revenue_total"], 50_000);
    }
    let override_ok = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "accrual" }),
        )
        .await,
    );
    assert_eq!(override_ok["basis"], "accrual");
    assert_eq!(override_ok["revenue_total"], 50_000);
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "default_basis": "accrual" }))
            .await,
    );

    // Input validation
    for bad in [
        json!({ "unknown_field": true }),
        json!({ "from": "2026-02-20", "to": "2026-02-01" }),
        json!({ "group_by": "segment_type" }),
        json!({ "group_by": "contact", "group_by_segment_type_id": seg_type }),
        json!({ "group_by_segment_type_id": seg_type }),
        json!({ "compare": "prior_year" }),
    ] {
        assert_eq!(
            code(app.run(&owner, c, "report.profit_loss", bad).await),
            "invalid_input"
        );
    }

    // Pause agents: agent reads are refused with `agents_paused`, while people still succeed.
    TestApp::ok(app.run(&owner, c, "agents.pause", empty()).await);
    assert_eq!(
        code(
            app.run(
                &read_agent,
                c,
                "report.profit_loss",
                json!({ "from": "2026-02-01", "to": "2026-02-28" }),
            )
            .await
        ),
        "agents_paused"
    );
    for actor in [&owner, &viewer] {
        let r = TestApp::ok(
            app.run(
                actor,
                c,
                "report.profit_loss",
                json!({ "from": "2026-02-01", "to": "2026-02-28" }),
            )
            .await,
        );
        assert_eq!(r["net_income"], 50_000);
    }
    TestApp::ok(app.run(&owner, c, "agents.resume", empty()).await);

    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    for actor in [&owner, &viewer, &read_agent] {
        let r = TestApp::ok(
            app.run(
                actor,
                c,
                "report.profit_loss",
                json!({ "from": "2026-02-01", "to": "2026-02-28" }),
            )
            .await,
        );
        assert_eq!(r["net_income"], 50_000);
    }
    assert_eq!(
        code(app.run(&stranger, c, "report.profit_loss", empty()).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&prepare_only_agent, c, "report.profit_loss", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, other_c, "report.profit_loss", empty()).await),
        "forbidden"
    );

    // REST route works
    let req = Request::post(format!("/api/companies/{c}/commands/report.profit_loss"))
        .header("authorization", format!("Bearer {read_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "input": { "from": "2026-02-01", "to": "2026-02-28" } }).to_string(),
        ))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["revenue_total"], 50_000);
    assert_eq!(body["net_income"], 50_000);

    // MCP exposes report_profit_loss with readOnlyHint=true and runs it
    let listed = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "report_profit_loss")
        .expect("report_profit_loss missing from MCP tools/list");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_profit_loss",
                "arguments": { "from": "2026-02-01", "to": "2026-02-28" }
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["revenue_total"], 50_000);
    assert_eq!(call["result"]["structuredContent"]["net_income"], 50_000);

    // Zero events emitted by Read commands
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
}
