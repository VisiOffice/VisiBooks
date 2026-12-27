//! Integration tests for issue #108: exceptions queue, dismissals/snoozes,
//! sightings, health score, daily health snapshots & background worker,
//! exception trends, process insights, and SEAM(#126) weekly digest builder.
//!
//! Ports the Rails specs listed in issue #108 with invented test data:
//! - `spec/services/books/reports/exceptions_spec.rb`
//! - `spec/services/books/reports/exception_severity_spec.rb`
//! - `spec/services/books/reports/exception_trends_spec.rb`
//! - `spec/services/books/reports/process_insights_spec.rb`
//! - `spec/services/books/reports/bank_balance_drift_spec.rb`
//! - `spec/services/books/reports/balance_check_unavailable_spec.rb`

mod common;

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};
use visibooks_domain::exceptions::{HealthSnapshotData, compute_health_score};
use visibooks_domain::feed_health::BALANCES_PERMISSION_MISSING;
use visibooks_domain::permissions::Role;
use visibooks_server::Actor;
use visibooks_server::health_snapshot_worker::capture_snapshots_all_companies;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};
use visibooks_store::exceptions::{self as store_exc, ImportSighting};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn ts(y: i32, m: u32, day: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()
}

fn id_of(v: &Value, key: &str) -> Uuid {
    Uuid::parse_str(v[key]["id"].as_str().unwrap()).unwrap()
}

struct CompanyFixture {
    company: Uuid,
    bank: Uuid,
    ap: Uuid,
    revenue: Uuid,
    expense: Uuid,
    equipment: Uuid,
    accum_depr: Uuid,
    depr_expense: Uuid,
}

async fn setup_company(app: &TestApp, owner: &Actor) -> CompanyFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2025-01-01").await;

    let bank = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Operating Checking", "number": "1010", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        ),
        "account",
    );
    let ar = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accounts Receivable", "number": "1100", "account_type": "asset", "sub_type": "accounts_receivable" }),
            )
            .await,
        ),
        "account",
    );
    let ap = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accounts Payable", "number": "2000", "account_type": "liability", "sub_type": "accounts_payable" }),
            )
            .await,
        ),
        "account",
    );
    let revenue = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Service Revenue", "number": "4000", "account_type": "revenue", "sub_type": "income" }),
            )
            .await,
        ),
        "account",
    );
    let expense = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Operating Supplies", "number": "5010", "account_type": "expense" }),
            )
            .await,
        ),
        "account",
    );
    let equipment = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Shop Equipment", "number": "1500", "account_type": "asset", "sub_type": "fixed_asset" }),
            )
            .await,
        ),
        "account",
    );
    let accum_depr = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accumulated Depreciation", "number": "1590", "account_type": "asset", "sub_type": "contra_asset" }),
            )
            .await,
        ),
        "account",
    );
    let depr_expense = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Depreciation Expense", "number": "6200", "account_type": "expense" }),
            )
            .await,
        ),
        "account",
    );

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "ap_account_id": ap,
                "default_revenue_account_id": revenue,
            }),
        )
        .await,
    );

    CompanyFixture {
        company,
        bank,
        ap,
        revenue,
        expense,
        equipment,
        accum_depr,
        depr_expense,
    }
}

async fn create_contact(app: &TestApp, owner: &Actor, company: Uuid, name: &str, contact_type: &str) -> Uuid {
    id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "contact.create",
                json!({ "name": name, "contact_type": contact_type }),
            )
            .await,
        ),
        "contact",
    )
}

async fn post_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let draft = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{ "description": "Consulting retainer", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    let id = id_of(&draft, "invoice");
    TestApp::ok(app.confirm(owner, company, "invoice.post", json!({ "id": id })).await);
    id
}

#[allow(clippy::too_many_arguments)]
async fn post_bill(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    vendor: Uuid,
    expense: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let draft = TestApp::ok(
        app.run(
            owner,
            company,
            "bill.create",
            json!({
                "contact_id": vendor,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{
                    "account_id": expense,
                    "description": "Supplies delivery",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                }],
            }),
        )
        .await,
    );
    let id = id_of(&draft, "bill");
    TestApp::ok(app.confirm(owner, company, "bill.post", json!({ "id": id })).await);
    id
}

async fn post_je(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    entry_date: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": entry_date,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ],
            }),
        )
        .await,
    );
    let id = id_of(&created, "journal_entry");
    TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": id })).await);
    id
}

