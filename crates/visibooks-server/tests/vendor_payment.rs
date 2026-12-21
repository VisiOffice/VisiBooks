mod common;

use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::invariants::CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_vendor(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "vendor" }),
        )
        .await,
    );
    id_of(&res, "contact")
}

async fn create_account(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    account_type: &str,
    sub_type: Option<&str>,
) -> Uuid {
    let mut payload = json!({ "name": name, "account_type": account_type });
    if let Some(st) = sub_type {
        payload["sub_type"] = json!(st);
    }
    let res = TestApp::ok(app.run(actor, company, "account.create", payload).await);
    id_of(&res, "account")
}

struct ApSetup {
    ap: Uuid,
    expense: Uuid,
    clearing: Uuid,
    bank: Uuid,
}

async fn setup_ap(app: &TestApp, owner: &Actor, company: Uuid) -> ApSetup {
    app.open_books(owner, company, "2025-01-01").await;
    let ap = create_account(
        app,
        owner,
        company,
        "Accounts Payable",
        "liability",
        Some("accounts_payable"),
    )
    .await;
    let expense = create_account(app, owner, company, "Hauling Expense", "expense", Some("other_expense")).await;
    let clearing = create_account(app, owner, company, "Undeposited Funds", "asset", Some("cash")).await;
    let bank = create_account(app, owner, company, "Operating Checking", "asset", Some("bank")).await;

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ap_account_id": ap,
            }),
        )
        .await,
    );

    ApSetup {
        ap,
        expense,
        clearing,
        bank,
    }
}

#[allow(clippy::too_many_arguments)]
async fn create_draft_bill(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    vendor: Uuid,
    expense_acct: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
    external_source: Option<&str>,
    external_id: Option<&str>,
) -> Uuid {
    let mut payload = json!({
        "contact_id": vendor,
        "issue_date": issue_date,
        "due_date": due_date,
        "lines": [{
            "account_id": expense_acct,
            "description": "Hauling services",
            "unit_price_cents": amount_cents
        }],
    });
    if let Some(src) = external_source {
        payload["external_source"] = json!(src);
    }
    if let Some(eid) = external_id {
        payload["external_id"] = json!(eid);
    }
    let created = TestApp::ok(app.run(owner, company, "bill.create", payload).await);
    id_of(&created, "bill")
}

#[allow(clippy::too_many_arguments)]
async fn create_posted_bill(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    vendor: Uuid,
    expense_acct: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let bill_id = create_draft_bill(
        app,
        owner,
        company,
        vendor,
        expense_acct,
        amount_cents,
        issue_date,
        due_date,
        None,
        None,
    )
    .await;
    TestApp::ok(app.confirm(owner, company, "bill.post", json!({ "id": bill_id })).await);
    bill_id
}

async fn gl_ap_balance(app: &TestApp, company: Uuid, ap_account_id: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let bal: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE WHEN l.side = 'credit' THEN l.amount_cents ELSE -l.amount_cents END), 0)::bigint \
         FROM journal_lines l \
         JOIN journal_entries je ON je.id = l.journal_entry_id \
         WHERE l.account_id = $1 AND je.status IN ('posted', 'reversed')",
    )
    .bind(ap_account_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    bal
}

async fn gl_debit_balance(app: &TestApp, company: Uuid, account_id: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let bal: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE WHEN l.side = 'debit' THEN l.amount_cents ELSE -l.amount_cents END), 0)::bigint \
         FROM journal_lines l \
         JOIN journal_entries je ON je.id = l.journal_entry_id \
         WHERE l.account_id = $1 AND je.status IN ('posted', 'reversed')",
    )
    .bind(account_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    bal
}

