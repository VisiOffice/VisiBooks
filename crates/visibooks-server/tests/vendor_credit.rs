//! Integration tests for issue #91: vendor credit on account (overpayments
//! and duplicate payments), draw-down ordering, duplicate_of validation,
//! `vendors_hold_credit` invariant, AP control tie-out, and
//! agent surfaces (`contact.get`, `vendor_credit.*`, `vendor_payment.apply`,
//! and MCP `apply_vendor_payment`).
//!
//! Ported from Rails:
//! - `spec/services/books/vendor_credits_spec.rb`
//! - `spec/requests/api/v1/books/agent_apply_vendor_payment_spec.rb` (draw-down + duplicate shapes)
//! - `spec/requests/api/v1/books/agent_vendor_spec.rb` (credit_on_account)

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::invariants::{CHECK_SUBLEDGER_MATCHES_CONTROL, CHECK_VENDORS_HOLD_CREDIT};
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

fn id_of(v: &Value, key: &str) -> Uuid {
    Uuid::parse_str(v[key]["id"].as_str().unwrap()).unwrap()
}

struct Setup {
    owner: Actor,
    company: Uuid,
    bank: Uuid,
    ap: Uuid,
    expense: Uuid,
}

async fn setup_company(app: &TestApp) -> Setup {
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let bank = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "1010",
                    "name": "Checking",
                    "account_type": "asset",
                    "sub_type": "bank",
                }),
            )
            .await,
        ),
        "account",
    );
    let ap = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "2000",
                    "name": "Accounts Payable",
                    "account_type": "liability",
                    "sub_type": "accounts_payable",
                }),
            )
            .await,
        ),
        "account",
    );
    let expense = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "5100",
                    "name": "Hauling Expense",
                    "account_type": "expense",
                    "sub_type": "other_expense",
                }),
            )
            .await,
        ),
        "account",
    );

    TestApp::ok(
        app.run(&owner, company, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );

    Setup {
        owner,
        company,
        bank,
        ap,
        expense,
    }
}

async fn create_vendor(app: &TestApp, s: &Setup, name: &str) -> Uuid {
    id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "contact.create",
                json!({
                    "name": name,
                    "contact_type": "vendor",
                    "email": format!("ar@{}.example", name.to_lowercase().replace(' ', "-")),
                }),
            )
            .await,
        ),
        "contact",
    )
}

async fn posted_bill(app: &TestApp, s: &Setup, vendor: Uuid, cents: i64, invoice_no: &str) -> Uuid {
    let created = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "bill.create",
            json!({
                "contact_id": vendor,
                "vendor_invoice_number": invoice_no,
                "issue_date": "2026-07-02",
                "due_date": "2026-08-01",
                "lines": [
                    {
                        "description": "Service",
                        "quantity": "1",
                        "unit_price_cents": cents,
                        "account_id": s.expense,
                    }
                ],
            }),
        )
        .await,
    );
    let bill_id = id_of(&created, "bill");
    TestApp::ok(
        app.confirm(&s.owner, s.company, "bill.post", json!({ "id": bill_id }))
            .await,
    );
    bill_id
}

async fn record_payment(
    app: &TestApp,
    s: &Setup,
    vendor: Uuid,
    cents: i64,
    paid_at: &str,
    reference: Option<&str>,
    duplicate_of: Option<Uuid>,
) -> Uuid {
    let mut payload = json!({
        "contact_id": vendor,
        "paid_at": paid_at,
        "amount_cents": cents,
        "currency": "USD",
        "method": "other",
        "status": "confirmed",
    });
    if let Some(r) = reference {
        payload["payment_reference"] = json!(r);
    }
    if let Some(d) = duplicate_of {
        payload["duplicate_of_vendor_payment_id"] = json!(d);
    }
    id_of(
        &TestApp::ok(app.run(&s.owner, s.company, "vendor_payment.record", payload).await),
        "vendor_payment",
    )
}

async fn journal_entry_count(app: &TestApp, s: &Setup) -> usize {
    let list = TestApp::ok(app.run(&s.owner, s.company, "journal.list", empty()).await);
    list["journal_entries"].as_array().unwrap().len()
}