async fn seed_connection(
    app: &TestApp,
    company: Uuid,
    name: &str,
    provider: Provider,
    status: ConnectionStatus,
    last_synced_at: Option<DateTime<Utc>>,
    last_error: Option<&str>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name,
            provider,
            status,
            external_ref: None,
            features: &BTreeMap::from([("feed".to_owned(), true)]),
        },
        app.now(),
    )
    .await
    .unwrap();
    if last_synced_at.is_some() || last_error.is_some() {
        sqlx::query("UPDATE connections SET last_synced_at = $2, last_error = $3 WHERE id = $1")
            .bind(conn.id)
            .bind(last_synced_at)
            .bind(last_error)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    conn.id
}

#[allow(clippy::too_many_arguments)]
async fn seed_feed(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    account_id: Option<Uuid>,
    name: &str,
    balance_cents: Option<Cents>,
    balance_as_of: Option<DateTime<Utc>>,
    balance_error: Option<&str>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let fa = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id,
            account_id,
            external_account_id: &format!("ext-{}", Uuid::new_v4()),
            name,
            mask: Some("4242"),
            kind: FeedAccountKind::Bank,
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE feed_accounts
         SET balance_cents = $2, balance_as_of = $3, balance_error = $4
         WHERE id = $1",
    )
    .bind(fa.id)
    .bind(balance_cents.map(|c| c.0))
    .bind(balance_as_of)
    .bind(balance_error)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    fa.id
}

async fn seed_pending_txn(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    feed_account_id: Uuid,
    posted_on: NaiveDate,
    amount_cents: Cents,
    description: &str,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let ext = format!("txn-{}", Uuid::new_v4());
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id,
            feed_account_id,
            external_id: &ext,
            posted_on,
            description: Some(description),
            amount: amount_cents,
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

#[tokio::test]
async fn empty_company_and_future_as_of_refused() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 15, 12));
    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;

    let report = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(report["items"].as_array().unwrap().len(), 0);
    assert_eq!(report["summary"]["critical_count"], 0);
    assert_eq!(report["summary"]["warning_count"], 0);
    assert_eq!(report["summary"]["info_count"], 0);
    assert_eq!(report["summary"]["total_count"], 0);
    assert_eq!(report["meta"]["schema_version"], 2);
    assert_eq!(report["meta"]["as_of"], "2026-07-15");

    // Future as_of refused on report.exceptions, health_digest, trends, process_insights, and snapshot capture
    for cmd in [
        "report.exceptions",
        "report.health_digest",
        "report.exception_trends",
        "report.process_insights",
        "health_snapshot.capture",
    ] {
        let err = code(app.run(&owner, fx.company, cmd, json!({ "as_of": "2026-07-16" })).await);
        assert_eq!(err, "future_date", "{cmd} must refuse future as_of");
    }
}

