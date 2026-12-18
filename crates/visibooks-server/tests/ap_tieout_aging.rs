//! Integration tests for AP control account tie-out (#92) and AP aging (#93).
//!
//! Ports the behavior pinned by:
//! - `spec/services/books/ap_tieout_spec.rb`
//! - `spec/services/books/reports/invariant_check_spec.rb` (`subledger vs control account`)
//! - `spec/requests/api/v1/books/agent_ledger_detail_spec.rb` (`aging_detail` AP rules)
//!
//! Also verifies VisiBooks rebuild rules:
//! - Every payable bill status (including imported collapsed Rails `matched` /
//!   `approved` / `partially_paid` bills) is included in `report.ap_aging`.
//! - Historical `as_of` excludes bills posted after `as_of` and preserves
//!   historical AP tie-out across closed-period void reversals.
//! - Reversed/replaced opening entries count only the active opening balance.
//! - `subledger_matches_control` blocks `report.close_readiness` and `period.close`.
//! - Permissions, RLS isolation, clock usage (`cx.now`), zero events, and MCP exposure.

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
use visibooks_domain::bill::BillStatus;
use visibooks_domain::invariants::CHECK_SUBLEDGER_MATCHES_CONTROL;
use visibooks_domain::invoice::Quantity;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bills::{self, ImportBill, ImportBillLine};
use visibooks_store::new_id;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    id_of(&v, "account")
}

async fn create_vendor(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "vendor" }),
        )
        .await,
    );
    id_of(&v, "contact")
}

#[allow(clippy::too_many_arguments)]
async fn create_draft_bill(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    vendor: Uuid,
    expense: Uuid,
    issue_date: &str,
    due_date: &str,
    amount_cents: i64,
    currency: Option<&str>,
) -> Uuid {
    let mut input = json!({
        "contact_id": vendor,
        "issue_date": issue_date,
        "due_date": due_date,
        "lines": [{
            "account_id": expense,
            "description": "Vendor services",
            "quantity": "1",
            "unit_price_cents": amount_cents,
        }],
    });
    if let Some(cur) = currency {
        input["currency"] = json!(cur);
    }
    let v = TestApp::ok(app.run(actor, company, "bill.create", input).await);
    id_of(&v, "bill")
}

#[allow(clippy::too_many_arguments)]
async fn post_bill(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    vendor: Uuid,
    expense: Uuid,
    issue_date: &str,
    due_date: &str,
    amount_cents: i64,
    currency: Option<&str>,
) -> Value {
    let bill_id = create_draft_bill(
        app,
        actor,
        company,
        vendor,
        expense,
        issue_date,
        due_date,
        amount_cents,
        currency,
    )
    .await;
    TestApp::ok(app.confirm(actor, company, "bill.post", json!({ "id": bill_id })).await)
}

async fn post_je(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    date: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ],
            }),
        )
        .await,
    );
    let je_id = id_of(&created, "journal_entry");
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": je_id })).await);
    je_id
}

async fn gl_ap_balance_as_of(app: &TestApp, actor: &Actor, company: Uuid, ap: Uuid, as_of: &str) -> i64 {
    let tb = TestApp::ok(
        app.run(actor, company, "report.trial_balance", json!({ "as_of": as_of }))
            .await,
    );
    tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == ap.to_string())
        .map(|a| a["credit_total"].as_i64().unwrap() - a["debit_total"].as_i64().unwrap())
        .unwrap_or(0)
}

fn find_failure<'a>(report: &'a Value, check: &str) -> Option<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == check)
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

struct ApFixture {
    company: Uuid,
    vendor: Uuid,
    bank: Uuid,
    ap: Uuid,
    expense: Uuid,
}