async fn post_je(app: &TestApp, s: &Setup, date: &str, debit: Uuid, credit: Uuid, amount: i64) -> Uuid {
    let created = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": "Bank feed payment to AP",
                "lines": [
                    { "account_id": debit, "side": "debit", "amount": amount },
                    { "account_id": credit, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let je_id = id_of(&created, "journal_entry");
    TestApp::ok(
        app.run(&s.owner, s.company, "journal.post", json!({ "id": je_id }))
            .await,
    );
    je_id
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

/// Ported from `spec/services/books/vendor_credits_spec.rb`:
/// availability (unapplied remainder, ignores void, zero when none),
/// oldest-first draw-down, stops at bill balance, combines multiple credits,
/// respects limit_cents, no-op when no credit, never touches ledger or emails.
#[tokio::test]
async fn vendor_credits_availability_and_draw_down_match_rails_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Alpha Waste").await;

    // 1. Zero when vendor holds nothing.
    let empty_list = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(empty_list["total_cents"], 0);
    assert_eq!(empty_list["credits"].as_array().unwrap().len(), 0);

    // 2. Counts only the unapplied part of a payment.
    let p1 = record_payment(&app, &s, vendor, 215_000, "2026-08-06", Some("PAY-1"), None).await;
    let b1 = posted_bill(&app, &s, vendor, 187_500, "INV-1001").await;
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": p1,
                "applications": [{ "bill_id": b1, "amount_cents": 187_500 }],
            }),
        )
        .await,
    );
    let avail = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(avail["total_cents"], 27_500);
    assert_eq!(avail["credits"][0]["unapplied_cents"], 27_500);

    // 3. Ignores voided payments.
    let p_void = record_payment(&app, &s, vendor, 50_000, "2026-08-01", None, None).await;
    TestApp::ok(
        app.confirm(&s.owner, s.company, "vendor_payment.void", json!({ "id": p_void }))
            .await,
    );
    let avail_after_void = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(avail_after_void["total_cents"], 27_500);

    // 4. Drawing down applies credit to a bill, reduces what is owed, and never touches the ledger.
    let b2 = posted_bill(&app, &s, vendor, 200_000, "INV-1002").await;
    let je_before = journal_entry_count(&app, &s).await;

    // Preview rolls back cleanly.
    let preview = TestApp::ok(
        app.preview(&s.owner, s.company, "vendor_credit.draw_down", json!({ "bill_id": b2 }))
            .await,
    );
    assert_eq!(preview["applied_cents"], 27_500);
    assert_eq!(preview["balance_before_cents"], 200_000);
    assert_eq!(preview["balance_after_cents"], 172_500);
    let b2_still_open = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": b2 })).await);
    assert_eq!(b2_still_open["bill"]["balance_due_cents"], 200_000);

    // Commit applies credit and never posts to ledger or emails.
    let dd = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_credit.draw_down", json!({ "bill_id": b2 }))
            .await,
    );
    assert_eq!(dd["applied_cents"], 27_500);
    assert_eq!(dd["balance_after_cents"], 172_500);
    assert_eq!(dd["remaining_credit_cents"], 0);
    assert_eq!(dd["posts_to_ledger"], false);
    assert_eq!(dd["notify_vendor"], false);
    assert_eq!(journal_entry_count(&app, &s).await, je_before);

    let b2_after = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": b2 })).await);
    assert_eq!(b2_after["bill"]["balance_due_cents"], 172_500);

    // 5. Does nothing (no_change) when there is no credit, leaving bill unchanged.
    assert_eq!(
        code(
            app.run(&s.owner, s.company, "vendor_credit.draw_down", json!({ "bill_id": b2 }),)
                .await
        ),
        "no_change"
    );
    let b2_unchanged = TestApp::ok(app.run(&s.owner, s.company, "bill.get", json!({ "id": b2 })).await);
    assert_eq!(b2_unchanged["bill"]["balance_due_cents"], 172_500);

    // 6. Stops at the bill's balance rather than over-applying.
    let vendor2 = create_vendor(&app, &s, "Bravo Logistics").await;
    record_payment(&app, &s, vendor2, 500_000, "2026-08-06", None, None).await;
    let b_v2 = posted_bill(&app, &s, vendor2, 200_000, "INV-2001").await;
    let dd_v2 = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.draw_down",
            json!({ "bill_id": b_v2 }),
        )
        .await,
    );
    assert_eq!(dd_v2["applied_cents"], 200_000);
    assert_eq!(dd_v2["balance_after_cents"], 0);
    assert_eq!(dd_v2["remaining_credit_cents"], 300_000);

    // 7. Spends the oldest credit first and respects limit_cents.
    let vendor3 = create_vendor(&app, &s, "Cedar Disposal").await;
    let old_credit = record_payment(&app, &s, vendor3, 30_000, "2026-05-01", Some("OLD"), None).await;
    let new_credit = record_payment(&app, &s, vendor3, 30_000, "2026-08-06", Some("NEW"), None).await;
    let b_v3 = posted_bill(&app, &s, vendor3, 30_000, "INV-3001").await;
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.draw_down",
            json!({ "bill_id": b_v3 }),
        )
        .await,
    );
    let old_after = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_payment.get", json!({ "id": old_credit }))
            .await,
    );
    let new_after = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_payment.get", json!({ "id": new_credit }))
            .await,
    );
    assert_eq!(old_after["vendor_payment"]["unapplied_cents"], 0);
    assert_eq!(new_after["vendor_payment"]["unapplied_cents"], 30_000);

    // 8. Combines several credits when one is not enough, and honors limit_cents.
    let vendor4 = create_vendor(&app, &s, "Delta Recycling").await;
    record_payment(&app, &s, vendor4, 20_000, "2026-05-01", None, None).await;
    record_payment(&app, &s, vendor4, 20_000, "2026-06-01", None, None).await;
    let b_v4 = posted_bill(&app, &s, vendor4, 35_000, "INV-4001").await;

    // First draw down capped by limit_cents = 15_000 (partially consumes oldest).
    let dd_lim = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.draw_down",
            json!({ "bill_id": b_v4, "limit_cents": 15_000 }),
        )
        .await,
    );
    assert_eq!(dd_lim["applied_cents"], 15_000);
    assert_eq!(dd_lim["balance_after_cents"], 20_000);

    // Combine two credits on a fresh bill for the full 35_000.
    let vendor5 = create_vendor(&app, &s, "Echo Freight").await;
    record_payment(&app, &s, vendor5, 20_000, "2026-05-01", None, None).await;
    record_payment(&app, &s, vendor5, 20_000, "2026-06-01", None, None).await;
    let b_v5 = posted_bill(&app, &s, vendor5, 35_000, "INV-5001").await;
    let je_before_v5 = journal_entry_count(&app, &s).await;
    let dd_v5 = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.draw_down",
            json!({ "bill_id": b_v5 }),
        )
        .await,
    );
    assert_eq!(dd_v5["applied_cents"], 35_000);
    assert_eq!(dd_v5["payments"].as_array().unwrap().len(), 2);
    assert_eq!(dd_v5["balance_after_cents"], 0);
    assert_eq!(dd_v5["remaining_credit_cents"], 5_000);
    assert_eq!(journal_entry_count(&app, &s).await, je_before_v5);
}