#[tokio::test]
async fn record_list_get_update_and_duplicate_link_validation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_ap(&app, &owner, c).await;
    let v1 = create_vendor(&app, &owner, c, "North Haulers").await;
    let v2 = create_vendor(&app, &owner, c, "South Disposal").await;

    // Live API rejects legacy Rails methods (`webhook`, `credit`) and `void` status on record.
    let bad_method = app
        .run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-10",
                "amount_cents": 10_000,
                "method": "webhook",
            }),
        )
        .await;
    assert_eq!(code(bad_method), "invalid_input");

    let bad_credit = app
        .run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-10",
                "amount_cents": 10_000,
                "method": "credit",
            }),
        )
        .await;
    assert_eq!(code(bad_credit), "invalid_input");

    let bad_amount = app
        .run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-10",
                "amount_cents": 0,
            }),
        )
        .await;
    assert_eq!(code(bad_amount), "invalid_input");

    // Record payment 1 (confirmed) and payment 2 (duplicate_of payment 1).
    let rec1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-10",
                "amount_cents": 25_000,
                "method": "ach",
                "payment_reference": "ACH-100",
                "notes": "March haul",
                "external_source": "sync",
                "external_id": "vp-100",
                "originated_from": "sync",
            }),
        )
        .await,
    );
    let vp1_id = id_of(&rec1, "vendor_payment");
    assert_eq!(rec1["vendor_payment"]["status"], "confirmed");
    assert_eq!(rec1["vendor_payment"]["method"], "ach");
    assert_eq!(rec1["vendor_payment"]["currency"], "USD");
    assert_eq!(rec1["vendor_payment"]["amount_cents"], 25_000);
    assert_eq!(rec1["vendor_payment"]["applied_cents"], 0);
    assert_eq!(rec1["vendor_payment"]["unapplied_cents"], 25_000);
    assert_eq!(rec1["vendor_payment"]["paid_on"], "2026-03-10");
    assert_eq!(rec1["vendor_payment"]["originated_from"], "sync");

    // Duplicate external_id refused.
    let dup_ext = app
        .run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-11",
                "amount_cents": 5_000,
                "external_source": "sync",
                "external_id": "vp-100",
            }),
        )
        .await;
    assert_eq!(code(dup_ext), "duplicate_external_id");

    // Record second payment linked as duplicate_of vp1.
    let rec2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": v1,
                "paid_at": "2026-03-12T15:30:00Z",
                "amount_cents": 25_000,
                "method": "check",
                "status": "pending",
                "duplicate_of_vendor_payment_id": vp1_id,
            }),
        )
        .await,
    );
    let vp2_id = id_of(&rec2, "vendor_payment");
    assert_eq!(rec2["vendor_payment"]["status"], "pending");
    assert_eq!(
        rec2["vendor_payment"]["duplicate_of_vendor_payment_id"],
        vp1_id.to_string()
    );

    // Self-duplicate link refused.
    let self_dup = app
        .run(
            &owner,
            c,
            "vendor_payment.update",
            json!({
                "id": vp1_id,
                "duplicate_of_vendor_payment_id": vp1_id,
            }),
        )
        .await;
    assert_eq!(code(self_dup), "invalid_input");

    // Update payment 2 notes & vendor (clearing duplicate_of first since vp1 belongs to v1).
    let upd = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.update",
            json!({
                "id": vp2_id,
                "contact_id": v2,
                "duplicate_of_vendor_payment_id": null,
                "notes": "Updated note",
            }),
        )
        .await,
    );
    assert_eq!(upd["vendor_payment"]["contact_id"], v2.to_string());
    assert_eq!(upd["vendor_payment"]["notes"], "Updated note");

    // List filters work cleanly.
    let all = TestApp::ok(app.run(&owner, c, "vendor_payment.list", empty()).await);
    assert_eq!(all["count"], 2);
    let only_v1 = TestApp::ok(
        app.run(&owner, c, "vendor_payment.list", json!({ "contact_id": v1 }))
            .await,
    );
    assert_eq!(only_v1["count"], 1);
    let only_pending = TestApp::ok(
        app.run(&owner, c, "vendor_payment.list", json!({ "status": "pending" }))
            .await,
    );
    assert_eq!(only_pending["count"], 1);

    // Get returns detail.
    let fetched = TestApp::ok(app.run(&owner, c, "vendor_payment.get", json!({ "id": vp1_id })).await);
    assert_eq!(fetched["vendor_payment"]["payment_reference"], "ACH-100");
}