#[tokio::test]
async fn core_exception_categories_severities_grouping_and_sorting() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 15, 12));
    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;

    let cust_critical = create_contact(&app, &owner, fx.company, "Northwind LLC", "customer").await;
    let cust_warning = create_contact(&app, &owner, fx.company, "Harbor Supply", "customer").await;
    let vendor = create_contact(&app, &owner, fx.company, "Metro Dumpster", "vendor").await;

    // 1. Overdue AR > 30 days -> critical (45 days)
    post_invoice(
        &app,
        &owner,
        fx.company,
        cust_critical,
        50_000,
        "2026-05-01",
        "2026-05-31",
    )
    .await;

    // 2. Overdue AR <= 30 days -> warning, grouped per customer (2 invoices totaling $300)
    post_invoice(
        &app,
        &owner,
        fx.company,
        cust_warning,
        10_000,
        "2026-06-25",
        "2026-07-05",
    )
    .await;
    post_invoice(
        &app,
        &owner,
        fx.company,
        cust_warning,
        20_000,
        "2026-06-28",
        "2026-07-10",
    )
    .await;

    // 3. Overdue bill -> critical (5 days overdue)
    let overdue_bill_id = post_bill(
        &app,
        &owner,
        fx.company,
        vendor,
        fx.expense,
        30_000,
        "2026-06-20",
        "2026-07-10",
    )
    .await;

    // 4. Bill due soon (within 7 days) -> warning
    let soon_bill_id = post_bill(
        &app,
        &owner,
        fx.company,
        vendor,
        fx.expense,
        15_000,
        "2026-07-01",
        "2026-07-18",
    )
    .await;

    // 5. Pending bank transactions grouped by feed account -> info
    let conn = seed_connection(
        &app,
        fx.company,
        "Checking Feed",
        Provider::StripeFc,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 15, 10)),
        None,
    )
    .await;
    let feed = seed_feed(&app, fx.company, conn, Some(fx.bank), "Checking 4242", None, None, None).await;
    seed_pending_txn(
        &app,
        fx.company,
        conn,
        feed,
        d(2026, 7, 14),
        Cents(-4_500),
        "Summit Office Supply",
    )
    .await;
    seed_pending_txn(
        &app,
        fx.company,
        conn,
        feed,
        d(2026, 7, 15),
        Cents(-2_500),
        "Cloud Hosting",
    )
    .await;

    // 6. Stale draft journal entry (> 3 days old) vs recent draft
    app.set_now(ts(2026, 7, 10, 12));
    let stale_draft = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "journal.create",
                json!({
                    "entry_date": "2026-07-10",
                    "lines": [
                        { "account_id": fx.expense, "side": "debit", "amount": 1_000 },
                        { "account_id": fx.bank, "side": "credit", "amount": 1_000 },
                    ]
                }),
            )
            .await,
        ),
        "journal_entry",
    );
    app.set_now(ts(2026, 7, 15, 12));
    let recent_draft = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "journal.create",
                json!({
                    "entry_date": "2026-07-15",
                    "lines": [
                        { "account_id": fx.expense, "side": "debit", "amount": 1_000 },
                        { "account_id": fx.bank, "side": "credit", "amount": 1_000 },
                    ]
                }),
            )
            .await,
        ),
        "journal_entry",
    );

    // 7. Overdue scheduled invoice (active billing plan with pending scheduled invoice <= today)
    let plan_created = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "billing_plan.create",
            json!({
                "contact_id": cust_warning,
                "name": "Monthly Maintenance",
                "effective_start": "2026-07-01",
                "currency": "USD",
                "revenue_account_id": fx.revenue,
                "due_mode": "net_terms",
                "net_terms_days": 15,
                "schedule_horizon_months": 1,
                "auto_post_due_invoices": false,
                "segments": [{
                    "line_description": "Monthly maintenance",
                    "amount_cents": 75_000,
                    "frequency": "monthly",
                    "start_date": "2026-07-01",
                    "billing_day": 10
                }]
            }),
        )
        .await,
    );
    let plan_id = id_of(&plan_created, "billing_plan");
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "billing_plan.generate_schedule",
            json!({ "id": plan_id }),
        )
        .await,
    );

    // 8. Overdue scheduled recurring journal entry
    TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "recurring.create",
            json!({
                "name": "Monthly Rent Accrual",
                "frequency": "monthly",
                "posting_day": 12,
                "start_date": "2026-07-01",
                "schedule_horizon_months": 1,
                "lines": [
                    { "account_id": fx.expense, "side": "debit", "amount": 120_000 },
                    { "account_id": fx.ap, "side": "credit", "amount": 120_000 },
                ]
            }),
        )
        .await,
    );

    // 9. Out-of-sync fixed asset (active depreciable asset placed in service 2026-05-01, no depreciation posted)
    let asset = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "fixed_asset.create",
                json!({
                    "name": "CNC Router",
                    "category": "equipment",
                    "acquisition_source": "cash",
                    "cost_minor": 120_000,
                    "salvage_value_minor": 0,
                    "life_months": 12,
                    "depreciation_method": "straight_line",
                    "placed_in_service_date": "2026-05-01",
                    "asset_account_id": fx.equipment,
                    "accum_depr_account_id": fx.accum_depr,
                    "expense_account_id": fx.depr_expense
                }),
            )
            .await,
        ),
        "fixed_asset",
    );
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company,
            "fixed_asset.activate",
            json!({ "id": asset, "payment_account_id": fx.bank }),
        )
        .await,
    );

    // 10. Invalidated reconciliation (complete a reconciliation, then post a backdated entry to invalidate it)
    let recon_je = post_je(&app, &owner, fx.company, "2026-06-15", fx.bank, fx.revenue, 500_000).await;
    let periods_resp = TestApp::ok(app.run(&owner, fx.company, "period.list", empty()).await);
    let june_period_id = periods_resp["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-06-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let recon_created = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "reconciliation.create",
            json!({
                "account_id": fx.bank,
                "period_id": june_period_id,
                "start_date": "2026-06-01",
                "end_date": "2026-06-30",
                "ending_balance_cents": 380_000, // 500_000 deposit - 120_000 CNC Router purchase on 2026-05-01
            }),
        )
        .await,
    );
    let recon_id = id_of(&recon_created, "reconciliation");
    let recon_detail = TestApp::ok(
        app.run(&owner, fx.company, "reconciliation.get", json!({ "id": recon_id }))
            .await,
    );
    for line in recon_detail["uncleared_lines"].as_array().unwrap() {
        let line_id = line["id"].as_str().unwrap();
        TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "reconciliation.toggle_line",
                json!({ "id": recon_id, "journal_line_id": line_id }),
            )
            .await,
        );
    }
    TestApp::ok(
        app.run(&owner, fx.company, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );
    // Reverse the cleared June JE to invalidate the completed reconciliation
    TestApp::ok(
        app.confirm(&owner, fx.company, "journal.reverse", json!({ "id": recon_je }))
            .await,
    );

    let report = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    let items = report["items"].as_array().unwrap();

    // Check overdue_ar grouping & severity
    let ar_items: Vec<&Value> = items.iter().filter(|i| i["category"] == "overdue_ar").collect();
    assert_eq!(ar_items.len(), 2);
    let ar_crit = ar_items
        .iter()
        .find(|i| i["resource_id"] == cust_critical.to_string())
        .unwrap();
    assert_eq!(ar_crit["severity"], "critical");
    assert_eq!(ar_crit["amount_cents"], 50_000);
    assert_eq!(ar_crit["age_days"], 45);

    let ar_warn = ar_items
        .iter()
        .find(|i| i["resource_id"] == cust_warning.to_string())
        .unwrap();
    assert_eq!(ar_warn["severity"], "warning");
    assert_eq!(ar_warn["count"], 2);
    assert_eq!(ar_warn["amount_cents"], 30_000);

    // Check bills
    let ob = items
        .iter()
        .find(|i| i["category"] == "overdue_bills" && i["resource_id"] == overdue_bill_id.to_string())
        .unwrap();
    assert_eq!(ob["severity"], "critical");
    assert_eq!(ob["age_days"], 5);
    assert_eq!(ob["amount_cents"], 30_000);

    let bs = items
        .iter()
        .find(|i| i["category"] == "bills_due_soon" && i["resource_id"] == soon_bill_id.to_string())
        .unwrap();
    assert_eq!(bs["severity"], "warning");
    assert_eq!(bs["amount_cents"], 15_000);

    // Check pending bank txn grouped by feed
    let pb = items.iter().find(|i| i["category"] == "pending_bank_txn").unwrap();
    assert_eq!(pb["severity"], "info");
    assert_eq!(pb["count"], 2);
    assert_eq!(pb["resource_id"], feed.to_string());

    // Check stale draft included and recent draft excluded
    let drafts: Vec<&Value> = items
        .iter()
        .filter(|i| i["category"] == "draft_journal_entries")
        .collect();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0]["resource_id"], stale_draft.to_string());
    assert_ne!(drafts[0]["resource_id"], recent_draft.to_string());
    assert_eq!(drafts[0]["severity"], "info");

    // Check overdue scheduled invoice & entry
    let si = items
        .iter()
        .find(|i| i["category"] == "overdue_scheduled_invoices")
        .unwrap();
    assert_eq!(si["severity"], "warning");
    assert_eq!(si["amount_cents"], 75_000);

    let se = items
        .iter()
        .find(|i| i["category"] == "overdue_scheduled_entries")
        .unwrap();
    assert_eq!(se["severity"], "warning");

    // Check invalidated reconciliation
    let inv_rec = items
        .iter()
        .find(|i| i["category"] == "invalidated_reconciliations")
        .unwrap();
    assert_eq!(inv_rec["severity"], "critical");
    assert_eq!(inv_rec["resource_id"], recon_id.to_string());

    // Check out-of-sync asset
    let oos = items.iter().find(|i| i["category"] == "out_of_sync_assets").unwrap();
    assert_eq!(oos["severity"], "warning");
    assert_eq!(oos["resource_id"], asset.to_string());
    assert_eq!(oos["amount_cents"], 120_000);

    // Verify sorting: critical before warning before info, and guidance populated
    let rank = |s: &str| match s {
        "critical" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 99,
    };
    let ranks: Vec<i32> = items.iter().map(|i| rank(i["severity"].as_str().unwrap())).collect();
    let mut sorted = ranks.clone();
    sorted.sort();
    assert_eq!(ranks, sorted);

    for item in items {
        assert!(!item["why"].as_str().unwrap().is_empty());
        assert!(!item["next_step"].as_str().unwrap().is_empty());
        assert!(!item["suggested_actions"].as_array().unwrap().is_empty());
    }

    // Verify summary counts match
    let c = items.iter().filter(|i| i["severity"] == "critical").count() as i64;
    let w = items.iter().filter(|i| i["severity"] == "warning").count() as i64;
    let i_cnt = items.iter().filter(|i| i["severity"] == "info").count() as i64;
    assert_eq!(report["summary"]["critical_count"], c);
    assert_eq!(report["summary"]["warning_count"], w);
    assert_eq!(report["summary"]["info_count"], i_cnt);
    assert_eq!(report["summary"]["total_count"], c + w + i_cnt);
}