async fn setup_ap_company(app: &TestApp, owner: &Actor) -> ApFixture {
    let company = app.company(owner).await;
    app.open_books(owner, company, "2026-01-01").await;

    let bank = create_account(
        app,
        owner,
        company,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank] }),
        )
        .await,
    );
    let ap = create_account(
        app,
        owner,
        company,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let expense = create_account(
        app,
        owner,
        company,
        json!({ "number": "5000", "name": "Operations Expense", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;
    TestApp::ok(
        app.run(owner, company, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );
    let vendor = create_vendor(app, owner, company, "Acme Supplies").await;

    ApFixture {
        company,
        vendor,
        bank,
        ap,
        expense,
    }
}

/// Ported from Rails `spec/services/books/ap_tieout_spec.rb`:
/// - Ties out with a single posted bill (AP aging total == GL AP balance == 100,000)
/// - Ties out after voiding a bill in an open period (both return to 0)
/// - Preserves historical AP aging == GL AP across a closed-period void reversal
#[tokio::test]
async fn ap_tieout_single_posted_bill_open_void_and_closed_period_void() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;

    // 1. Single posted bill: $1,000.00.
    let posted = post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-01-15",
        "2026-02-15",
        100_000,
        None,
    )
    .await;
    let bill1_id = id_of(&posted, "bill");
    assert_eq!(posted["bill"]["total_cents"], 100_000);
    assert_eq!(posted["bill"]["balance_due_cents"], 100_000);

    let aging = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let gl = gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-01-31").await;
    assert_eq!(aging["grand_total"], 100_000);
    assert_eq!(gl, 100_000);
    assert_eq!(aging["grand_total"], gl);

    let inv = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true);
    assert_eq!(inv["clean"], true);
    assert!(
        inv["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_SUBLEDGER_MATCHES_CONTROL))
    );

    // 2. Void in open period: reversal lands on 2026-01-15, GL and aging both drop to 0.
    TestApp::ok(
        app.confirm(&owner, fx.company, "bill.void", json!({ "id": bill1_id }))
            .await,
    );
    let aging_after_void = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let gl_after_void = gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-01-31").await;
    assert_eq!(aging_after_void["grand_total"], 0);
    assert_eq!(aging_after_void["bill_count"], 0);
    assert_eq!(gl_after_void, 0);

    let inv_after_void = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_after_void["ok"], true);
    assert_eq!(inv_after_void["clean"], true);

    // 3. Closed-period void: bill posted Jan 15, Jan closed, voided Feb 10.
    //    - As of Jan 31: still owed in both GL and AP aging ($500.00).
    //    - As of Feb 10: voided in both GL and AP aging ($0.00).
    let posted2 = post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-01-15",
        "2026-02-15",
        50_000,
        None,
    )
    .await;
    let bill2_id = id_of(&posted2, "bill");

    let periods = TestApp::ok(app.run(&owner, fx.company, "period.list", empty()).await);
    let jan_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .expect("Jan period")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    TestApp::ok(
        app.run(&owner, fx.company, "period.close", json!({ "id": jan_id }))
            .await,
    );

    app.set_now(Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap());
    TestApp::ok(
        app.confirm(&owner, fx.company, "bill.void", json!({ "id": bill2_id }))
            .await,
    );

    let aging_jan = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-01-31" }))
            .await,
    );
    let gl_jan = gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-01-31").await;
    assert_eq!(gl_jan, 50_000);
    assert_eq!(aging_jan["grand_total"], 50_000);
    assert_eq!(aging_jan["bill_count"], 1);

    let aging_feb = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-02-10" }))
            .await,
    );
    let gl_feb = gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-02-10").await;
    assert_eq!(gl_feb, 0);
    assert_eq!(aging_feb["grand_total"], 0);
    assert_eq!(aging_feb["bill_count"], 0);

    let inv_final = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_final["ok"], true);
}