#[tokio::test]
async fn apply_rules_bill_balances_unapply_history_and_bill_void_guard() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner Apply").await;
    let c = app.company(&owner).await;
    let setup = setup_ap(&app, &owner, c).await;

    let vendor_a = create_vendor(&app, &owner, c, "Vendor A").await;
    let vendor_b = create_vendor(&app, &owner, c, "Vendor B").await;

    let bill1 = create_posted_bill(
        &app,
        &owner,
        c,
        vendor_a,
        setup.expense,
        100_000,
        "2026-03-01",
        "2026-03-31",
    )
    .await;
    let bill2 = create_posted_bill(
        &app,
        &owner,
        c,
        vendor_a,
        setup.expense,
        50_000,
        "2026-03-02",
        "2026-04-01",
    )
    .await;
    let draft_bill = create_draft_bill(
        &app,
        &owner,
        c,
        vendor_a,
        setup.expense,
        20_000,
        "2026-03-03",
        "2026-04-02",
        None,
        None,
    )
    .await;
    let void_bill = create_posted_bill(
        &app,
        &owner,
        c,
        vendor_a,
        setup.expense,
        30_000,
        "2026-03-04",
        "2026-04-03",
    )
    .await;
    TestApp::ok(app.confirm(&owner, c, "bill.void", json!({ "id": void_bill })).await);
    let other_vendor_bill = create_posted_bill(
        &app,
        &owner,
        c,
        vendor_b,
        setup.expense,
        40_000,
        "2026-03-05",
        "2026-04-04",
    )
    .await;

    let vp = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor_a,
                "paid_at": "2026-03-15",
                "amount_cents": 120_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp_id = id_of(&vp, "vendor_payment");

    // Refusals: empty, draft, void, different vendor, exceeds payment, exceeds bill balance.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({ "vendor_payment_id": vp_id, "applications": [] }),
            )
            .await
        ),
        "no_applications"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [{ "bill_id": draft_bill, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "bill_not_payable"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [{ "bill_id": void_bill, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "bill_void"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [{ "bill_id": other_vendor_bill, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "different_vendor"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [{ "bill_id": bill2, "amount_cents": 60_000 }],
                }),
            )
            .await
        ),
        "exceeds_bill_balance"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [
                        { "bill_id": bill1, "amount_cents": 100_000 },
                        { "bill_id": bill2, "amount_cents": 30_000 },
                    ],
                }),
            )
            .await
        ),
        "exceeds_payment_amount"
    );

    // Apply $600 to bill1 (partial) and $500 to bill2 (full) in one call.
    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "applications": [
                    { "bill_id": bill1, "amount_cents": 60_000 },
                    { "bill_id": bill2, "amount_cents": 50_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(applied["applied_cents"], 110_000);
    assert_eq!(applied["unapplied_cents"], 10_000);
    assert!(applied["journal_entry_id"].is_null());

    // Duplicate active application to same bill refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": [{ "bill_id": bill1, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "application_already_exists"
    );

    // Verify bill balances & payment_status (document totals untouched).
    let b1 = TestApp::ok(app.run(&owner, c, "bill.get", json!({ "id": bill1 })).await);
    assert_eq!(b1["bill"]["total_cents"], 100_000);
    assert_eq!(b1["bill"]["amount_paid_cents"], 60_000);
    assert_eq!(b1["bill"]["balance_due_cents"], 40_000);
    assert_eq!(b1["bill"]["payment_status"], "partially_paid");
    assert_eq!(b1["bill"]["payment_queued"], false);

    let b2 = TestApp::ok(app.run(&owner, c, "bill.get", json!({ "id": bill2 })).await);
    assert_eq!(b2["bill"]["amount_paid_cents"], 50_000);
    assert_eq!(b2["bill"]["balance_due_cents"], 0);
    assert_eq!(b2["bill"]["payment_status"], "closed");
    assert_eq!(b2["bill"]["payment_queued"], false);

    // Typed bill.void probe refuses while active bill_applications exist.
    let void_refused = app.confirm(&owner, c, "bill.void", json!({ "id": bill1 })).await;
    assert_eq!(code(void_refused), "bill_has_payments");

    // Unapply bill1's application: moves to history, recomputes bill1 to unpaid, and allows bill.void!
    let app1_id: Uuid = applied["applications"][0]["id"].as_str().unwrap().parse().unwrap();
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.unapply",
            json!({ "application_id": app1_id, "reason": "wrong_bill" }),
        )
        .await,
    );
    assert_eq!(unapplied["voided_application"]["status"], "voided");
    assert_eq!(unapplied["voided_application"]["void_reason"], "wrong_bill");
    assert_eq!(unapplied["bill"]["amount_paid_cents"], 0);
    assert_eq!(unapplied["bill"]["balance_due_cents"], 100_000);
    assert_eq!(unapplied["bill"]["payment_status"], "unpaid");
    assert_eq!(unapplied["vendor_payment"]["unapplied_cents"], 70_000);
    assert_eq!(unapplied["vendor_payment"]["applications"].as_array().unwrap().len(), 1);
    assert_eq!(
        unapplied["vendor_payment"]["application_history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Database append-only trigger refuses DELETE on bill_applications.
    let mut tx = app.store.begin(c).await.unwrap();
    let del_err = sqlx::query("DELETE FROM bill_applications WHERE id = $1")
        .bind(app1_id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert!(
        del_err.to_string().contains("cannot be deleted"),
        "unexpected: {del_err}"
    );
    tx.rollback().await.unwrap();

    // Now bill1 has only a voided application (no active ones), so bill.void succeeds!
    let b1_voided = TestApp::ok(app.confirm(&owner, c, "bill.void", json!({ "id": bill1 })).await);
    assert_eq!(b1_voided["bill"]["status"], "void");
}

/// Ports `spec/requests/api/books/bills_payment_queued_spec.rb` and the
/// pending-payment rule from `Books::Bills::RecalculateTotals`: a bill fully
/// covered by a `pending` vendor payment stays `approved` with
/// `payment_queued = true` until the payment is confirmed, then transitions to
/// `closed` with `payment_queued = false`.
#[tokio::test]
async fn pending_payment_keeps_bill_approved_and_queued_until_confirmed() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner Queued").await;
    let c = app.company(&owner).await;
    let setup = setup_ap(&app, &owner, c).await;
    let vendor = create_vendor(&app, &owner, c, "Queued Vendor").await;

    let queued_bill = create_posted_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        50_000,
        "2026-04-01",
        "2026-05-01",
    )
    .await;
    let waiting_bill = create_posted_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        50_000,
        "2026-04-01",
        "2026-05-01",
    )
    .await;

    // Record a PENDING vendor payment and apply it to queued_bill.
    let pending = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-04-05",
                "amount_cents": 50_000,
                "method": "ach",
                "status": "pending",
            }),
        )
        .await,
    );
    let pending_id = id_of(&pending, "vendor_payment");

    let apply_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": pending_id,
                "applications": [{ "bill_id": queued_bill, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    assert_eq!(apply_res["bills"][0]["balance_due_cents"], 0);
    assert_eq!(apply_res["bills"][0]["payment_queued"], true);
    assert_eq!(apply_res["bills"][0]["payment_status"], "approved");

    // bill.list flags queued_bill as payment_queued=true (approved) and waiting_bill as false (unpaid).
    let list = TestApp::ok(app.run(&owner, c, "bill.list", json!({ "status": "posted" })).await);
    let bills = list["bills"].as_array().unwrap();
    let q = bills.iter().find(|b| b["id"] == queued_bill.to_string()).unwrap();
    let w = bills.iter().find(|b| b["id"] == waiting_bill.to_string()).unwrap();
    assert_eq!(q["payment_queued"], true);
    assert_eq!(q["payment_status"], "approved");
    assert_eq!(w["payment_queued"], false);
    assert_eq!(w["payment_status"], "unpaid");

    // Confirming the pending payment recomputes queued_bill -> closed & payment_queued=false!
    let confirmed = TestApp::ok(
        app.run(&owner, c, "vendor_payment.confirm", json!({ "id": pending_id }))
            .await,
    );
    assert_eq!(confirmed["vendor_payment"]["status"], "confirmed");
    assert_eq!(confirmed["bills"][0]["id"], queued_bill.to_string());
    assert_eq!(confirmed["bills"][0]["payment_queued"], false);
    assert_eq!(confirmed["bills"][0]["payment_status"], "closed");

    // Confirming again conflicts cleanly.
    let second = app
        .run(&owner, c, "vendor_payment.confirm", json!({ "id": pending_id }))
        .await;
    assert_eq!(code(second), "vendor_payment_already_confirmed");

    let fetched_q = TestApp::ok(app.run(&owner, c, "bill.get", json!({ "id": queued_bill })).await);
    assert_eq!(fetched_q["bill"]["payment_queued"], false);
    assert_eq!(fetched_q["bill"]["payment_status"], "closed");
}

/// Ports `spec/services/books/vendor_payments/post_gl_entry_spec.rb`,
/// `spec/services/books/ap_tieout_spec.rb`, and the vendor clearing GL failure
/// & retry invariants (#89).
#[tokio::test]
async fn clearing_gl_posting_savepoint_failure_invariant_retry_and_void_reversal() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 25, 12, 0, 0).unwrap());
    let owner = app.person("Owner GL").await;
    let c = app.company(&owner).await;
    let setup = setup_ap(&app, &owner, c).await;
    let vendor = create_vendor(&app, &owner, c, "Clearing Vendor").await;

    let bill1 = create_posted_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        40_000,
        "2026-03-02",
        "2026-04-01",
    )
    .await;
    let bill2 = create_posted_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        60_000,
        "2026-03-03",
        "2026-04-02",
    )
    .await;

    // Initial tie-out: GL AP == $1,000 ($400 + $600).
    assert_eq!(gl_ap_balance(&app, c, setup.ap).await, 100_000);

    // 1. Apply with default post_gl: false -> posts nothing (bank-feed path does not double up).
    let vp_bank = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-03-18",
                "amount_cents": 20_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp_bank_id = id_of(&vp_bank, "vendor_payment");
    let res_no_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_bank_id,
                "applications": [{ "bill_id": bill2, "amount_cents": 20_000 }],
            }),
        )
        .await,
    );
    assert!(res_no_gl["journal_entry_id"].is_null());
    assert!(res_no_gl["gl_status"].is_null());
    assert_eq!(gl_ap_balance(&app, c, setup.ap).await, 100_000);

    // 2. Apply with post_gl: true -> Dr AP $400 / Cr Undeposited Funds (clearing) $400.
    let vp_sync = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-03-20",
                "amount_cents": 40_000,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp_sync_id = id_of(&vp_sync, "vendor_payment");
    let res_gl = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_sync_id,
                "applications": [{ "bill_id": bill1, "amount_cents": 40_000 }],
                "post_gl": true,
            }),
        )
        .await,
    );
    assert_eq!(res_gl["gl_status"], "posted");
    let je_id: Uuid = res_gl["journal_entry_id"].as_str().unwrap().parse().unwrap();

    let je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    let lines = je["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert!(
        lines
            .iter()
            .any(|l| l["account_id"] == setup.ap.to_string() && l["side"] == "debit" && l["amount"] == 40_000)
    );
    assert!(
        lines
            .iter()
            .any(|l| l["account_id"] == setup.clearing.to_string() && l["side"] == "credit" && l["amount"] == 40_000)
    );
    // GL AP reduced by $400 to $600; clearing sits at -$400 (credit) awaiting bank settlement.
    assert_eq!(gl_ap_balance(&app, c, setup.ap).await, 60_000);
    assert_eq!(gl_debit_balance(&app, c, setup.clearing).await, -40_000);
    assert_eq!(gl_debit_balance(&app, c, setup.bank).await, 0);

    // Calling post_gl again refuses idempotently; applying more refuses too.
    assert_eq!(
        code(
            app.run(&owner, c, "vendor_payment.post_gl", json!({ "id": vp_sync_id }))
                .await
        ),
        "vendor_payment_gl_already_posted"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_sync_id,
                    "applications": [{ "bill_id": bill2, "amount_cents": 1_000 }],
                }),
            )
            .await
        ),
        "vendor_payment_already_posted"
    );

    // 3. Never credit a bank account: pointing payment_clearing_account_id to a bank account
    // fails in its own savepoint (no orphan draft JE), marks gl_status='failed', and surfaces
    // in `applied_payments_reached_the_ledger` under the "vendor payments" bucket!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "payment_clearing_account_id": setup.bank }),
        )
        .await,
    );
    let vp_fail = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-03-21",
                "amount_cents": 40_000,
                "method": "wire",
            }),
        )
        .await,
    );
    let vp_fail_id = id_of(&vp_fail, "vendor_payment");
    let fail_apply = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_fail_id,
                "applications": [{ "bill_id": bill2, "amount_cents": 40_000 }],
                "post_gl": true,
            }),
        )
        .await,
    );
    assert!(fail_apply["journal_entry_id"].is_null());
    assert_eq!(fail_apply["gl_status"], "failed");
    assert!(
        fail_apply["gl_error"]
            .as_str()
            .unwrap()
            .contains("never a bank account")
    );

    // Zero orphan draft journal entries left behind.
    let mut tx = app.store.begin(c).await.unwrap();
    let draft_count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM journal_entries WHERE status = 'draft'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(draft_count, 0);

    // Invariant `applied_payments_reached_the_ledger` reports the vendor payments failure bucket.
    let inv_check = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    let failure = inv_check["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER)
        .expect("expected applied_payments_reached_the_ledger failure");
    assert_eq!(failure["evidence"]["counts"]["vendor payments"], 1);
    assert_eq!(failure["evidence"]["total_minor"], 40_000);

    // Restore valid clearing account and retry via `vendor_payment.post_gl`.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "payment_clearing_account_id": setup.clearing }),
        )
        .await,
    );
    let retried = TestApp::ok(
        app.run(&owner, c, "vendor_payment.post_gl", json!({ "id": vp_fail_id }))
            .await,
    );
    assert_eq!(retried["posted"], true);
    assert_eq!(retried["gl_status"], "posted");
    assert!(retried["gl_error"].is_null());

    // Invariant passes again!
    let inv_after = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert!(
        !inv_after["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER)
    );

    // 4. Voiding vp_sync reverses its clearing JE, voids applications with reason
    // `vendor_payment_voided`, and restores bill1's balance and GL AP!
    let voided = TestApp::ok(
        app.confirm(&owner, c, "vendor_payment.void", json!({ "id": vp_sync_id }))
            .await,
    );
    assert_eq!(voided["vendor_payment"]["status"], "void");
    assert_eq!(voided["vendor_payment"]["gl_status"], "reversed");
    assert_eq!(voided["voided_application_count"], 1);
    let rev_id: Uuid = voided["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        voided["vendor_payment"]["application_history"][0]["void_reason"],
        "vendor_payment_voided"
    );
    assert_eq!(voided["bills"][0]["balance_due_cents"], 40_000);
    assert_eq!(voided["bills"][0]["payment_status"], "unpaid");

    let orig_je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    assert_eq!(orig_je["journal_entry"]["status"], "reversed");
    assert_eq!(orig_je["journal_entry"]["reversed_by_id"], rev_id.to_string());

    // GL AP is back to $600 ($1,000 bills - $400 retried vp_fail).
    assert_eq!(gl_ap_balance(&app, c, setup.ap).await, 60_000);
}