#[tokio::test]
async fn bank_balance_drift_balance_check_unavailable_and_disconnected_feed_severity() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 15, 12));
    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;

    post_je(&app, &owner, fx.company, "2026-07-10", fx.bank, fx.revenue, 100_000).await;

    let conn_ok = seed_connection(
        &app,
        fx.company,
        "Primary Bank",
        Provider::StripeFc,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 15, 11)),
        None,
    )
    .await;
    let feed_drift = seed_feed(
        &app,
        fx.company,
        conn_ok,
        Some(fx.bank),
        "Checking ••1234",
        Some(Cents(82_000)),
        Some(ts(2026, 7, 15, 11)),
        None,
    )
    .await;

    // 1. Flags money moved in bank with nothing on books ($180 lower)
    let r1 = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    let drift_items: Vec<&Value> = r1["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "bank_balance_drift")
        .collect();
    assert_eq!(drift_items.len(), 1);
    assert_eq!(drift_items[0]["amount_cents"], 18_000);
    assert!(drift_items[0]["title"].as_str().unwrap().contains("-$180.00"));
    assert_eq!(drift_items[0]["resource_id"], feed_drift.to_string());

    // 2. Does not flag a gap that pending inbox rows already explain
    seed_pending_txn(
        &app,
        fx.company,
        conn_ok,
        feed_drift,
        d(2026, 7, 14),
        Cents(-18_000),
        "Pending vendor charge",
    )
    .await;
    let r2 = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert!(
        r2["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["category"] != "bank_balance_drift")
    );

    // 3. Stale balance (> 3 days old) is ignored
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query("UPDATE feed_accounts SET balance_cents = 50000, balance_as_of = $2 WHERE id = $1")
            .bind(feed_drift)
            .bind(ts(2026, 7, 5, 12))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let r3 = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert!(
        r3["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["category"] != "bank_balance_drift")
    );

    // 4. balance_check_unavailable: reported for mapped feed, ignored for unmapped feed
    let bank2 = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "account.create",
                json!({ "name": "Reserve Checking", "number": "1015", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        ),
        "account",
    );
    let mapped_unavail = seed_feed(
        &app,
        fx.company,
        conn_ok,
        Some(bank2),
        "Reserve Checking",
        None,
        None,
        Some(BALANCES_PERMISSION_MISSING),
    )
    .await;
    let _unmapped_unavail = seed_feed(
        &app,
        fx.company,
        conn_ok,
        None,
        "Unmapped Feed",
        None,
        None,
        Some(BALANCES_PERMISSION_MISSING),
    )
    .await;

    // 5. Disconnected feed: broken -> critical, stale -> warning
    let broken_conn = seed_connection(
        &app,
        fx.company,
        "Broken Stripe Feed",
        Provider::StripeBalance,
        ConnectionStatus::Error,
        Some(ts(2026, 7, 5, 12)),
        Some("fetch failed"),
    )
    .await;
    let stale_conn = seed_connection(
        &app,
        fx.company,
        "Stale Mercury Feed",
        Provider::Mercury,
        ConnectionStatus::Active,
        Some(ts(2026, 6, 15, 12)),
        None,
    )
    .await;

    let r4 = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    let items = r4["items"].as_array().unwrap();

    let unavail: Vec<&Value> = items
        .iter()
        .filter(|i| i["category"] == "balance_check_unavailable")
        .collect();
    assert_eq!(unavail.len(), 1);
    assert_eq!(unavail[0]["resource_id"], mapped_unavail.to_string());
    assert_eq!(unavail[0]["severity"], "warning");
    assert!(
        unavail[0]["title"]
            .as_str()
            .unwrap()
            .contains("can't be checked against the bank balance")
    );
    assert!(
        unavail[0]["next_step"]
            .as_str()
            .unwrap()
            .contains("grant the balances permission")
    );

    let broken = items
        .iter()
        .find(|i| i["category"] == "disconnected_feed" && i["resource_id"] == broken_conn.to_string())
        .unwrap();
    assert_eq!(broken["severity"], "critical");

    let stale = items
        .iter()
        .find(|i| i["category"] == "disconnected_feed" && i["resource_id"] == stale_conn.to_string())
        .unwrap();
    assert_eq!(stale["severity"], "warning");
}

#[tokio::test]
async fn dismissals_snooze_reason_requirements_permissions_and_events() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 15, 12));
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let fx = setup_company(&app, &owner).await;
    app.grant(fx.company, &viewer, Role::Viewer).await;

    let vendor = create_contact(&app, &owner, fx.company, "Cedar Logistics", "vendor").await;
    let bill_id = post_bill(
        &app,
        &owner,
        fx.company,
        vendor,
        fx.expense,
        25_000,
        "2026-06-20",
        "2026-07-10",
    )
    .await;

    // Viewer can read exceptions and list dismissals, but cannot create/delete or capture snapshot
    TestApp::ok(app.run(&viewer, fx.company, "report.exceptions", empty()).await);
    TestApp::ok(app.run(&viewer, fx.company, "exception_dismissal.list", empty()).await);
    assert_eq!(
        code(
            app.run(
                &viewer,
                fx.company,
                "exception_dismissal.create",
                json!({ "category": "overdue_bills", "action": "snoozed" }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&viewer, fx.company, "health_snapshot.capture", empty()).await),
        "forbidden"
    );

    // Reason required when dismissing invalidated_reconciliations or out_of_sync_assets
    for cat in ["invalidated_reconciliations", "out_of_sync_assets"] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    fx.company,
                    "exception_dismissal.create",
                    json!({ "category": cat, "action": "dismissed" }),
                )
                .await
            ),
            "reason_required"
        );
        // Succeeds with a reason
        let ok = TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "exception_dismissal.create",
                json!({ "category": cat, "action": "dismissed", "reason": "Verified against statement" }),
            )
            .await,
        );
        let del_id = id_of(&ok, "dismissal");
        TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "exception_dismissal.delete",
                json!({ "id": del_id }),
            )
            .await,
        );
    }

    // Snooze the overdue bill (defaults to 7 days -> 2026-07-22)
    let snoozed = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "exception_dismissal.create",
            json!({
                "category": "overdue_bills",
                "resource_type": "bill",
                "resource_id": bill_id,
                "action": "snoozed",
            }),
        )
        .await,
    );
    assert_eq!(snoozed["dismissal"]["snooze_until"], "2026-07-22");
    assert_eq!(snoozed["created"], true);
    assert!(!snoozed["event_ids"].as_array().unwrap().is_empty());
    let dismissal_id = id_of(&snoozed, "dismissal");

    // Item is hidden while snooze is active
    let hidden = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(hidden["summary"]["total_count"], 0);

    // Active dismissal appears in list
    let listed = TestApp::ok(app.run(&owner, fx.company, "exception_dismissal.list", empty()).await);
    assert_eq!(listed["dismissals"].as_array().unwrap().len(), 1);

    // Advance clock past snooze_until (2026-07-23) -> item reappears & default list is empty
    app.set_now(ts(2026, 7, 23, 12));
    let expired_q = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(expired_q["summary"]["total_count"], 1);

    let active_list = TestApp::ok(app.run(&owner, fx.company, "exception_dismissal.list", empty()).await);
    assert_eq!(active_list["dismissals"].as_array().unwrap().len(), 0);
    let all_list = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "exception_dismissal.list",
            json!({ "include_expired": true }),
        )
        .await,
    );
    assert_eq!(all_list["dismissals"].as_array().unwrap().len(), 1);

    // Upsert same key to permanent dismissal -> hides again
    let perm = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "exception_dismissal.create",
            json!({
                "category": "overdue_bills",
                "resource_type": "bill",
                "resource_id": bill_id,
                "action": "dismissed",
                "reason": "Disputed with vendor",
            }),
        )
        .await,
    );
    assert_eq!(perm["created"], false);
    assert_eq!(id_of(&perm, "dismissal"), dismissal_id);
    let hidden2 = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(hidden2["summary"]["total_count"], 0);

    // Delete re-shows item
    let del = TestApp::ok(
        app.run(
            &owner,
            fx.company,
            "exception_dismissal.delete",
            json!({ "id": dismissal_id }),
        )
        .await,
    );
    assert_eq!(del["deleted"], true);
    let shown = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(shown["summary"]["total_count"], 1);
}