/// Validates `duplicate_of_vendor_payment_id` on `vendor_payment.record` and
/// `vendor_payment.update`: same vendor, not void, not itself.
#[tokio::test]
async fn duplicate_of_validation_enforces_same_vendor_not_void_not_self() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    let v1 = create_vendor(&app, &s, "Vendor One").await;
    let v2 = create_vendor(&app, &s, "Vendor Two").await;

    let vp1 = record_payment(&app, &s, v1, 10_000, "2026-07-01", Some("ORIG"), None).await;
    let vp_void = record_payment(&app, &s, v1, 10_000, "2026-07-02", Some("VOIDED"), None).await;
    TestApp::ok(
        app.confirm(&s.owner, s.company, "vendor_payment.void", json!({ "id": vp_void }))
            .await,
    );

    // Record: different vendor refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": v2,
                    "paid_at": "2026-07-05",
                    "amount_cents": 10_000,
                    "duplicate_of_vendor_payment_id": vp1,
                }),
            )
            .await
        ),
        "different_vendor"
    );

    // Record: void target refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": v1,
                    "paid_at": "2026-07-05",
                    "amount_cents": 10_000,
                    "duplicate_of_vendor_payment_id": vp_void,
                }),
            )
            .await
        ),
        "duplicate_of_void"
    );

    // Record: valid same-vendor non-void target succeeds.
    let vp2 = record_payment(&app, &s, v1, 10_000, "2026-07-05", Some("DUP"), Some(vp1)).await;

    // Update: self-reference refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.update",
                json!({ "id": vp2, "duplicate_of_vendor_payment_id": vp2 }),
            )
            .await
        ),
        "invalid_input"
    );

    // Update: pointing to a void payment refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.update",
                json!({ "id": vp2, "duplicate_of_vendor_payment_id": vp_void }),
            )
            .await
        ),
        "duplicate_of_void"
    );

    // Update: changing contact_id while still linked to v1's payment is refused.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.update",
                json!({ "id": vp2, "contact_id": v2 }),
            )
            .await
        ),
        "different_vendor"
    );

    // Clearing duplicate_of_vendor_payment_id allows changing contact_id.
    let cleared = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.update",
            json!({
                "id": vp2,
                "contact_id": v2,
                "duplicate_of_vendor_payment_id": null,
            }),
        )
        .await,
    );
    assert_eq!(cleared["vendor_payment"]["contact_id"], v2.to_string());
    assert!(cleared["vendor_payment"]["duplicate_of_vendor_payment_id"].is_null());
}