/// Ports `spec/services/books/vendor_payments/webhook_paid_at_spec.rb` and
/// `spec/services/books/zero_amount_and_null_external_id_spec.rb`:
/// - `vendor_payment_applied` event carries `payment_id == vendor_payment_id`,
///   unambiguous calendar `paid_on`, and instant `paid_at` (using the payment's
///   own date, not wall-clock today).
/// - `paid_bills` omits `external_id` completely when absent (never `null`) and
///   includes it when present.
#[tokio::test]
async fn event_payloads_carry_paid_on_payment_id_and_compact_null_external_id() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 7, 15, 10, 0, 0).unwrap());
    let owner = app.person("Owner Payload").await;
    let c = app.company(&owner).await;
    let setup = setup_ap(&app, &owner, c).await;
    let vendor = create_vendor(&app, &owner, c, "American Hauling").await;

    // Bill without external_id
    let bill_no_ext = create_posted_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        24_700,
        "2026-03-01",
        "2026-03-31",
    )
    .await;
    // Bill with external_id
    let bill_with_ext_draft = create_draft_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        15_000,
        "2026-03-02",
        "2026-04-01",
        Some("sync"),
        Some("ext_bill_129"),
    )
    .await;
    TestApp::ok(
        app.confirm(&owner, c, "bill.post", json!({ "id": bill_with_ext_draft }))
            .await,
    );

    let vp = TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-03-31",
                "amount_cents": 39_700,
                "method": "ach",
            }),
        )
        .await,
    );
    let vp_id = id_of(&vp, "vendor_payment");

    TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "applications": [
                    { "bill_id": bill_no_ext, "amount_cents": 24_700 },
                    { "bill_id": bill_with_ext_draft, "amount_cents": 15_000 },
                ],
            }),
        )
        .await,
    );

    // Inspect persisted `vendor_payment_applied` event payload.
    let mut tx = app.store.begin(c).await.unwrap();
    let row = sqlx::query("SELECT payload FROM events WHERE kind = 'vendor_payment_applied' ORDER BY id DESC LIMIT 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let payload: Value = row.get("payload");
    tx.commit().await.unwrap();

    assert_eq!(payload["payment_id"], vp_id.to_string());
    assert_eq!(payload["vendor_payment_id"], vp_id.to_string());
    assert_eq!(payload["paid_on"], "2026-03-31");
    assert!(payload["paid_at"].as_str().unwrap().starts_with("2026-03-31T"));

    let paid_bills = payload["paid_bills"].as_array().unwrap();
    assert_eq!(paid_bills.len(), 2);

    let p_no_ext = paid_bills
        .iter()
        .find(|b| b["bill_id"] == bill_no_ext.to_string())
        .unwrap()
        .as_object()
        .unwrap();
    assert!(!p_no_ext.contains_key("external_id"));
    assert!(!p_no_ext.contains_key("external_source"));
    assert_eq!(p_no_ext["paid_on"], "2026-03-31");
    assert!(p_no_ext["paid_at"].as_str().unwrap().starts_with("2026-03-31T"));

    let p_with_ext = paid_bills
        .iter()
        .find(|b| b["bill_id"] == bill_with_ext_draft.to_string())
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(p_with_ext["external_id"], "ext_bill_129");
    assert_eq!(p_with_ext["external_source"], "sync");
}