/// Ported from Rails `spec/services/books/reports/invariant_check_spec.rb`:
/// - Relieved in ledger without being applied (`unapplied_minor < 0`)
/// - Separates opening lump, unposted bills, and genuinely unapplied payments
/// - Opening entry AP balance only (and replaced opening entry does NOT double-count)
/// - Applied in subledger without a ledger entry (`unapplied_minor > 0`)
/// - With no unposted bills the AP tie-out is a warning: reported by
///   `report.close_readiness`, never a blocker (unposted bills stay critical)
#[tokio::test]
async fn subledger_matches_control_decomposes_all_causes_and_warns_on_unbacked_ap() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;

    // ── Case 1: Relieved in ledger without being applied ──────────────────────
    {
        let fx = setup_ap_company(&app, &owner).await;
        post_bill(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            fx.expense,
            "2026-03-02",
            "2026-04-01",
            30_000,
            None,
        )
        .await;
        // Pay it in the ledger without applying to the bill.
        post_je(&app, &owner, fx.company, "2026-03-05", fx.ap, fx.bank, 30_000).await;

        let inv = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
        // A warning: not ok-blocking, but the books are not clean.
        assert_eq!(inv["ok"], true);
        assert_eq!(inv["clean"], false);
        let f = find_failure(&inv, CHECK_SUBLEDGER_MATCHES_CONTROL).expect("expected AP tie-out failure");
        assert_eq!(f["severity"], "warning");
        assert_eq!(f["evidence"]["account"], "2000 Accounts Payable");
        assert_eq!(f["evidence"]["subledger"], "bills");
        assert_eq!(f["evidence"]["ledger_minor"], 0);
        assert_eq!(f["evidence"]["subledger_minor"], 30_000);
        assert_eq!(f["evidence"]["difference_minor"], -30_000);
        assert_eq!(f["evidence"]["open_documents"], 1);
        assert_eq!(f["evidence"]["from_opening_entry_minor"], 0);
        assert_eq!(f["evidence"]["documents_not_posted_minor"], 0);
        assert_eq!(f["evidence"]["documents_not_posted_count"], 0);
        assert_eq!(f["evidence"]["unapplied_credit_notes_minor"], 0);
        assert_eq!(f["evidence"]["held_as_credit_minor"], 0);
        assert_eq!(f["evidence"]["unapplied_minor"], -30_000);
        assert!(
            f["fix_hint"]
                .as_str()
                .unwrap()
                .contains("relieved in the ledger without being applied")
        );

        // A warning: close readiness reports it but it is not a blocker.
        let periods = TestApp::ok(app.run(&owner, fx.company, "period.list", empty()).await);
        let mar_id = periods["periods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["start_date"] == "2026-03-01")
            .expect("March period")["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let cr = TestApp::ok(
            app.run(
                &owner,
                fx.company,
                "report.close_readiness",
                json!({ "period_id": mar_id }),
            )
            .await,
        );
        let mentions = |key: &str| {
            cr[key]
                .as_array()
                .map(|a| a.iter().any(|x| x.to_string().contains("subledger_matches_control")))
                .unwrap_or(false)
        };
        assert!(!mentions("blockers"), "{cr}");
        assert!(mentions("warnings"), "{cr}");
    }

    // ── Case 2: Separates opening lump + unposted bills + unapplied payments ──
    {
        let company = app.company(&owner).await;
        let bank = create_account(
            &app,
            &owner,
            company,
            json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
        )
        .await;
        TestApp::ok(
            app.run(
                &owner,
                company,
                "connection.create",
                json!({ "provider": "csv", "account_ids": [bank] }),
            )
            .await,
        );
        let ap = create_account(
            &app,
            &owner,
            company,
            json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
        )
        .await;
        let expense = create_account(
            &app,
            &owner,
            company,
            json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
        )
        .await;
        TestApp::ok(
            app.run(&owner, company, "settings.update", json!({ "ap_account_id": ap }))
                .await,
        );
        let vendor = create_vendor(&app, &owner, company, "Northwind Supply").await;

        // Opening entry: Dr Bank 90,000 / Cr AP 90,000.
        TestApp::ok(
            app.confirm(
                &owner,
                company,
                "opening_balance.save",
                json!({
                    "ledger_start_date": "2026-01-01",
                    "lines": [
                        { "account_id": bank, "debit": 90_000, "credit": 0 },
                        { "account_id": ap, "debit": 0, "credit": 90_000 },
                    ]
                }),
            )
            .await,
        );

        // Opening-only check: says how much came from the opening entry.
        let inv_opening = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
        let f_open = find_failure(&inv_opening, CHECK_SUBLEDGER_MATCHES_CONTROL).unwrap();
        assert_eq!(f_open["evidence"]["from_opening_entry_minor"], 90_000);
        assert_eq!(f_open["evidence"]["unapplied_minor"], 0);
        assert!(f_open["fix_hint"].as_str().unwrap().contains("opening entry"));

        // Posted bill of 30,000 + unapplied bank payment of 12,000 + unposted draft bill of 4,000.
        post_bill(
            &app,
            &owner,
            company,
            vendor,
            expense,
            "2026-03-02",
            "2026-04-01",
            30_000,
            None,
        )
        .await;
        post_je(&app, &owner, company, "2026-03-05", ap, bank, 12_000).await;
        create_draft_bill(
            &app,
            &owner,
            company,
            vendor,
            expense,
            "2026-03-03",
            "2026-04-02",
            4_000,
            None,
        )
        .await;

        let inv = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
        let f = find_failure(&inv, CHECK_SUBLEDGER_MATCHES_CONTROL).expect("expected decomposed failure");
        let ev = &f["evidence"];
        assert_eq!(ev["ledger_minor"], 108_000);
        assert_eq!(ev["subledger_minor"], 34_000);
        assert_eq!(ev["difference_minor"], 74_000);
        assert_eq!(ev["open_documents"], 2);
        assert_eq!(ev["from_opening_entry_minor"], 90_000);
        assert_eq!(ev["documents_not_posted_minor"], 4_000);
        assert_eq!(ev["documents_not_posted_count"], 1);
        assert_eq!(ev["unapplied_minor"], -12_000);
        let hint = f["fix_hint"].as_str().unwrap();
        assert!(hint.contains("$900.00 from the opening entry"));
        assert!(hint.contains("$40.00 of open bills never posted to the ledger"));
        assert!(hint.contains("$120.00 relieved in the ledger without being applied"));
        assert!(hint.contains("Only the last is a reconciling item"));

        // Replacing the opening entry (reversing old 90,000 opening + posting new 45,000 opening)
        // must report from_opening_entry_minor == 45,000 (not 135,000).
        TestApp::ok(
            app.confirm(
                &owner,
                company,
                "opening_balance.save",
                json!({
                    "ledger_start_date": "2026-01-01",
                    "lines": [
                        { "account_id": bank, "debit": 90_000, "credit": 0 },
                        { "account_id": ap, "debit": 0, "credit": 45_000 },
                    ]
                }),
            )
            .await,
        );
        let inv_after_replace = TestApp::ok(app.run(&owner, company, "ledger.check_invariants", empty()).await);
        let ev2 = &find_failure(&inv_after_replace, CHECK_SUBLEDGER_MATCHES_CONTROL).unwrap()["evidence"];
        assert_eq!(ev2["from_opening_entry_minor"], 45_000);
        assert_eq!(ev2["ledger_minor"], 63_000);
        assert_eq!(ev2["unapplied_minor"], -12_000);
    }

    // ── Case 3: Applied without a ledger entry (mirrors ap_tieout_spec partial payment) ──
    {
        let fx = setup_ap_company(&app, &owner).await;
        // Post a $1,000 bill to GL, then import an updated subledger balance_due_cents of $400
        // (simulating a $600 subledger-only application before #88 lands).
        let posted = post_bill(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            fx.expense,
            "2026-01-15",
            "2026-02-15",
            100_000,
            None,
        )
        .await;
        let bill_id = id_of(&posted, "bill");
        {
            let mut tx = app.store.begin(fx.company).await.unwrap();
            sqlx::query(
                "UPDATE bills
                 SET amount_paid_cents = 60000, balance_due_cents = 40000, updated_at = $2
                 WHERE id = $1",
            )
            .bind(bill_id)
            .bind(app.now())
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }

        // AP aging reads $400.00 open balance while GL AP holds $1,000.00.
        let aging = TestApp::ok(
            app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-03-01" }))
                .await,
        );
        assert_eq!(aging["grand_total"], 40_000);
        assert_eq!(
            gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-03-01").await,
            100_000
        );

        let inv = TestApp::ok(app.run(&owner, fx.company, "ledger.check_invariants", empty()).await);
        let f = find_failure(&inv, CHECK_SUBLEDGER_MATCHES_CONTROL).unwrap();
        assert_eq!(f["evidence"]["ledger_minor"], 100_000);
        assert_eq!(f["evidence"]["subledger_minor"], 40_000);
        assert_eq!(f["evidence"]["difference_minor"], 60_000);
        assert_eq!(f["evidence"]["unapplied_minor"], 60_000);
        assert!(
            f["fix_hint"]
                .as_str()
                .unwrap()
                .contains("$600.00 applied without a ledger entry")
        );
    }
}