/// Tests `vendors_hold_credit` invariant (warning <= 90 days, critical > 90 days)
/// and verifies that `subledger_matches_control` sets held vendor credit aside
/// so it is not reported as a reconciling error.
#[tokio::test]
async fn vendors_hold_credit_invariant_and_ap_tieout_set_credit_aside() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    let hauler = create_vendor(&app, &s, "Northwind").await;
    let other = create_vendor(&app, &s, "Harbor Storage").await;

    // 1. Clean books: vendors_hold_credit passes.
    app.set_now(Utc.with_ymd_and_hms(2026, 8, 10, 12, 0, 0).unwrap());
    let clean = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);
    assert!(
        clean["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == CHECK_VENDORS_HOLD_CREDIT)
    );

    // 2. Post a $2,150 bill, pay it once, then pay it a second time (duplicate).
    //    Ledger side: bill credited AP $2,150; two bank payments debited AP $2,150 each -> AP GL = -$2,150.
    //    Subledger side: open bills = $0, vendor credit held = $2,150 -> sub = 0 - 2150 = -$2,150.
    //    AP tie-out MUST PASS because held vendor credit is set aside!
    let bill1 = posted_bill(&app, &s, hauler, 215_000, "2101").await;
    post_je(&app, &s, "2026-07-10", s.ap, s.bank, 215_000).await;
    let orig = record_payment(&app, &s, hauler, 215_000, "2026-07-10", Some("Invoice 2101"), None).await;
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": orig,
                "applications": [{ "bill_id": bill1, "amount_cents": 215_000 }],
            }),
        )
        .await,
    );

    // Duplicate payment arrives via bank feed (Dr AP / Cr Bank) and recorded as duplicate of orig.
    post_je(&app, &s, "2026-08-06", s.ap, s.bank, 215_000).await;
    let dup = record_payment(
        &app,
        &s,
        hauler,
        215_000,
        "2026-08-06",
        Some("Invoice 2101 (RTP)"),
        Some(orig),
    )
    .await;

    // Also create a second vendor holding $500 credit (older: 2026-06-03) and its bank entry.
    post_je(&app, &s, "2026-06-03", s.ap, s.bank, 50_000).await;
    let older_vp = record_payment(&app, &s, other, 50_000, "2026-06-03", Some("OVERPAY"), None).await;

    // At 2026-09-01: oldest credit (2026-06-03) is EXACTLY 90 days old -> WARNING!
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap());
    let at_90 = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);

    // AP control tie-out PASSED — held credit was set aside, not reported as reconciling error!
    assert!(
        at_90["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == CHECK_SUBLEDGER_MATCHES_CONTROL),
        "AP tie-out must pass when AP debit equals held vendor credit: {at_90}"
    );

    // vendors_hold_credit fired at WARNING severity with both vendors sorted largest first.
    let vhc = at_90["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_VENDORS_HOLD_CREDIT)
        .expect("vendors_hold_credit failure expected");
    assert_eq!(vhc["severity"], "warning");
    assert_eq!(vhc["evidence"]["total_minor"], 265_000);
    let vendors = vhc["evidence"]["vendors"].as_array().unwrap();
    assert_eq!(vendors.len(), 2);
    assert_eq!(vendors[0]["contact_id"], hauler.to_string());
    assert_eq!(vendors[0]["credit_minor"], 215_000);
    assert_eq!(vendors[0]["oldest_paid_at"], "2026-08-06");
    assert_eq!(vendors[0]["payments"][0]["vendor_payment_id"], dup.to_string());
    assert_eq!(vendors[0]["payments"][0]["reference"], "Invoice 2101 (RTP)");
    assert_eq!(vendors[0]["payments"][0]["amount_minor"], 215_000);
    assert_eq!(vendors[0]["payments"][0]["unapplied_minor"], 215_000);
    assert_eq!(
        vendors[0]["payments"][0]["duplicate_of_vendor_payment_id"],
        orig.to_string()
    );
    assert_eq!(vendors[1]["contact_id"], other.to_string());
    assert_eq!(vendors[1]["age_days"], 90);
    assert_eq!(vendors[1]["payments"][0]["vendor_payment_id"], older_vp.to_string());

    // Advance clock 1 day to 2026-09-02: oldest credit is 91 days -> CRITICAL!
    app.set_now(Utc.with_ymd_and_hms(2026, 9, 2, 12, 0, 0).unwrap());
    let at_91 = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);
    assert_eq!(at_91["ok"], false);
    let vhc_crit = at_91["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_VENDORS_HOLD_CREDIT)
        .expect("vendors_hold_credit critical failure expected");
    assert_eq!(vhc_crit["severity"], "critical");
    assert_eq!(vhc_crit["evidence"]["vendors"][1]["age_days"], 91);

    // Introduce an unrelated AP discrepancy ($100 unapplied GL debit) to confirm
    // `subledger_matches_control` reports `held_as_credit_minor: 265_000` in evidence.
    post_je(&app, &s, "2026-09-02", s.ap, s.bank, 10_000).await;
    let with_gap = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);
    let tie = with_gap["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_SUBLEDGER_MATCHES_CONTROL)
        .expect("subledger_matches_control failure expected");
    assert_eq!(tie["evidence"]["held_as_credit_minor"], 265_000);
    assert_eq!(tie["evidence"]["unapplied_minor"], -10_000);
    assert!(tie["fix_hint"].as_str().unwrap().contains("vendors_hold_credit"));
}

/// Ported from `spec/requests/api/v1/books/agent_apply_vendor_payment_spec.rb`
/// (drawing down an existing payment + recording a duplicate payment as credit)
/// and `spec/requests/api/v1/books/agent_vendor_spec.rb` (`credit_on_account`).
#[tokio::test]
async fn mcp_apply_vendor_payment_and_contact_get_credit_match_rails_specs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    let hauler = create_vendor(&app, &s, "Northwind Haulage").await;
    let other = create_vendor(&app, &s, "Harbor Storage").await;

    let (_, post_key) = app
        .agent(
            s.company,
            &s.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let (_, read_only_key) = app
        .agent(s.company, &s.owner, &[Permission::Read, Permission::Prepare])
        .await;

    // 1. `apply_vendor_payment` is advertised in MCP tools/list with dry_run default true.
    let tools_res = mcp(
        &app,
        &post_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let apply_tool = tools_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "apply_vendor_payment")
        .expect("apply_vendor_payment missing from tools/list");
    assert_eq!(apply_tool["inputSchema"]["properties"]["dry_run"]["default"], true);

    // 2. Setup: bill 2101 ($2,150) paid in full, bill 2103 ($1,875) settled by a
    //    $2,150 duplicate payment leaving $275 unapplied credit; bill 2104 ($2,512) open.
    let bill_2101 = posted_bill(&app, &s, hauler, 215_000, "Invoice 2101").await;
    let orig = record_payment(&app, &s, hauler, 215_000, "2026-07-10", Some("Invoice 2101"), None).await;
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": orig,
                "applications": [{ "bill_id": bill_2101, "amount_cents": 215_000 }],
            }),
        )
        .await,
    );

    let bill_2103 = posted_bill(&app, &s, hauler, 187_500, "2103").await;
    let bill_2104 = posted_bill(&app, &s, hauler, 251_200, "2104").await;

    // Record duplicate payment via MCP `apply_vendor_payment` (dry_run=false) settling 2103 -> $275 credit left.
    let dup_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "duplicate_of_vendor_payment_id": orig,
                    "amount_minor": 215_000,
                    "paid_at": "2026-08-06",
                    "reference": "Invoice 2101 (RTP)",
                    "applications": [{ "bill_id": bill_2103, "amount_minor": 187_500 }],
                }
            }
        }),
    )
    .await;
    let dup_body: Value = serde_json::from_str(dup_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(dup_body["duplicate_of_vendor_payment_id"], orig.to_string());
    assert_eq!(dup_body["draws_down_existing"], false);
    assert_eq!(dup_body["unapplied_cents"], 27_500);
    assert_eq!(dup_body["posts_to_ledger"], false);
    assert_eq!(dup_body["notify_vendor"], false);
    let dup_id = Uuid::parse_str(dup_body["vendor_payment_id"].as_str().unwrap()).unwrap();

    // Verify `contact.get` exposes `credit_on_account_cents` and does not leak other vendors.
    let hauler_contact = TestApp::ok(
        app.run(&s.owner, s.company, "contact.get", json!({ "id": hauler }))
            .await,
    );
    assert_eq!(hauler_contact["credit_on_account_cents"], 27_500);
    assert_eq!(hauler_contact["vendor_credits"].as_array().unwrap().len(), 1);
    assert_eq!(hauler_contact["vendor_credits"][0]["unapplied_cents"], 27_500);

    let other_contact = TestApp::ok(
        app.run(&s.owner, s.company, "contact.get", json!({ "id": other }))
            .await,
    );
    assert_eq!(other_contact["credit_on_account_cents"], 0);
    assert_eq!(other_contact["vendor_credits"].as_array().unwrap().len(), 0);

    // 3. Drawing down an existing payment via MCP `apply_vendor_payment`:
    //    a) Previews by default (dry_run omitted) and changes nothing.
    let preview_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "vendor_payment_id": dup_id,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 27_500 }],
                }
            }
        }),
    )
    .await;
    let preview_body: Value =
        serde_json::from_str(preview_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(preview_body["dry_run"], true);
    assert_eq!(preview_body["draws_down_existing"], true);
    assert_eq!(preview_body["vendor_payment_id"], dup_id.to_string());
    assert_eq!(preview_body["unapplied_before_cents"], 27_500);
    assert_eq!(preview_body["unapplied_cents"], 0);
    assert_eq!(preview_body["applications"][0]["balance_after_cents"], 223_700);
    assert_eq!(preview_body["applications"][0]["gl_recorded"], true);

    // Unchanged after preview.
    let dup_still = TestApp::ok(
        app.run(&s.owner, s.company, "vendor_payment.get", json!({ "id": dup_id }))
            .await,
    );
    assert_eq!(dup_still["vendor_payment"]["unapplied_cents"], 27_500);

    //    b) Refuses to spend more than the payment has left (mentions unapplied balance).
    let over_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "vendor_payment_id": dup_id,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 50_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(over_res["result"]["isError"], true);
    let over_err: Value = serde_json::from_str(over_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(over_err["code"], "exceeds_payment_amount");
    assert!(
        over_err["message"]
            .as_str()
            .unwrap()
            .contains("unapplied balance of 27500")
    );

    //    c) Refuses another vendor's bill.
    let foreign_bill = posted_bill(&app, &s, other, 10_000, "PS-1").await;
    let wrong_v = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "vendor_payment_id": dup_id,
                    "applications": [{ "bill_id": foreign_bill, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(wrong_v["result"]["isError"], true);
    let wrong_v_err: Value = serde_json::from_str(wrong_v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wrong_v_err["code"], "different_vendor");

    //    d) Commit applies remainder without creating a second vendor payment.
    let vp_count_before = TestApp::ok(app.run(&s.owner, s.company, "vendor_payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap();
    let je_before = journal_entry_count(&app, &s).await;
    let commit_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "vendor_payment_id": dup_id,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 27_500 }],
                }
            }
        }),
    )
    .await;
    let commit_body: Value =
        serde_json::from_str(commit_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(commit_body["dry_run"], false);
    assert_eq!(commit_body["unapplied_cents"], 0);
    assert_eq!(
        TestApp::ok(app.run(&s.owner, s.company, "vendor_payment.list", empty()).await)["count"]
            .as_u64()
            .unwrap(),
        vp_count_before
    );
    assert_eq!(journal_entry_count(&app, &s).await, je_before);

    //    e) Refuses a payment with nothing left (`no_credit`).
    let exhausted = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "vendor_payment_id": dup_id,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 1 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(exhausted["result"]["isError"], true);
    let exhausted_err: Value =
        serde_json::from_str(exhausted["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(exhausted_err["code"], "no_credit");

    // 4. Recording a duplicate payment as credit with empty applications:
    let dup_empty = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "amount_minor": 215_000,
                    "paid_at": "2026-08-10",
                    "reference": "Invoice 2101 (RTP 2)",
                    "duplicate_of_vendor_payment_id": orig,
                    "applications": [],
                }
            }
        }),
    )
    .await;
    let dup_empty_body: Value =
        serde_json::from_str(dup_empty["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(dup_empty_body["duplicate_of_vendor_payment_id"], orig.to_string());
    assert_eq!(dup_empty_body["contact_id"], hauler.to_string());
    assert_eq!(dup_empty_body["unapplied_cents"], 215_000);
    assert!(
        dup_empty_body["vendor_payment"]["notes"]
            .as_str()
            .unwrap()
            .contains(&format!("Duplicate of vendor payment {orig}"))
    );

    //    b) Still refuses empty applications with no twin (`no_applications`).
    let no_apps = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "contact_id": hauler,
                    "amount_minor": 215_000,
                    "applications": [],
                }
            }
        }),
    )
    .await;
    assert_eq!(no_apps["result"]["isError"], true);
    let no_apps_err: Value = serde_json::from_str(no_apps["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(no_apps_err["code"], "no_applications");

    //    c) Refuses a twin from another vendor (`different_vendor`).
    let wrong_twin = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "amount_minor": 10_000,
                    "duplicate_of_vendor_payment_id": orig,
                    "applications": [{ "bill_id": foreign_bill, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(wrong_twin["result"]["isError"], true);
    let wrong_twin_err: Value =
        serde_json::from_str(wrong_twin["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wrong_twin_err["code"], "different_vendor");

    //    d) Cannot combine `vendor_payment_id` with `duplicate_of_vendor_payment_id` (`duplicate_of_conflict`).
    let conflict = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "vendor_payment_id": orig,
                    "duplicate_of_vendor_payment_id": orig,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 1 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(conflict["result"]["isError"], true);
    let conflict_err: Value = serde_json::from_str(conflict["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(conflict_err["code"], "duplicate_of_conflict");

    //    e) Issue #99: non-duplicate new payment creation succeeds atomically, while
    //       notify_vendor=true is refused clearly (belongs to Payvy).
    let notify_refused = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "notify_vendor": true,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(notify_refused["result"]["isError"], true);
    let notify_err: Value =
        serde_json::from_str(notify_refused["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(notify_err["code"], "notify_vendor_unsupported");

    let new_pay_res = mcp(
        &app,
        &post_key,
        json!({
            "jsonrpc": "2.0",
            "id": 120,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "dry_run": false,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert!(new_pay_res["result"]["isError"].is_null());
    let new_pay_body: Value =
        serde_json::from_str(new_pay_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(new_pay_body["draws_down_existing"], false);
    assert!(new_pay_body["duplicate_of_vendor_payment_id"].is_null());
    assert_eq!(new_pay_body["applied_cents"], 10_000);
    assert_eq!(new_pay_body["applications"][0]["balance_after_cents"], 213_700);

    //    f) Agent key without Permission::Post is refused.
    let forbidden = mcp(
        &app,
        &read_only_key,
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "apply_vendor_payment",
                "arguments": {
                    "vendor_payment_id": orig,
                    "applications": [{ "bill_id": bill_2104, "amount_minor": 10_000 }],
                }
            }
        }),
    )
    .await;
    assert_eq!(forbidden["result"]["isError"], true);
}

/// Verifies RLS isolation across companies for `vendor_credit.list`,
/// `vendor_credit.draw_down`, and `duplicate_of_vendor_payment_id`.
#[tokio::test]
async fn vendor_credits_are_strictly_isolated_by_company_rls() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let a = setup_company(&app).await;
    let b = setup_company(&app).await;

    let va = create_vendor(&app, &a, "Company A Vendor").await;
    let vb = create_vendor(&app, &b, "Company B Vendor").await;
    let vp_a = record_payment(&app, &a, va, 50_000, "2026-08-01", None, None).await;
    let bill_a = posted_bill(&app, &a, va, 50_000, "A-1").await;

    // Company B sees zero credits.
    let list_b = TestApp::ok(app.run(&b.owner, b.company, "vendor_credit.list", empty()).await);
    assert_eq!(list_b["total_cents"], 0);
    assert_eq!(list_b["vendor_count"], 0);

    // Company B cannot draw down Company A's bill.
    assert_eq!(
        code(
            app.run(
                &b.owner,
                b.company,
                "vendor_credit.draw_down",
                json!({ "bill_id": bill_a }),
            )
            .await
        ),
        "not_found"
    );

    // Company B cannot link a payment as duplicate_of Company A's payment.
    assert_eq!(
        code(
            app.run(
                &b.owner,
                b.company,
                "vendor_payment.record",
                json!({
                    "contact_id": vb,
                    "paid_at": "2026-08-02",
                    "amount_cents": 50_000,
                    "duplicate_of_vendor_payment_id": vp_a,
                }),
            )
            .await
        ),
        "duplicate_of_not_found"
    );
}

/// Credit held in one currency never settles a bill in another: a EUR
/// overpayment is not drawn down against a USD bill.
#[tokio::test]
async fn draw_down_only_spends_credit_in_the_bill_currency() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    let vendor = create_vendor(&app, &s, "Charlie Freight").await;

    let eur_payment = id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": vendor,
                    "paid_at": "2026-08-06",
                    "amount_cents": 50_000,
                    "currency": "EUR",
                    "method": "other",
                    "status": "confirmed",
                }),
            )
            .await,
        ),
        "vendor_payment",
    );
    let usd_bill = posted_bill(&app, &s, vendor, 30_000, "INV-3001").await;

    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_credit.draw_down",
                json!({ "bill_id": usd_bill })
            )
            .await
        ),
        "no_change"
    );
    let bill = TestApp::ok(
        app.run(&s.owner, s.company, "bill.get", json!({ "id": usd_bill }))
            .await,
    );
    assert_eq!(bill["bill"]["balance_due_cents"], 30_000);

    let list = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(list["credits"][0]["vendor_payment_id"], json!(eur_payment));
    assert_eq!(list["credits"][0]["unapplied_cents"], 50_000);
}