#[tokio::test]
async fn sightings_health_digest_snapshot_capture_and_background_worker() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 15, 12));
    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;
    let fx2 = setup_company(&app, &owner).await;

    let vendor = create_contact(&app, &owner, fx.company, "Pinecrest Tools", "vendor").await;
    post_bill(
        &app,
        &owner,
        fx.company,
        vendor,
        fx.expense,
        40_000,
        "2026-06-20",
        "2026-07-10",
    )
    .await;

    // Pure reads (`report.exceptions` & `report.health_digest`) MUST NOT write snapshots or sightings
    let r_before = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert!(r_before["items"][0]["first_seen_at"].is_null());

    let digest_before = TestApp::ok(app.run(&owner, fx.company, "report.health_digest", empty()).await);
    assert_eq!(digest_before["health_score"], 85); // 100 - 15*1
    assert_eq!(digest_before["drivers"].as_array().unwrap().len(), 1);
    assert_eq!(digest_before["health_timeline"].as_array().unwrap().len(), 0);

    let snaps_before = TestApp::ok(app.run(&owner, fx.company, "health_snapshot.list", empty()).await);
    assert_eq!(snaps_before["snapshots"].as_array().unwrap().len(), 0);

    // Capture snapshot explicitly -> creates snapshot AND records sightings
    let cap1 = TestApp::ok(app.run(&owner, fx.company, "health_snapshot.capture", empty()).await);
    assert_eq!(cap1["created"], true);
    assert_eq!(cap1["sightings_recorded"], 1);
    assert_eq!(cap1["snapshot"]["health_score"], 85);
    assert_eq!(cap1["snapshot"]["snapshot_date"], "2026-07-15");

    // Re-running capture on same day is idempotent (1 row, updated)
    let cap2 = TestApp::ok(app.run(&owner, fx.company, "health_snapshot.capture", empty()).await);
    assert_eq!(cap2["created"], false);
    assert_eq!(cap2["snapshot"]["id"], cap1["snapshot"]["id"]);

    // Advance 3 days -> sighting age is 3 days on read; worker captures next day for both companies
    app.set_now(ts(2026, 7, 18, 12));
    let r_after = TestApp::ok(app.run(&owner, fx.company, "report.exceptions", empty()).await);
    assert_eq!(r_after["items"][0]["exception_age_days"], 3);

    let pass1 = capture_snapshots_all_companies(&app.state).await.unwrap();
    assert!(pass1.companies_captured >= 2);
    assert_eq!(pass1.companies_failed, 0);

    // Repeating worker on the same day skips companies that already have today's snapshot
    let pass2 = capture_snapshots_all_companies(&app.state).await.unwrap();
    assert_eq!(pass2.companies_examined, 0);

    // RLS isolation: company 2 has score 100 and never sees company 1's exceptions
    let r_c2 = TestApp::ok(app.run(&owner, fx2.company, "report.health_digest", empty()).await);
    assert_eq!(r_c2["health_score"], 100);
    assert_eq!(r_c2["summary"]["total_count"], 0);
}