#[tokio::test]
async fn permissions_rls_isolation_and_contact_merge() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner Perm").await;
    let viewer = app.person("Viewer Perm").await;
    let other_owner = app.person("Other Perm").await;

    let c1 = app.company(&owner).await;
    let c2 = app.company(&other_owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    let (agent, _key) = app.agent(c1, &owner, &[Permission::Post]).await;

    let _s1 = setup_ap(&app, &owner, c1).await;
    let _s2 = setup_ap(&app, &other_owner, c2).await;

    let v1 = create_vendor(&app, &owner, c1, "Vendor One").await;
    let v2 = create_vendor(&app, &owner, c1, "Vendor Two").await;

    // Viewer cannot record.
    let v_err = app
        .run(
            &viewer,
            c1,
            "vendor_payment.record",
            json!({ "contact_id": v1, "paid_at": "2026-05-01", "amount_cents": 10_000 }),
        )
        .await;
    assert_eq!(code(v_err), "forbidden");

    let rec = TestApp::ok(
        app.run(
            &owner,
            c1,
            "vendor_payment.record",
            json!({ "contact_id": v1, "paid_at": "2026-05-01", "amount_cents": 10_000 }),
        )
        .await,
    );
    let vp_id = id_of(&rec, "vendor_payment");

    // Company 2 cannot see Company 1's vendor payment (RLS isolation).
    let rls_err = app
        .run(&other_owner, c2, "vendor_payment.get", json!({ "id": vp_id }))
        .await;
    assert_eq!(code(rls_err), "not_found");

    // Agent cannot run person_only `vendor_payment.void`.
    let agent_void = app
        .confirm(&agent, c1, "vendor_payment.void", json!({ "id": vp_id }))
        .await;
    assert_eq!(code(agent_void), "person_only");

    // Viewer cannot run `vendor_payment.void` (needs Control).
    let viewer_void = app
        .confirm(&viewer, c1, "vendor_payment.void", json!({ "id": vp_id }))
        .await;
    assert_eq!(code(viewer_void), "forbidden");

    // Calling `vendor_payment.void` without confirmation token refuses with `needs_confirmation`.
    let no_confirm = app.run(&owner, c1, "vendor_payment.void", json!({ "id": vp_id })).await;
    assert_eq!(code(no_confirm), "needs_confirmation");

    // contact.merge moves vendor_payments from v1 to v2 cleanly.
    TestApp::ok(
        app.confirm(
            &owner,
            c1,
            "contact.merge",
            json!({ "survivor_contact_id": v2, "merged_contact_id": v1 }),
        )
        .await,
    );
    let after_merge = TestApp::ok(app.run(&owner, c1, "vendor_payment.get", json!({ "id": vp_id })).await);
    assert_eq!(after_merge["vendor_payment"]["contact_id"], v2.to_string());
}