/// Only confirmed vendor payments count as vendor credit on account.
/// A pending vendor payment with an unapplied remainder is excluded from
/// `vendor_credit.list`, `contact.get`, `vendor_credit.draw_down`, and
/// `vendors_hold_credit` until confirmed.
#[tokio::test]
async fn pending_vendor_payment_is_excluded_from_vendor_credit_draw_down_and_invariant() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let s = setup_company(&app).await;
    app.set_now(Utc.with_ymd_and_hms(2026, 8, 10, 12, 0, 0).unwrap());

    let vendor = create_vendor(&app, &s, "Pending Credit Vendor").await;

    let pending_vp = id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.record",
                json!({
                    "contact_id": vendor,
                    "paid_at": "2026-08-01",
                    "amount_cents": 45_000,
                    "currency": "USD",
                    "method": "ach",
                    "status": "pending",
                }),
            )
            .await,
        ),
        "vendor_payment",
    );

    // 1. `vendor_credit.list` ignores pending payment.
    let list_before = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(list_before["total_cents"], 0);
    assert_eq!(list_before["credits"].as_array().unwrap().len(), 0);

    // 2. `contact.get` reports zero credit on account.
    let contact_before = TestApp::ok(
        app.run(&s.owner, s.company, "contact.get", json!({ "id": vendor }))
            .await,
    );
    assert_eq!(contact_before["credit_on_account_cents"], 0);
    assert_eq!(contact_before["vendor_credits"].as_array().unwrap().len(), 0);

    // 3. `vendors_hold_credit` invariant passes (pending payment is not credit).
    let inv_before = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);
    assert!(
        inv_before["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == CHECK_VENDORS_HOLD_CREDIT)
    );

    // 4. `vendor_credit.draw_down` cannot spend pending payment (`no_change`).
    let bill = posted_bill(&app, &s, vendor, 60_000, "INV-PEND-1").await;
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor_credit.draw_down",
                json!({ "bill_id": bill }),
            )
            .await
        ),
        "no_change"
    );

    // 5. Confirming the payment immediately makes it available as credit,
    //    flags `vendors_hold_credit`, and lets `vendor_credit.draw_down` spend it.
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.confirm",
            json!({ "id": pending_vp }),
        )
        .await,
    );

    let list_after = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.list",
            json!({ "contact_id": vendor }),
        )
        .await,
    );
    assert_eq!(list_after["total_cents"], 45_000);

    let inv_after = TestApp::ok(app.run(&s.owner, s.company, "ledger.check_invariants", empty()).await);
    assert!(
        inv_after["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == CHECK_VENDORS_HOLD_CREDIT)
    );

    let dd = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_credit.draw_down",
            json!({ "bill_id": bill }),
        )
        .await,
    );
    assert_eq!(dd["applied_cents"], 45_000);
    assert_eq!(dd["balance_after_cents"], 15_000);
}