#[tokio::test]
async fn exception_trends_and_process_insights_match_rails_specs() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(ts(2026, 7, 20, 12));
    let owner = app.person("Owner").await;
    let fx = setup_company(&app, &owner).await;

    // Empty state
    let empty_trends = TestApp::ok(app.run(&owner, fx.company, "report.exception_trends", empty()).await);
    assert!(empty_trends["health_timeline"].as_array().unwrap().is_empty());
    assert!(empty_trends["category_trends"].as_array().unwrap().is_empty());
    assert_eq!(empty_trends["summary"]["direction"], "unknown");

    let empty_insights = TestApp::ok(app.run(&owner, fx.company, "report.process_insights", empty()).await);
    assert!(empty_insights["most_common_issues"].as_array().unwrap().is_empty());
    assert!(empty_insights["resolution_velocity"].as_array().unwrap().is_empty());
    assert!(
        empty_insights["repeat_offender_categories"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        empty_insights["unresolved_dollar_drivers"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Out-of-range days rejected
    assert_eq!(
        code(
            app.run(&owner, fx.company, "report.exception_trends", json!({ "days": 3 }))
                .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(&owner, fx.company, "report.process_insights", json!({ "days": 120 }))
                .await
        ),
        "invalid_input"
    );

    // Seed 10 days of snapshots with improving health + 3-day rising pending_bank_txn on last 3 days
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        let today = d(2026, 7, 20);
        for i in 0..10i64 {
            let date = today - Duration::days(9 - i);
            let critical = (3 - (i as i32 / 3)).max(0);
            let warning = (5 - (i as i32 / 2)).max(0);
            let pending = match i {
                7 => 1,
                8 => 2,
                9 => 4,
                _ => 1,
            };
            let mut cats = BTreeMap::new();
            cats.insert("overdue_ar".to_owned(), critical);
            cats.insert("overdue_bills".to_owned(), warning);
            cats.insert("pending_bank_txn".to_owned(), pending);
            if i > 3 {
                cats.insert("draft_journal_entries".to_owned(), 1);
            }
            let snap = HealthSnapshotData {
                snapshot_date: date,
                health_score: compute_health_score(critical, warning, pending),
                critical_count: critical,
                warning_count: warning,
                info_count: pending,
                total_count: critical + warning + pending,
                category_counts: cats,
                overdue_ar_total_cents: Cents(i64::from(critical) * 10_000),
            };
            store_exc::upsert_health_snapshot(&mut tx, fx.company, &snap, app.now())
                .await
                .unwrap();
        }

        // Seed resolved sightings (last_seen > 2 days ago) and an active sighting
        store_exc::import_sighting(
            &mut tx,
            fx.company,
            visibooks_store::new_id(),
            &ImportSighting {
                category: "overdue_bills",
                resource_type: Some("bill"),
                resource_id: Some(Uuid::new_v4()),
                first_seen_at: ts(2026, 7, 10, 12),
                last_seen_at: ts(2026, 7, 15, 12),
                created_at: ts(2026, 7, 10, 12),
                updated_at: ts(2026, 7, 15, 12),
            },
        )
        .await
        .unwrap();
        store_exc::import_sighting(
            &mut tx,
            fx.company,
            visibooks_store::new_id(),
            &ImportSighting {
                category: "overdue_bills",
                resource_type: Some("bill"),
                resource_id: Some(Uuid::new_v4()),
                first_seen_at: ts(2026, 7, 12, 12),
                last_seen_at: ts(2026, 7, 16, 12),
                created_at: ts(2026, 7, 12, 12),
                updated_at: ts(2026, 7, 16, 12),
            },
        )
        .await
        .unwrap();
        store_exc::import_sighting(
            &mut tx,
            fx.company,
            visibooks_store::new_id(),
            &ImportSighting {
                category: "pending_bank_txn",
                resource_type: Some("feed_account"),
                resource_id: Some(Uuid::new_v4()),
                first_seen_at: ts(2026, 7, 5, 12),
                last_seen_at: ts(2026, 7, 20, 12),
                created_at: ts(2026, 7, 5, 12),
                updated_at: ts(2026, 7, 20, 12),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Add current overdue AR invoices to verify unresolved_dollar_drivers
    let cust = create_contact(&app, &owner, fx.company, "Summit Builders", "customer").await;
    post_invoice(&app, &owner, fx.company, cust, 50_000, "2026-05-01", "2026-06-01").await;
    post_invoice(&app, &owner, fx.company, cust, 25_000, "2026-06-20", "2026-07-10").await;

    let trends = TestApp::ok(
        app.run(&owner, fx.company, "report.exception_trends", json!({ "days": 30 }))
            .await,
    );
    assert_eq!(trends["health_timeline"].as_array().unwrap().len(), 10);
    assert_eq!(trends["summary"]["direction"], "improving");
    assert!(trends["summary"]["biggest_driver"].is_object());
    assert!(trends["summary"]["message"].as_str().unwrap().len() > 10);
    assert!(trends["digest"].is_object());

    // Early warning caught pending_bank_txn rising [1, 2, 4]
    let warnings = trends["early_warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["category"], "pending_bank_txn");
    assert_eq!(warnings[0]["delta"], 3);
    assert_eq!(warnings[0]["trend"], json!([1, 2, 4]));

    // Repeat offenders sorted by duration descending (15 days first)
    let offenders = trends["repeat_offenders"].as_array().unwrap();
    assert_eq!(offenders.len(), 3);
    assert!(offenders[0]["duration_days"].as_i64().unwrap() >= offenders[1]["duration_days"].as_i64().unwrap());

    // Process insights
    let insights = TestApp::ok(
        app.run(&owner, fx.company, "report.process_insights", json!({ "days": 30 }))
            .await,
    );
    assert!(insights["most_common_issues"].as_array().unwrap().len() <= 5);
    let draft_repeat = insights["repeat_offender_categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["category"] == "draft_journal_entries")
        .unwrap();
    assert_eq!(draft_repeat["days_present"], 6);
    assert_eq!(draft_repeat["persistence_pct"], 60.0);

    // Resolution velocity includes resolved overdue_bills (avg 4.5 days) and excludes still-active pending_bank_txn
    let vel = insights["resolution_velocity"].as_array().unwrap();
    assert_eq!(vel.len(), 1);
    assert_eq!(vel[0]["category"], "overdue_bills");
    assert_eq!(vel[0]["resolved_count"], 2);
    assert_eq!(vel[0]["avg_resolution_days"], 4.5);
    assert_eq!(vel[0]["min_days"], 4);
    assert_eq!(vel[0]["max_days"], 5);
    assert_eq!(vel[0]["median_days"], 4.5);

    // Unresolved dollar drivers sums grouped AR ($750)
    let ar_driver = insights["unresolved_dollar_drivers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["category"] == "overdue_ar")
        .unwrap();
    assert_eq!(ar_driver["total_cents"], 75_000);
    assert_eq!(ar_driver["count"], 1);

    // Custom days parameter honored
    let short_insights = TestApp::ok(
        app.run(&owner, fx.company, "report.process_insights", json!({ "days": 7 }))
            .await,
    );
    assert_eq!(short_insights["meta"]["period_days"], 7);

    // Verify SEAM(#126) weekly health digest helper produces structured payload without sending email
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let weekly = visibooks_server::commands::exceptions::build_weekly_health_digest_for_company(
        &mut tx,
        fx.company,
        "Northwind LLC",
        app.now(),
    )
    .await
    .unwrap();
    tx.rollback().await.ok();
    assert_eq!(weekly.company_name, "Northwind LLC");
    assert_eq!(weekly.health_score, 85); // 1 critical overdue_ar customer
    assert!(weekly.subject_line.starts_with("Books Health Weekly: 85, "));
    assert!(!weekly.suggested_actions.is_empty());
}