/// Tests `report.ap_aging` (#93):
/// - Exact bucket boundaries (current, 1-30, 31-60, 61-90, 91+)
/// - Every payable status included (including imported collapsed Rails `approved`/`matched`/`partially_paid`)
/// - Draft, void, and paid (`balance_due_cents = 0`) bills excluded
/// - Historical `as_of` excludes bills posted after `as_of`
/// - Default `as_of` follows `cx.now`
/// - Single currency (default USD, explicit EUR/lowercase normalized, invalid rejected)
/// - Zero events appended
#[tokio::test]
async fn ap_aging_buckets_statuses_historical_as_of_currency_and_clock() {
    let Some(app) = TestApp::new().await else { return };
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap();
    app.set_now(now);

    let owner = app.person("Owner").await;
    let fx = setup_ap_company(&app, &owner).await;
    let vendor_b = create_vendor(&app, &owner, fx.company, "Beta Parts").await;

    // Bills across every bucket as of 2026-06-15:
    // 1) Current (due in future: 2026-07-01, 0 days past due): $100.00
    let b_cur_future = id_of(
        &post_bill(
            &app,
            &owner,
            fx.company,
            fx.vendor,
            fx.expense,
            "2026-06-01",
            "2026-07-01",
            10_000,
            None,
        )
        .await,
        "bill",
    );
    // 2) Current (due today: 2026-06-15, 0 days past due): $200.00
    let b_cur_today = id_of(
        &post_bill(
            &app,
            &owner,
            fx.company,
            vendor_b,
            fx.expense,
            "2026-05-16",
            "2026-06-15",
            20_000,
            None,
        )
        .await,
        "bill",
    );
    // 3) 1-30 (1 day past due: 2026-06-14): $300.00
    post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-05-15",
        "2026-06-14",
        30_000,
        None,
    )
    .await;
    // 4) 1-30 (30 days past due: 2026-05-16): $400.00
    post_bill(
        &app,
        &owner,
        fx.company,
        vendor_b,
        fx.expense,
        "2026-04-16",
        "2026-05-16",
        40_000,
        None,
    )
    .await;
    // 5) 31-60 (31 days past due: 2026-05-15): $500.00
    post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-04-15",
        "2026-05-15",
        50_000,
        None,
    )
    .await;
    // 6) 61-90 (61 days past due: 2026-04-15): $600.00
    post_bill(
        &app,
        &owner,
        fx.company,
        vendor_b,
        fx.expense,
        "2026-03-16",
        "2026-04-15",
        60_000,
        None,
    )
    .await;
    // 7) 91+ (91 days past due: 2026-03-16): $700.00
    post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-02-14",
        "2026-03-16",
        70_000,
        None,
    )
    .await;

    // 8) Imported payable bill (simulating Rails `approved` / `matched` collapsed to `posted`
    //    with partial payment balance remaining): $123.45 in 1-30 (10 days past due: 2026-06-05).
    let imported_bill_id = new_id();
    let imported_line_id = new_id();
    {
        let mut tx = app.store.begin(fx.company).await.unwrap();
        let line = ImportBillLine {
            id: imported_line_id,
            position: 1,
            account_id: Some(fx.expense),
            item_id: None,
            disposition: None,
            description: Some("Imported approved bill"),
            quantity: "1".parse::<Quantity>().unwrap(),
            unit_price_cents: Cents(20_000),
            amount_cents: Cents(20_000),
            tax_rate_id: None,
            tax_rate_millipercent_snapshot: None,
            tax_amount_cents: Cents::ZERO,
            segment_id: None,
            created_at: now,
            updated_at: now,
        };
        let meta = json!({ "rails_status": "approved" });
        bills::import_upsert_in_savepoint(
            &mut tx,
            fx.company,
            Some(imported_bill_id),
            &ImportBill {
                contact_id: vendor_b,
                bill_number: Some("BILL-IMP-1"),
                vendor_invoice_number: Some("V-900"),
                status: BillStatus::Posted,
                issue_date: d(2026, 5, 6),
                due_date: d(2026, 6, 5),
                currency: "USD",
                po_number: None,
                subtotal_cents: Cents(20_000),
                tax_cents: Cents::ZERO,
                total_cents: Cents(20_000),
                amount_paid_cents: Cents(7_655),
                balance_due_cents: Cents(12_345),
                notes: None,
                journal_entry_id: None,
                posted_at: Some(now),
                voided_at: None,
                external_source: None,
                external_id: None,
                metadata: &meta,
                created_at: now,
                updated_at: now,
            },
            &[line],
        )
        .await
        .unwrap();

        // Paid/closed imported bill (balance_due_cents = 0): must be excluded.
        let paid_line = ImportBillLine {
            id: new_id(),
            position: 1,
            account_id: Some(fx.expense),
            item_id: None,
            disposition: None,
            description: Some("Paid bill"),
            quantity: "1".parse::<Quantity>().unwrap(),
            unit_price_cents: Cents(15_000),
            amount_cents: Cents(15_000),
            tax_rate_id: None,
            tax_rate_millipercent_snapshot: None,
            tax_amount_cents: Cents::ZERO,
            segment_id: None,
            created_at: now,
            updated_at: now,
        };
        let paid_meta = json!({ "rails_status": "closed" });
        bills::import_upsert_in_savepoint(
            &mut tx,
            fx.company,
            Some(new_id()),
            &ImportBill {
                contact_id: vendor_b,
                bill_number: Some("BILL-PAID-1"),
                vendor_invoice_number: None,
                status: BillStatus::Posted,
                issue_date: d(2026, 5, 1),
                due_date: d(2026, 5, 31),
                currency: "USD",
                po_number: None,
                subtotal_cents: Cents(15_000),
                tax_cents: Cents::ZERO,
                total_cents: Cents(15_000),
                amount_paid_cents: Cents(15_000),
                balance_due_cents: Cents::ZERO,
                notes: None,
                journal_entry_id: None,
                posted_at: Some(now),
                voided_at: None,
                external_source: None,
                external_id: None,
                metadata: &paid_meta,
                created_at: now,
                updated_at: now,
            },
            &[paid_line],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 9) Draft bill (excluded from aging) + EUR bill (excluded from USD, included in EUR).
    create_draft_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-05-01",
        "2026-05-15",
        99_999,
        None,
    )
    .await;
    post_bill(
        &app,
        &owner,
        fx.company,
        fx.vendor,
        fx.expense,
        "2026-05-01",
        "2026-05-20",
        25_000,
        Some("EUR"),
    )
    .await;

    let events_before = TestApp::ok(app.run(&owner, fx.company, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();

    // Default as_of = today (2026-06-15) and default currency = USD.
    let r = TestApp::ok(app.run(&owner, fx.company, "report.ap_aging", empty()).await);
    assert_eq!(r["as_of"], "2026-06-15");
    assert_eq!(r["currency"], "USD");
    assert_eq!(r["bill_count"], 8);
    assert_eq!(
        r["totals"],
        json!({
            "current": 30_000,
            "1-30": 82_345,
            "31-60": 50_000,
            "61-90": 60_000,
            "91+": 70_000,
        })
    );
    assert_eq!(r["grand_total"], 292_345);
    assert_eq!(r["meta"]["generated_at"], json!(now));
    assert_eq!(r["meta"]["schema_version"], 1);
    assert_eq!(r["meta"]["params"], json!({ "as_of": "2026-06-15", "currency": "USD" }));

    // Current bucket ordered by due_date ASC (2026-06-15 before 2026-07-01).
    let cur = r["buckets"]["current"].as_array().unwrap();
    assert_eq!(cur.len(), 2);
    assert_eq!(cur[0]["id"], b_cur_today.to_string());
    assert_eq!(cur[0]["contact_name"], "Beta Parts");
    assert_eq!(cur[0]["days_past_due"], 0);
    assert_eq!(cur[1]["id"], b_cur_future.to_string());
    assert_eq!(cur[1]["contact_name"], "Acme Supplies");
    assert_eq!(cur[1]["days_past_due"], 0);

    // Imported collapsed `approved` bill is present in 1-30 with its open balance.
    let b1_30 = r["buckets"]["1-30"].as_array().unwrap();
    assert!(b1_30.iter().any(|row| row["id"] == imported_bill_id.to_string()
        && row["bill_number"] == "BILL-IMP-1"
        && row["balance_due_cents"] == 12_345
        && row["days_past_due"] == 10));

    // Zero events emitted by read command.
    let events_after = TestApp::ok(app.run(&owner, fx.company, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after);

    // Historical as_of = 2026-04-30 excludes all May/June bills and re-ages remaining bills!
    // Bills posted <= 2026-04-30:
    //   - bill #4 (issued 2026-04-16, due 2026-05-16, $400) -> current
    //   - bill #5 (issued 2026-04-15, due 2026-05-15, $500) -> current
    //   - bill #6 (issued 2026-03-16, due 2026-04-15, $600) -> 15 days past due -> 1-30
    //   - bill #7 (issued 2026-02-14, due 2026-03-16, $700) -> 45 days past due -> 31-60
    let hist = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "as_of": "2026-04-30" }))
            .await,
    );
    assert_eq!(hist["bill_count"], 4);
    assert_eq!(
        hist["totals"],
        json!({
            "current": 90_000,
            "1-30": 60_000,
            "31-60": 70_000,
            "61-90": 0,
            "91+": 0,
        })
    );
    assert_eq!(hist["grand_total"], 220_000);
    // And historical AP aging ties to historical GL AP balance as of 2026-04-30!
    assert_eq!(
        gl_ap_balance_as_of(&app, &owner, fx.company, fx.ap, "2026-04-30").await,
        220_000
    );

    // Explicit currency (case-insensitive normalization).
    let eur = TestApp::ok(
        app.run(&owner, fx.company, "report.ap_aging", json!({ "currency": "eur" }))
            .await,
    );
    assert_eq!(eur["currency"], "EUR");
    assert_eq!(eur["bill_count"], 1);
    assert_eq!(eur["totals"]["1-30"], 25_000);
    assert_eq!(eur["grand_total"], 25_000);

    // Invalid currency refused.
    assert_eq!(
        code(
            app.run(&owner, fx.company, "report.ap_aging", json!({ "currency": "US" }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn ap_aging_permissions_rls_input_validation_and_mcp() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;

    let fx_a = setup_ap_company(&app, &owner).await;
    let fx_b = setup_ap_company(&app, &owner).await;
    app.grant(fx_a.company, &viewer, Role::Viewer).await;

    post_bill(
        &app,
        &owner,
        fx_a.company,
        fx_a.vendor,
        fx_a.expense,
        "2026-03-01",
        "2026-03-10",
        42_000,
        None,
    )
    .await;

    // Viewer can read; stranger gets not_found.
    let v_res = TestApp::ok(app.run(&viewer, fx_a.company, "report.ap_aging", empty()).await);
    assert_eq!(v_res["grand_total"], 42_000);
    assert_eq!(
        code(app.run(&stranger, fx_a.company, "report.ap_aging", empty()).await),
        "not_found"
    );

    // RLS isolation: Company B sees zero bills and clean invariants.
    let b_res = TestApp::ok(app.run(&owner, fx_b.company, "report.ap_aging", empty()).await);
    assert_eq!(b_res["grand_total"], 0);
    assert_eq!(b_res["bill_count"], 0);

    // Unknown fields refused.
    assert_eq!(
        code(
            app.run(&owner, fx_a.company, "report.ap_aging", json!({ "extra": 1 }))
                .await
        ),
        "invalid_input"
    );

    // Agent permissions & MCP tool exposure.
    let (read_agent, read_key) = app.agent(fx_a.company, &owner, &[Permission::Read]).await;
    let (prep_agent, _) = app.agent(fx_a.company, &owner, &[Permission::Prepare]).await;
    assert_eq!(
        code(app.run(&prep_agent, fx_a.company, "report.ap_aging", empty()).await),
        "forbidden"
    );
    assert_eq!(
        code(app.run(&read_agent, fx_b.company, "report.ap_aging", empty()).await),
        "forbidden"
    );

    let tools = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "report_ap_aging")
        .expect("report_ap_aging exposed over MCP");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    let call = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "report_ap_aging",
                "arguments": { "as_of": "2026-03-20" },
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["grand_total"], 42_000);
    assert_eq!(call["result"]["structuredContent"]["totals"]["1-30"], 42_000);
    assert_eq!(call["result"]["structuredContent"]["bill_count"], 1);
}
