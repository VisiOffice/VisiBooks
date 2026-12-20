mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invariants::CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::payments;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": "customer" }),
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

struct ArSetup {
    ar: Uuid,
    fee_expense: Uuid,
}

async fn setup_ar(app: &TestApp, owner: &Actor, company: Uuid) -> ArSetup {
    app.open_books(owner, company, "2025-01-01").await;
    let ar = create_account(
        app,
        owner,
        company,
        "Accounts Receivable",
        "asset",
        Some("accounts_receivable"),
    )
    .await;
    let revenue = create_account(app, owner, company, "Service Revenue", "revenue", Some("income")).await;
    let fee_expense = create_account(app, owner, company, "Merchant Fees", "expense", Some("other_expense")).await;
    // The chart templates seed this; clearing never auto-creates it (#58).
    create_account(app, owner, company, "Undeposited Funds", "asset", Some("cash")).await;

    TestApp::ok(
        app.run(
            owner,
            company,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "default_revenue_account_id": revenue,
            }),
        )
        .await,
    );

    ArSetup { ar, fee_expense }
}

async fn create_draft_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{ "description": "Consulting", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    id_of(&created, "invoice")
}

async fn create_posted_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let inv_id = create_draft_invoice(app, owner, company, contact, amount_cents, issue_date, due_date).await;
    TestApp::ok(
        app.confirm(owner, company, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    inv_id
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

fn mcp_error_json(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], true, "expected MCP tool error: {resp}");
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Ported from `spec/requests/api/books/payments_spec.rb`:
/// record (no GL), list filters (contact, received_at from/to), update, get,
/// apply (single, partial, multi-invoice), validation refusals (draft, void
/// invoice, void payment, pending payment, over-apply, exceeds invoice balance,
/// mixed customers, duplicate application).
#[tokio::test]
async fn record_list_update_and_apply_lifecycle() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_ar(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Northwind Trading").await;
    let other_customer = create_contact(&app, &owner, c, "Southwind Supply").await;

    // Record a payment (creates payment only, no journal entry).
    let je_before = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();

    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "payment_reference": "CHK-100",
                "method": "check",
                "received_at": "2026-01-20T12:00:00Z",
                "amount_cents": 50_000,
                "notes": "January payment",
                "originated_from": "visibooks",
            }),
        )
        .await,
    );
    let pay_id = id_of(&rec, "payment");
    assert_eq!(rec["payment"]["amount_cents"], 50_000);
    assert_eq!(rec["payment"]["unapplied_cents"], 50_000);
    assert_eq!(rec["payment"]["payment_reference"], "CHK-100");
    assert_eq!(rec["payment"]["method"], "check");
    assert_eq!(rec["payment"]["status"], "confirmed");
    assert_eq!(rec["payment"]["receipt_mode"], "bank_deposit");
    assert_eq!(rec["payment"]["originated_from"], "visibooks");
    assert_eq!(rec["payment"]["journal_entry_id"], Value::Null);

    let je_after = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(je_before, je_after, "payment.record must not create a journal entry");

    // Reject zero amount.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.record",
                json!({
                    "contact_id": customer,
                    "method": "cash",
                    "received_at": "2026-01-20T12:00:00Z",
                    "amount_cents": 0,
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // List filters: contact_id and received_at from/to.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": other_customer,
                "received_at": "2025-12-31T12:00:00Z",
                "amount_cents": 10_000,
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2027-01-01T12:00:00Z",
                "amount_cents": 20_000,
            }),
        )
        .await,
    );

    let by_contact = TestApp::ok(
        app.run(&owner, c, "payment.list", json!({ "contact_id": other_customer }))
            .await,
    );
    assert_eq!(by_contact["count"], 1);

    let by_range = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.list",
            json!({ "from": "2026-01-01", "to": "2026-12-31" }),
        )
        .await,
    );
    assert_eq!(by_range["count"], 1);
    assert_eq!(by_range["payments"][0]["id"], pay_id.to_string());

    // Update payment metadata.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.update",
            json!({ "id": pay_id, "notes": "Updated note" }),
        )
        .await,
    );
    assert_eq!(updated["payment"]["notes"], "Updated note");

    // Get payment returns active applications & history arrays.
    let fetched = TestApp::ok(app.run(&owner, c, "payment.get", json!({ "id": pay_id })).await);
    assert_eq!(fetched["payment"]["applications"], json!([]));
    assert_eq!(fetched["payment"]["application_history"], json!([]));

    // Pending payment CANNOT be applied (Don't carry over fix!).
    let pending_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-02-01",
                "amount_cents": 15_000,
                "status": "pending",
            }),
        )
        .await,
    );
    let pending_id = id_of(&pending_rec, "payment");

    let inv1 = create_posted_invoice(&app, &owner, c, customer, 20_000, "2026-01-10", "2026-02-10").await;
    let inv2 = create_posted_invoice(&app, &owner, c, customer, 10_000, "2026-01-12", "2026-02-12").await;
    let draft_inv = create_draft_invoice(&app, &owner, c, customer, 10_000, "2026-01-15", "2026-02-15").await;
    let other_inv = create_posted_invoice(&app, &owner, c, other_customer, 10_000, "2026-01-15", "2026-02-15").await;
    let void_inv = create_posted_invoice(&app, &owner, c, customer, 10_000, "2026-01-16", "2026-02-16").await;
    TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": void_inv })).await);

    // Pending payment refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pending_id,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "payment_pending"
    );

    // Confirm pending payment via payment.update -> now apply works!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.update",
            json!({ "id": pending_id, "status": "confirmed" }),
        )
        .await,
    );

    // Refuses draft invoice, void invoice, mixed customers, over-apply, exceeds invoice balance.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pending_id,
                    "applications": [{ "invoice_id": draft_inv, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "INVOICE_NOT_POSTED"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pending_id,
                    "applications": [{ "invoice_id": void_inv, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "INVOICE_NOT_POSTED"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pending_id,
                    "applications": [{ "invoice_id": other_inv, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "MIXED_CUSTOMERS"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pending_id,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 16_000 }],
                }),
            )
            .await
        ),
        "OVER_APPLIED"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pay_id,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 20_001 }],
                }),
            )
            .await
        ),
        "EXCEEDS_INVOICE_BALANCE"
    );

    // Apply one payment across multiple invoices (partial on inv1, full on inv2).
    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pending_id,
                "applications": [
                    { "invoice_id": inv1, "amount_cents": 5_000 },
                    { "invoice_id": inv2, "amount_cents": 10_000 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(applied["applied_cents"], 15_000);
    assert_eq!(applied["unapplied_cents"], 0);
    assert_eq!(applied["posts_to_ledger"], false);
    assert_eq!(applied["journal_entry_id"], Value::Null);
    assert_eq!(applied["payment"]["applications"].as_array().unwrap().len(), 2);

    // Verify `payment_applied` event emitted.
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    assert!(
        evs["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "payment_applied" && e["entity_id"] == pending_id.to_string())
    );

    // Verify invoice balances updated while document totals stay untouched.
    let inv1_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_after["invoice"]["total_cents"], 20_000);
    assert_eq!(inv1_after["invoice"]["amount_paid_cents"], 5_000);
    assert_eq!(inv1_after["invoice"]["balance_due_cents"], 15_000);

    let inv2_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2 })).await);
    assert_eq!(inv2_after["invoice"]["amount_paid_cents"], 10_000);
    assert_eq!(inv2_after["invoice"]["balance_due_cents"], 0);

    // Apply pay_id to inv1 once, then verify duplicate active application for the same (payment, invoice) is refused.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv1, "amount_cents": 5_000 }],
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pay_id,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 1_000 }],
                }),
            )
            .await
        ),
        "application_already_exists"
    );
}

/// Tests `payment.unapply`, append-only DB trigger, `invoice.void` seam replacement,
/// and `payment.void` permissions & history preservation.
#[tokio::test]
async fn unapply_void_invoice_seam_and_append_only_guard() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let _setup = setup_ar(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Cascade Goods").await;
    let inv = create_posted_invoice(&app, &owner, c, customer, 25_000, "2026-02-01", "2026-03-01").await;

    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-02-10",
                "amount_cents": 25_000,
            }),
        )
        .await,
    );
    let pay_id = id_of(&rec, "payment");

    let app_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv, "amount_cents": 10_000 }],
            }),
        )
        .await,
    );
    let app_id: Uuid = app_res["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    // Active payment application blocks `invoice.void` (replaces SEAM #73/#74).
    assert_eq!(
        code(app.confirm(&owner, c, "invoice.void", json!({ "id": inv })).await),
        "invoice_has_payments"
    );

    // Database trigger refuses DELETE on `payment_applications`.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("DELETE FROM payment_applications WHERE id = $1")
            .bind(app_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        let db_err = err.as_database_error().expect("pg check violation");
        assert_eq!(db_err.constraint(), Some("payment_applications_never_deleted"));
        tx.rollback().await.unwrap();
    }

    // Unapply voids the application, preserves it as history, recomputes invoice, and unblocks invoice.void!
    let unapplied = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.unapply",
            json!({ "application_id": app_id, "reason": "applied_to_wrong_invoice" }),
        )
        .await,
    );
    assert_eq!(unapplied["voided_application"]["status"], "voided");
    assert_eq!(
        unapplied["voided_application"]["void_reason"],
        "applied_to_wrong_invoice"
    );
    assert_eq!(unapplied["invoice"]["amount_paid_cents"], 0);
    assert_eq!(unapplied["invoice"]["balance_due_cents"], 25_000);
    assert_eq!(unapplied["payment"]["applications"], json!([]));
    assert_eq!(unapplied["payment"]["application_history"].as_array().unwrap().len(), 1);

    // Re-applying to the same invoice now succeeds (unique index is active-only).
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv, "amount_cents": 15_000 }],
            }),
        )
        .await,
    );

    // `payment.void` requires Control permission and person sign-off (viewer and agent refused).
    assert_eq!(
        code(app.preview(&viewer, c, "payment.void", json!({ "id": pay_id })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&agent, c, "payment.void", json!({ "id": pay_id })).await),
        "person_only"
    );

    // Confirmed void succeeds, preserves applications with `payment_voided`, recomputes invoice.
    let voided = TestApp::ok(app.confirm(&owner, c, "payment.void", json!({ "id": pay_id })).await);
    assert_eq!(voided["payment"]["status"], "void");
    assert_eq!(voided["payment"]["applications"], json!([]));
    assert_eq!(voided["voided_application_count"], 1);
    let history = voided["payment"]["application_history"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["status"], "voided");
    assert_eq!(history[1]["void_reason"], "payment_voided");
    assert_eq!(history[1]["voided_by_kind"], "person");

    // Invoice balance restored to full total, AND `invoice.void` now succeeds!
    let inv_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv })).await);
    assert_eq!(inv_after["invoice"]["amount_paid_cents"], 0);
    assert_eq!(inv_after["invoice"]["balance_due_cents"], 25_000);
    TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": inv })).await);

    // Applying a void payment is refused; voiding again is refused.
    let inv2 = create_posted_invoice(&app, &owner, c, customer, 5_000, "2026-02-02", "2026-03-02").await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({
                    "payment_id": pay_id,
                    "applications": [{ "invoice_id": inv2, "amount_cents": 5_000 }],
                }),
            )
            .await
        ),
        "payment_void"
    );
    assert_eq!(
        code(app.preview(&owner, c, "payment.void", json!({ "id": pay_id })).await),
        "payment_already_void"
    );
}

/// Ported from `spec/services/books/payments/apply_gl_spec.rb` and
/// `spec/services/books/payments/post_gl_entry_spec.rb`:
/// - `receipt_mode = clearing` posts Dr clearing (net of fee) / Dr fee / Cr A/R
/// - never posts against an arbitrary bank account
/// - prefers configured `payment_clearing_account_id`, else `Undeposited%` (never auto-created; see
///   `clearing_needs_an_account_and_posts_once`)
/// - auto-opens calendar month when missing
/// - closed month records `gl_status = failed` & `gl_error` with zero orphan drafts while application stands
/// - surfaced by `ledger.check_invariants` (`applied_payments_reached_the_ledger`, `total_minor`)
/// - `payment.post_gl` retries cleanly without doubling
/// - `payment.void` REVERSES the posted clearing JE (both open period and closed period via single period rule!)
#[tokio::test]
async fn clearing_gl_posting_fees_failure_retry_invariant_and_void_reversal() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let setup = setup_ar(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Summit Services").await;
    // Create a bank account to verify clearing NEVER posts against a bank account.
    let bank = create_account(&app, &owner, c, "Operating Checking", "asset", Some("bank")).await;

    // 1. Falls back to the seeded "Undeposited Funds", splits fee expense, and auto-opens calendar month!
    let inv1 = create_posted_invoice(&app, &owner, c, customer, 50_000, "2026-07-01", "2026-07-31").await;
    let pay1_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-08-10",
                "amount_cents": 50_000,
                "method": "card",
                "receipt_mode": "clearing",
                "fee_cents": 1_500,
                "fee_account_id": setup.fee_expense,
                "fee_description": "Card processing fee",
            }),
        )
        .await,
    );
    let pay1_id = id_of(&pay1_rec, "payment");
    let app1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay1_id,
                "applications": [{ "invoice_id": inv1, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    assert_eq!(app1["posts_to_ledger"], true);
    assert_eq!(app1["gl_status"], "posted");
    let je1_id: Uuid = app1["journal_entry_id"].as_str().unwrap().parse().unwrap();

    let je1 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je1_id })).await);
    assert_eq!(je1["journal_entry"]["entry_date"], "2026-08-10");
    let lines1 = je1["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines1.len(), 3);
    assert!(!lines1.iter().any(|l| l["account_id"] == bank.to_string()));
    assert!(
        lines1
            .iter()
            .any(|l| l["account_id"] == setup.ar.to_string() && l["side"] == "credit" && l["amount"] == 50_000)
    );
    assert!(
        lines1
            .iter()
            .any(|l| l["account_id"] == setup.fee_expense.to_string() && l["side"] == "debit" && l["amount"] == 1_500)
    );
    assert!(
        lines1
            .iter()
            .any(|l| l["account_name"] == "Undeposited Funds" && l["side"] == "debit" && l["amount"] == 48_500)
    );

    // 2. Voiding a clearing payment REVERSES its posted GL entry!
    let void1 = TestApp::ok(app.confirm(&owner, c, "payment.void", json!({ "id": pay1_id })).await);
    let rev1_id: Uuid = void1["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(void1["payment"]["gl_status"], "reversed");
    assert_eq!(void1["payment"]["reversal_entry_id"], rev1_id.to_string());

    let orig_je1 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je1_id })).await);
    assert_eq!(orig_je1["journal_entry"]["status"], "reversed");
    assert_eq!(orig_je1["journal_entry"]["reversed_by_id"], rev1_id.to_string());

    // 3. Prefers configured `payment_clearing_account_id` over Undeposited Funds!
    let custom_clearing = create_account(&app, &owner, c, "Payment Clearing", "asset", Some("other_asset")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "payment_clearing_account_id": custom_clearing }),
        )
        .await,
    );

    let inv2 = create_posted_invoice(&app, &owner, c, customer, 30_000, "2026-07-05", "2026-08-05").await;
    let pay2_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-07-10",
                "amount_cents": 30_000,
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );
    let pay2_id = id_of(&pay2_rec, "payment");
    let app2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay2_id,
                "applications": [{ "invoice_id": inv2, "amount_cents": 30_000 }],
            }),
        )
        .await,
    );
    let je2_id: Uuid = app2["journal_entry_id"].as_str().unwrap().parse().unwrap();
    let je2 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je2_id })).await);
    let lines2 = je2["journal_entry"]["lines"].as_array().unwrap();
    assert!(
        lines2
            .iter()
            .any(|l| l["account_id"] == custom_clearing.to_string() && l["side"] == "debit" && l["amount"] == 30_000)
    );

    // 4. Closed period records gl_status=failed, leaves zero orphan drafts, surfaces in invariant check, retries cleanly!
    let march_period = TestApp::ok(
        app.run(
            &owner,
            c,
            "period.create",
            json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
        )
        .await,
    );
    let march_id = id_of(&march_period, "period");
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": march_id })).await);

    let inv3 = create_posted_invoice(&app, &owner, c, customer, 50_000, "2026-02-15", "2026-03-15").await;
    let pay3_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-03-10",
                "amount_cents": 50_000,
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );
    let pay3_id = id_of(&pay3_rec, "payment");

    let app3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pay3_id,
                "applications": [{ "invoice_id": inv3, "amount_cents": 50_000 }],
            }),
        )
        .await,
    );
    assert_eq!(app3["journal_entry_id"], Value::Null);
    assert_eq!(app3["gl_status"], "failed");
    assert!(
        app3["gl_error"].as_str().unwrap().to_lowercase().contains("closed"),
        "expected closed error, got {}",
        app3["gl_error"]
    );
    // Application itself stands.
    let inv3_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv3 })).await);
    assert_eq!(inv3_after["invoice"]["balance_due_cents"], 0);

    // Zero orphan draft entries left behind!
    let drafts = TestApp::ok(app.run(&owner, c, "journal.list", json!({ "status": "draft" })).await);
    assert_eq!(drafts["journal_entries"].as_array().unwrap().len(), 0);

    // Surfaced by `ledger.check_invariants` (`applied_payments_reached_the_ledger`).
    let report = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    let failure = report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER)
        .expect("expected applied_payments_reached_the_ledger failure");
    assert_eq!(failure["severity"], "critical");
    assert_eq!(failure["evidence"]["total_minor"], 50_000);
    assert_eq!(failure["evidence"]["counts"]["customer payments"], 1);

    // Reopen March 2026 and retry via `payment.post_gl` -> posts once, idempotent!
    TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": march_id })).await);

    let retried = TestApp::ok(app.run(&owner, c, "payment.post_gl", json!({ "id": pay3_id })).await);
    assert_eq!(retried["posted"], true);
    assert_eq!(retried["gl_status"], "posted");
    assert!(retried["journal_entry_id"].is_string());

    // Second retry refuses without doubling the entry!
    assert_eq!(
        code(app.run(&owner, c, "payment.post_gl", json!({ "id": pay3_id })).await),
        "payment_gl_already_posted"
    );

    // Invariant check now passes!
    let clean_report = TestApp::ok(app.run(&owner, c, "ledger.check_invariants", empty()).await);
    assert_eq!(clean_report["ok"], true);
    assert!(
        clean_report["passed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER)
    );

    // 5. Close March again, then void pay3 -> void-reverses into open period using single period rule!
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": march_id })).await);
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 5, 12, 0, 0).unwrap());
    let void3 = TestApp::ok(app.confirm(&owner, c, "payment.void", json!({ "id": pay3_id })).await);
    let rev3_id: Uuid = void3["reversal_entry_id"].as_str().unwrap().parse().unwrap();
    let rev3 = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": rev3_id })).await);
    assert_eq!(rev3["journal_entry"]["entry_date"], "2026-04-05");
}

/// Ported from `spec/requests/api/v1/books/agent_ar_spec.rb` (`apply_customer_payment`):
/// - advertised as `apply_customer_payment` with `dry_run` defaulting to `true`
/// - dry-run by default changes nothing and reports balance_before_minor, balance_after_minor,
///   gl_recorded, and invoices_without_ledger_entry
/// - `dry_run: false` records confirmed payment and closes invoice in subledger without touching GL
/// - `post_gl: true` sets `receipt_mode = clearing` and posts GL
/// - refuses `EXCEEDS_INVOICE_BALANCE`, `MIXED_CUSTOMERS`, `INVOICE_NOT_POSTED` (leaving 0 payments),
///   `OVER_APPLIED`, `INVOICE_NOT_FOUND`, and read-only/read-scoped keys.
#[tokio::test]
async fn mcp_apply_customer_payment_matches_agent_ar_spec() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_ar(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Harbor Studio LLC").await;
    let other_customer = create_contact(&app, &owner, c, "Canyon Press LLC").await;
    let (_agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let (_ro_agent, ro_key) = app.agent(c, &owner, &[Permission::Read]).await;

    // 1. Advertised in tools/list under Rails verb name with dry_run default true.
    let list_resp = mcp(
        &app,
        &key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "apply_customer_payment")
        .expect("apply_customer_payment missing from tools/list");
    assert_eq!(tool["inputSchema"]["properties"]["dry_run"]["default"], true);

    // 2. Dry-runs by default and changes nothing.
    let inv = create_posted_invoice(&app, &owner, c, customer, 332_606, "2026-01-15", "2026-02-15").await;
    let dry = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "apply_customer_payment",
                "arguments": {
                    "applications": [{ "invoice_id": inv, "amount_minor": 332_606 }],
                    "received_at": "2026-03-05",
                }
            }
        }),
    )
    .await;
    let sc = &dry["result"]["structuredContent"];
    assert_eq!(sc["dry_run"], true);
    assert_eq!(sc["preview"], true);
    assert_eq!(sc["applications"][0]["balance_before_minor"], 332_606);
    assert_eq!(sc["applications"][0]["balance_after_minor"], 0);
    assert_eq!(sc["applications"][0]["gl_recorded"], true);
    assert_eq!(sc["invoices_without_ledger_entry"], 0);

    // Nothing persisted on dry run.
    let inv_check = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv })).await);
    assert_eq!(inv_check["invoice"]["balance_due_cents"], 332_606);
    let pays = TestApp::ok(app.run(&owner, c, "payment.list", empty()).await);
    assert_eq!(pays["count"], 0);

    // 3. Migrated invoice with NO journal entry flags gl_recorded=false & warning in preview!
    let no_je_inv = create_posted_invoice(&app, &owner, c, customer, 45_000, "2026-01-16", "2026-02-16").await;
    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query("UPDATE invoices SET journal_entry_id = NULL WHERE id = $1")
            .bind(no_je_inv)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let no_je_dry = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "apply_customer_payment",
                "arguments": {
                    "applications": [{ "invoice_id": no_je_inv, "amount_minor": 45_000 }],
                }
            }
        }),
    )
    .await;
    let no_je_sc = &no_je_dry["result"]["structuredContent"];
    assert_eq!(no_je_sc["applications"][0]["gl_recorded"], false);
    assert_eq!(no_je_sc["invoices_without_ledger_entry"], 1);
    assert!(
        no_je_sc["applications"][0]["warning"]
            .as_str()
            .unwrap()
            .contains("control account will not move")
    );

    // 4. Executes with dry_run=false, closes invoice in subledger, never touches ledger by default.
    let je_before = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();
    let commit = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "apply_customer_payment",
                "arguments": {
                    "applications": [{ "invoice_id": inv, "amount_minor": 332_606 }],
                    "received_at": "2026-03-05",
                    "method": "ach",
                    "reference": "ACH-900",
                    "memo": "Bank deposit settlement",
                    "dry_run": false,
                }
            }
        }),
    )
    .await;
    let csc = &commit["result"]["structuredContent"];
    assert_eq!(csc["dry_run"], false);
    assert_eq!(csc["posts_to_ledger"], false);
    assert!(csc["payment_id"].is_string());
    assert_eq!(csc["applications"][0]["balance_after_minor"], 0);
    assert_eq!(csc["payment"]["amount_cents"], 332_606);
    assert_eq!(csc["payment"]["payment_reference"], "ACH-900");
    assert_eq!(csc["payment"]["notes"], "Bank deposit settlement");

    let je_after = TestApp::ok(app.run(&owner, c, "journal.list", empty()).await)["journal_entries"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(je_before, je_after);

    // 5. Error codes: EXCEEDS_INVOICE_BALANCE, MIXED_CUSTOMERS, INVOICE_NOT_POSTED, OVER_APPLIED, INVOICE_NOT_FOUND.
    let inv_a = create_posted_invoice(&app, &owner, c, customer, 100_000, "2026-01-20", "2026-02-20").await;
    let inv_b = create_posted_invoice(&app, &owner, c, other_customer, 100_000, "2026-01-20", "2026-02-20").await;
    let draft = create_draft_invoice(&app, &owner, c, customer, 41_340, "2026-01-21", "2026-02-21").await;

    let err_exceeds = mcp_error_json(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "applications": [{ "invoice_id": inv_a, "amount_minor": 150_000 }],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_exceeds["code"], "EXCEEDS_INVOICE_BALANCE");

    let err_mixed = mcp_error_json(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "applications": [
                            { "invoice_id": inv_a, "amount_minor": 50_000 },
                            { "invoice_id": inv_b, "amount_minor": 50_000 },
                        ],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_mixed["code"], "MIXED_CUSTOMERS");

    let pays_before_draft = TestApp::ok(app.run(&owner, c, "payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap();
    let err_draft = mcp_error_json(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "applications": [{ "invoice_id": draft, "amount_minor": 41_340 }],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_draft["code"], "INVOICE_NOT_POSTED");
    // No half-made payment left in DB!
    let pays_after_draft = TestApp::ok(app.run(&owner, c, "payment.list", empty()).await)["count"]
        .as_u64()
        .unwrap();
    assert_eq!(pays_before_draft, pays_after_draft);

    let err_over = mcp_error_json(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "amount_minor": 10_000,
                        "applications": [{ "invoice_id": inv_a, "amount_minor": 20_000 }],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_over["code"], "OVER_APPLIED");

    let err_missing = mcp_error_json(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "applications": [{ "invoice_id": Uuid::now_v7(), "amount_minor": 1_000 }],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_missing["code"], "INVOICE_NOT_FOUND");

    // 6. Read-scoped key is refused.
    let err_ro = mcp_error_json(
        &mcp(
            &app,
            &ro_key,
            json!({
                "jsonrpc": "2.0", "id": 10, "method": "tools/call",
                "params": {
                    "name": "apply_customer_payment",
                    "arguments": {
                        "applications": [{ "invoice_id": inv_a, "amount_minor": 10_000 }],
                        "dry_run": false,
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_ro["code"], "mutation_not_authorized");

    // 7. post_gl: true creates a clearing payment and posts the GL entry.
    let gl_commit = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {
                "name": "apply_customer_payment",
                "arguments": {
                    "applications": [{ "invoice_id": inv_a, "amount_minor": 100_000 }],
                    "received_at": "2026-03-10",
                    "post_gl": true,
                    "dry_run": false,
                }
            }
        }),
    )
    .await;
    let gsc = &gl_commit["result"]["structuredContent"];
    assert_eq!(gsc["posts_to_ledger"], true);
    assert_eq!(gsc["receipt_mode"], "clearing");
    assert_eq!(gsc["gl_status"], "posted");
    assert!(gsc["journal_entry_id"].is_string());
}

/// Verifies the cash-basis store query `payments::list_active_applications_through`
/// (feeding #39) and `contact.merge` reassignment of `payments.contact_id`.
#[tokio::test]
async fn cash_basis_applications_query_and_contact_merge() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_ar(&app, &owner, c).await;

    let survivor = create_contact(&app, &owner, c, "Alpine Outfitters").await;
    let duplicate = create_contact(&app, &owner, c, "Alpine Outfitters LLC").await;

    let inv1 = create_posted_invoice(&app, &owner, c, survivor, 12_000, "2026-01-05", "2026-02-05").await;
    let inv2 = create_posted_invoice(&app, &owner, c, duplicate, 8_000, "2026-01-10", "2026-02-10").await;

    // Payment 1 applied on 2026-01-15.
    let p1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-01-15",
                "applications": [{ "invoice_id": inv1, "amount_cents": 7_000 }],
            }),
        )
        .await,
    );
    let p1_app_id: Uuid = p1["applications"][0]["id"].as_str().unwrap().parse().unwrap();

    // Payment 2 applied on 2026-02-20 to duplicate's invoice.
    let p2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-02-20",
                "applications": [{ "invoice_id": inv2, "amount_cents": 8_000 }],
            }),
        )
        .await,
    );
    let p2_id: Uuid = p2["payment_id"].as_str().unwrap().parse().unwrap();

    // Payment 3 applied on 2026-01-25 then unapplied (voided applications must be excluded).
    let p3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-01-25",
                "applications": [{ "invoice_id": inv1, "amount_cents": 5_000 }],
            }),
        )
        .await,
    );
    let p3_app_id: Uuid = p3["applications"][0]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, c, "payment.unapply", json!({ "application_id": p3_app_id }))
            .await,
    );

    // Cash-basis query as of 2026-01-31 returns only p1's active application!
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let jan = payments::list_active_applications_through(&mut tx, d(2026, 1, 31))
            .await
            .unwrap();
        assert_eq!(jan.len(), 1);
        assert_eq!(jan[0].application_id, p1_app_id);
        assert_eq!(jan[0].applied_on, d(2026, 1, 15));
        assert_eq!(jan[0].amount_cents, Cents(7_000));
        assert_eq!(jan[0].invoice_id, inv1);
        assert_eq!(jan[0].invoice_total_cents, Cents(12_000));

        let feb = payments::list_active_applications_through(&mut tx, d(2026, 2, 28))
            .await
            .unwrap();
        assert_eq!(feb.len(), 2);
        assert_eq!(feb[0].applied_on, d(2026, 1, 15));
        assert_eq!(feb[1].applied_on, d(2026, 2, 20));
        tx.rollback().await.unwrap();
    }

    // Contact merge reassigns `payments.contact_id` from duplicate to survivor.
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "contact.merge",
            json!({
                "survivor_contact_id": survivor,
                "merged_contact_id": duplicate,
            }),
        )
        .await,
    );

    let p2_after = TestApp::ok(app.run(&owner, c, "payment.get", json!({ "id": p2_id })).await);
    assert_eq!(p2_after["payment"]["contact_id"], survivor.to_string());
    let mut tx = app.store.begin(c).await.unwrap();
    let count: i64 = sqlx::query("SELECT COUNT(*)::bigint AS n FROM payments WHERE contact_id = $1")
        .bind(survivor)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 3);
    tx.rollback().await.unwrap();
}

/// Clearing posting with no clearing account records `gl_status = failed`
/// (`clearing_account_missing`) instead of creating an account, and retries
/// once one exists. A clearing payment posts ONE entry: applying more after it
/// posted is refused, so invoice balances and A/R in the ledger cannot drift.
#[tokio::test]
async fn clearing_needs_an_account_and_posts_once() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    let ar = create_account(
        &app,
        &owner,
        c,
        "Accounts Receivable",
        "asset",
        Some("accounts_receivable"),
    )
    .await;
    let revenue = create_account(&app, &owner, c, "Service Revenue", "revenue", Some("income")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "ar_account_id": ar, "default_revenue_account_id": revenue }),
        )
        .await,
    );
    let customer = create_contact(&app, &owner, c, "Ridge Works").await;
    let inv1 = create_posted_invoice(&app, &owner, c, customer, 40_000, "2026-04-01", "2026-04-30").await;
    let inv2 = create_posted_invoice(&app, &owner, c, customer, 20_000, "2026-04-02", "2026-04-30").await;

    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-04-15",
                "amount_cents": 60_000,
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );
    let pay = id_of(&rec, "payment");

    // No clearing account anywhere: the application stands, GL is recorded as failed.
    let applied = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({ "payment_id": pay, "applications": [{ "invoice_id": inv1, "amount_cents": 40_000 }] }),
        )
        .await,
    );
    assert_eq!(applied["gl_status"], "failed");
    assert!(applied["journal_entry_id"].is_null());
    let accounts = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    assert!(
        !accounts["accounts"].as_array().unwrap().iter().any(|a| a["name"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .starts_with("undeposited")),
        "clearing must not auto-create an account"
    );

    // While the entry has not posted, more can still be applied; the retry posts the full applied total.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({ "payment_id": pay, "applications": [{ "invoice_id": inv2, "amount_cents": 10_000 }] }),
        )
        .await,
    );
    let clearing = create_account(&app, &owner, c, "Payment Clearing", "asset", Some("cash")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "payment_clearing_account_id": clearing }),
        )
        .await,
    );
    let retried = TestApp::ok(app.run(&owner, c, "payment.post_gl", json!({ "id": pay })).await);
    assert_eq!(retried["gl_status"], "posted");
    let je_id: Uuid = retried["journal_entry_id"].as_str().unwrap().parse().unwrap();
    let je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    assert!(
        je["journal_entry"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["account_id"] == ar.to_string() && l["side"] == "credit" && l["amount"] == 50_000)
    );

    // Once posted, applying the remaining 10_000 would relieve inv2 without moving A/R: refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "payment.apply",
                json!({ "payment_id": pay, "applications": [{ "invoice_id": inv2, "amount_cents": 10_000 }] }),
            )
            .await
        ),
        "payment_already_posted"
    );
}

// ── Customer payment refund tests (issue #75) ─────────────────────────────────

async fn assert_trial_balance_ties(app: &TestApp, actor: &Actor, company: Uuid, as_of: &str) -> Value {
    let tb = TestApp::ok(
        app.run(actor, company, "report.trial_balance", json!({ "as_of": as_of }))
            .await,
    );
    assert_eq!(tb["in_balance"], true, "trial balance out of balance: {tb}");
    assert_eq!(
        tb["total_debits"], tb["total_credits"],
        "trial balance debits != credits: {tb}"
    );
    tb
}

/// Returns debit_total - credit_total for `account_id` from a trial balance response.
fn tb_net_debit(tb: &Value, account_id: Uuid) -> i64 {
    tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == account_id.to_string())
        .map(|a| a["debit_total"].as_i64().unwrap() - a["credit_total"].as_i64().unwrap())
        .unwrap_or(0)
}

async fn post_manual_entry(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    entry_date: &str,
    debit_account: Uuid,
    credit_account: Uuid,
    amount_cents: i64,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": entry_date,
                "memo": "Bank deposit",
                "lines": [
                    { "account_id": debit_account, "side": "debit", "amount": amount_cents },
                    { "account_id": credit_account, "side": "credit", "amount": amount_cents },
                ],
            }),
        )
        .await,
    );
    let je_id = id_of(&created, "journal_entry");
    TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": je_id })).await);
    je_id
}

/// Full refund (clearing payment) and partial refunds (bank deposit payment across
/// two invoices newest-first, plus cash_account_id override) with `concession: false`:
/// money leaves (Dr A/R, Cr bank/clearing), applications are unapplied newest-first,
/// invoices reopen, `payment_refunded` event is emitted, and trial balance ties after each.
#[tokio::test]
async fn refund_full_and_partial_non_concession_reopens_invoices_and_ties_trial_balance() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, c).await;
    let bank = create_account(&app, &owner, c, "Operating Bank", "asset", Some("bank")).await;
    let cash_override = create_account(&app, &owner, c, "Petty Cash", "asset", Some("cash")).await;
    let customer = create_contact(&app, &owner, c, "Northwind Trading").await;

    // Look up Undeposited Funds account ID created by setup_ar.
    let acct_list = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let clearing: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Undeposited Funds")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Part A: Clearing payment -> full refund (concession defaults to false).
    let inv1 = create_posted_invoice(&app, &owner, c, customer, 10_000, "2026-03-01", "2026-03-31").await;
    let p1_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-03-05",
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
            }),
        )
        .await,
    );
    let p1: Uuid = p1_res["payment_id"].as_str().unwrap().parse().unwrap();

    let tb_before = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_before, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_before, clearing), 10_000);

    let full_refund = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p1,
                "amount_cents": 10_000,
                "date": "2026-03-10",
                "reason": "Duplicate payment returned",
            }),
        )
        .await,
    );
    assert_eq!(full_refund["refund"]["amount_cents"], 10_000);
    assert_eq!(full_refund["refund"]["concession"], false);
    assert_eq!(full_refund["refund"]["cash_account_id"], clearing.to_string());
    assert!(full_refund["refund"]["credit_note_id"].is_null());
    assert_eq!(full_refund["refund"]["status"], "posted");
    assert_eq!(
        full_refund["refund"]["unapplied_applications"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(full_refund["payment"]["status"], "refunded");
    assert_eq!(full_refund["payment"]["refunded_cents"], 10_000);
    assert_eq!(full_refund["payment"]["refundable_cents"], 0);
    assert_eq!(full_refund["payment"]["unapplied_cents"], 0);
    assert_eq!(full_refund["payment"]["applications"].as_array().unwrap().len(), 0);
    assert_eq!(full_refund["payment"]["refunds"].as_array().unwrap().len(), 1);

    // Invoice 1 is open again and customer owes the full 10_000.
    let inv1_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_after["invoice"]["amount_paid_cents"], 0);
    assert_eq!(inv1_after["invoice"]["balance_due_cents"], 10_000);

    // Trial balance ties; A/R restored to 10_000, clearing back to 0.
    let tb_after_full = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_after_full, ar_setup.ar), 10_000);
    assert_eq!(tb_net_debit(&tb_after_full, clearing), 0);

    // `payment_refunded` event was recorded.
    let events = TestApp::ok(
        app.run(
            &owner,
            c,
            "event.list",
            json!({ "kind": "payment_refunded", "entity_id": p1 }),
        )
        .await,
    );
    assert_eq!(events["events"].as_array().unwrap().len(), 1);
    assert_eq!(events["events"][0]["payload"]["full_refund"], true);
    assert_eq!(events["events"][0]["payload"]["amount_cents"], 10_000);

    // Part B: Bank deposit payment applied to two invoices (inv2 older, inv3 newer)
    // -> partial refund unapplies newest first (inv3 completely, inv2 partially),
    //    then second partial refund with cash_account_id override completes full refund.
    let inv2 = create_posted_invoice(&app, &owner, c, customer, 6_000, "2026-03-02", "2026-03-31").await;
    let inv3 = create_posted_invoice(&app, &owner, c, customer, 4_000, "2026-03-03", "2026-03-31").await;

    let p2_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-03-06",
                "amount_cents": 10_000,
                "receipt_mode": "bank_deposit",
            }),
        )
        .await,
    );
    let p2 = id_of(&p2_rec, "payment");

    // Apply inv2 at t1 and inv3 at t2 (strictly newer).
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 6, 10, 0, 0).unwrap());
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({ "payment_id": p2, "applications": [{ "invoice_id": inv2, "amount_cents": 6_000 }] }),
        )
        .await,
    );
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 6, 11, 0, 0).unwrap());
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({ "payment_id": p2, "applications": [{ "invoice_id": inv3, "amount_cents": 4_000 }] }),
        )
        .await,
    );
    // Simulate the bank deposit categorized to A/R (Dr Operating Bank / Cr A/R).
    post_manual_entry(&app, &owner, c, "2026-03-06", bank, ar_setup.ar, 10_000).await;

    let tb_before_p2_refund = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_before_p2_refund, bank), 10_000);
    assert_eq!(tb_net_debit(&tb_before_p2_refund, ar_setup.ar), 10_000); // inv1 only

    // Partial refund of 7_000 (no cash_account_id -> resolves default bank account Operating Bank).
    let partial1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p2,
                "amount_cents": 7_000,
                "date": "2026-03-12",
                "reason": "Partial return",
                "concession": false,
            }),
        )
        .await,
    );
    assert_eq!(partial1["refund"]["cash_account_id"], bank.to_string());
    assert_eq!(partial1["payment"]["status"], "partially_refunded");
    assert_eq!(partial1["payment"]["refunded_cents"], 7_000);
    assert_eq!(partial1["payment"]["refundable_cents"], 3_000);
    assert_eq!(partial1["payment"]["unapplied_cents"], 0);

    let unapplied_list = partial1["refund"]["unapplied_applications"].as_array().unwrap();
    assert_eq!(unapplied_list.len(), 2);
    // Newest first: inv3 (4_000 full), then inv2 (3_000 partial with 3_000 replacement).
    assert_eq!(unapplied_list[0]["invoice_id"], inv3.to_string());
    assert_eq!(unapplied_list[0]["unapplied_cents"], 4_000);
    assert!(unapplied_list[0].get("replacement_application_id").is_none());
    assert_eq!(unapplied_list[1]["invoice_id"], inv2.to_string());
    assert_eq!(unapplied_list[1]["unapplied_cents"], 3_000);
    assert!(unapplied_list[1]["replacement_application_id"].is_string());

    let inv3_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv3 })).await);
    assert_eq!(inv3_after["invoice"]["amount_paid_cents"], 0);
    assert_eq!(inv3_after["invoice"]["balance_due_cents"], 4_000);
    let inv2_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2 })).await);
    assert_eq!(inv2_after["invoice"]["amount_paid_cents"], 3_000);
    assert_eq!(inv2_after["invoice"]["balance_due_cents"], 3_000);

    let tb_after_p1 = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_after_p1, bank), 3_000);
    assert_eq!(tb_net_debit(&tb_after_p1, ar_setup.ar), 17_000);

    // Second partial refund of 3_000 with explicit cash_account_id override -> payment becomes refunded.
    let partial2 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p2,
                "amount_cents": 3_000,
                "date": "2026-03-14",
                "reason": "Remaining refund in cash",
                "cash_account_id": cash_override,
            }),
        )
        .await,
    );
    assert_eq!(partial2["refund"]["cash_account_id"], cash_override.to_string());
    assert_eq!(partial2["payment"]["status"], "refunded");
    assert_eq!(partial2["payment"]["refunded_cents"], 10_000);
    assert_eq!(partial2["payment"]["refundable_cents"], 0);
    assert_eq!(partial2["payment"]["applications"].as_array().unwrap().len(), 0);

    let inv2_final = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2 })).await);
    assert_eq!(inv2_final["invoice"]["amount_paid_cents"], 0);
    assert_eq!(inv2_final["invoice"]["balance_due_cents"], 6_000);

    let tb_final = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_final, bank), 3_000);
    assert_eq!(tb_net_debit(&tb_final, cash_override), -3_000);
    assert_eq!(tb_net_debit(&tb_final, ar_setup.ar), 20_000);
}

/// Concession refunds (`concession: true`): after unapplying, creates, posts, and
/// applies a credit note for the same amount to those invoices via the existing
/// credit_note functions so invoices stay settled and the net GL effect is
/// Dr revenue / Cr cash (A/R nets to 0).
#[tokio::test]
async fn refund_concession_issues_credit_note_keeps_invoices_settled_and_nets_dr_revenue_cr_cash() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Harbor Logistics").await;

    let acct_list = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let clearing: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Undeposited Funds")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let revenue: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Service Revenue")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let inv1 = create_posted_invoice(&app, &owner, c, customer, 8_000, "2026-04-01", "2026-04-30").await;
    let inv2 = create_posted_invoice(&app, &owner, c, customer, 2_000, "2026-04-02", "2026-04-30").await;

    let p_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-04-05",
                "receipt_mode": "clearing",
                "applications": [
                    { "invoice_id": inv1, "amount_cents": 8_000 },
                    { "invoice_id": inv2, "amount_cents": 2_000 },
                ],
            }),
        )
        .await,
    );
    let payment_id: Uuid = p_res["payment_id"].as_str().unwrap().parse().unwrap();

    // Partial concession refund of 5_000.
    let r1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": payment_id,
                "amount_cents": 5_000,
                "date": "2026-04-10",
                "reason": "Goodwill service adjustment",
                "concession": true,
            }),
        )
        .await,
    );
    assert_eq!(r1["refund"]["concession"], true);
    let cn1_id: Uuid = r1["credit_note_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(r1["refund"]["credit_note_id"], cn1_id.to_string());
    assert_eq!(r1["payment"]["status"], "partially_refunded");
    assert_eq!(r1["payment"]["refunded_cents"], 5_000);

    // Credit note is posted, linked to refunded_payment_id, and fully applied.
    let cn1 = TestApp::ok(app.run(&owner, c, "credit_note.get", json!({ "id": cn1_id })).await);
    assert_eq!(cn1["credit_note"]["status"], "posted");
    assert_eq!(cn1["credit_note"]["refunded_payment_id"], payment_id.to_string());
    assert_eq!(cn1["credit_note"]["total_cents"], 5_000);
    assert_eq!(cn1["credit_note"]["amount_applied_cents"], 5_000);
    assert_eq!(cn1["credit_note"]["balance_remaining_cents"], 0);

    // Both invoices remain settled (balance_due_cents == 0).
    let inv1_mid = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_mid["invoice"]["amount_paid_cents"], 8_000);
    assert_eq!(inv1_mid["invoice"]["balance_due_cents"], 0);
    let inv2_mid = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2 })).await);
    assert_eq!(inv2_mid["invoice"]["amount_paid_cents"], 2_000);
    assert_eq!(inv2_mid["invoice"]["balance_due_cents"], 0);

    // Net GL: A/R = 0, Clearing = +5_000 debit, Revenue = -5_000 (5_000 credit).
    let tb_mid = assert_trial_balance_ties(&app, &owner, c, "2026-04-30").await;
    assert_eq!(tb_net_debit(&tb_mid, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_mid, clearing), 5_000);
    assert_eq!(tb_net_debit(&tb_mid, revenue), -5_000);

    // Remaining 5_000 concession refund brings payment to refunded, invoices still settled, net GL 0.
    let r2 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": payment_id,
                "amount_cents": 5_000,
                "date": "2026-04-12",
                "reason": "Full concession",
                "concession": true,
            }),
        )
        .await,
    );
    assert_eq!(r2["payment"]["status"], "refunded");
    assert_eq!(r2["payment"]["refunded_cents"], 10_000);
    let inv1_end = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_end["invoice"]["balance_due_cents"], 0);
    let inv2_end = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2 })).await);
    assert_eq!(inv2_end["invoice"]["balance_due_cents"], 0);

    let tb_end = assert_trial_balance_ties(&app, &owner, c, "2026-04-30").await;
    assert_eq!(tb_net_debit(&tb_end, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_end, clearing), 0);
    assert_eq!(tb_net_debit(&tb_end, revenue), 0);
}

/// Refund dated in an open period after the payment's original period has closed:
/// refunding in the closed period is refused (`period_closed`), while refunding on
/// a date in the subsequent open period succeeds and both period trial balances tie.
#[tokio::test]
async fn refund_in_open_period_after_payment_period_closed() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Summit Builders").await;

    let acct_list = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let clearing: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Undeposited Funds")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let inv = create_posted_invoice(&app, &owner, c, customer, 15_000, "2026-01-10", "2026-01-31").await;
    let p_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-01-15",
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv, "amount_cents": 15_000 }],
            }),
        )
        .await,
    );
    let payment_id: Uuid = p_res["payment_id"].as_str().unwrap().parse().unwrap();

    // Find and close the January 2026 period.
    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan_period_id: Uuid = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan_period_id })).await);

    // Refunding on a date inside closed January is refused.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 15_000,
                    "date": "2026-01-20",
                    "reason": "Late refund",
                }),
            )
            .await
        ),
        "period_locked"
    );

    // Refunding on a date in open February succeeds via find_or_create_open_period_for_date.
    let refunded = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": payment_id,
                "amount_cents": 15_000,
                "date": "2026-02-05",
                "reason": "Post-close refund",
            }),
        )
        .await,
    );
    assert_eq!(refunded["payment"]["status"], "refunded");
    assert_eq!(refunded["refund"]["refund_date"], "2026-02-05");

    // January trial balance is untouched; February trial balance reflects the refund and ties.
    let tb_jan = assert_trial_balance_ties(&app, &owner, c, "2026-01-31").await;
    assert_eq!(tb_net_debit(&tb_jan, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_jan, clearing), 15_000);

    let tb_feb = assert_trial_balance_ties(&app, &owner, c, "2026-02-28").await;
    assert_eq!(tb_net_debit(&tb_feb, ar_setup.ar), 15_000);
    assert_eq!(tb_net_debit(&tb_feb, clearing), 0);
}

/// `payment.refund_void` reverses the refund entry, restores the unapplied payment
/// applications, voids the concession credit note when present, restores payment
/// status and trial balance, and refuses in a closed period.
#[tokio::test]
async fn refund_then_void_restores_applications_voids_credit_note_and_refuses_in_closed_period() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Cascadia Supply").await;

    let acct_list = TestApp::ok(app.run(&owner, c, "account.list", empty()).await);
    let clearing: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Undeposited Funds")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let revenue: Uuid = acct_list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Service Revenue")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Case 1: Non-concession partial refund -> void restores application & balances.
    let inv1 = create_posted_invoice(&app, &owner, c, customer, 12_000, "2026-05-01", "2026-05-31").await;
    let p1_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-05-05",
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv1, "amount_cents": 12_000 }],
            }),
        )
        .await,
    );
    let p1: Uuid = p1_res["payment_id"].as_str().unwrap().parse().unwrap();

    let ref1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p1,
                "amount_cents": 4_000,
                "date": "2026-05-10",
                "reason": "Mistaken refund",
            }),
        )
        .await,
    );
    let ref1_id: Uuid = ref1["refund"]["id"].as_str().unwrap().parse().unwrap();
    assert_trial_balance_ties(&app, &owner, c, "2026-05-31").await;

    let inv1_mid = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_mid["invoice"]["amount_paid_cents"], 8_000);
    assert_eq!(inv1_mid["invoice"]["balance_due_cents"], 4_000);

    let voided1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund_void",
            json!({
                "refund_id": ref1_id,
                "reason": "Entered in error",
            }),
        )
        .await,
    );
    assert_eq!(voided1["refund"]["status"], "voided");
    assert!(voided1["reversal_entry_id"].is_string());
    assert_eq!(voided1["restored_application_count"], 1);
    assert_eq!(voided1["payment"]["status"], "confirmed");
    assert_eq!(voided1["payment"]["refunded_cents"], 0);
    assert_eq!(voided1["payment"]["refundable_cents"], 12_000);

    let inv1_restored = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_restored["invoice"]["amount_paid_cents"], 12_000);
    assert_eq!(inv1_restored["invoice"]["balance_due_cents"], 0);

    let tb_after_v1 = assert_trial_balance_ties(&app, &owner, c, "2026-05-31").await;
    assert_eq!(tb_net_debit(&tb_after_v1, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_after_v1, clearing), 12_000);
    assert_eq!(tb_net_debit(&tb_after_v1, revenue), -12_000);

    // Re-voiding an already voided refund is refused.
    assert_eq!(
        code(
            app.preview(&owner, c, "payment.refund_void", json!({ "refund_id": ref1_id }))
                .await
        ),
        "refund_already_voided"
    );

    // Case 2: Concession partial refund -> void unapplies & voids credit note, restores payment app.
    let ref2 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p1,
                "amount_cents": 5_000,
                "date": "2026-05-12",
                "reason": "Concession entered in error",
                "concession": true,
            }),
        )
        .await,
    );
    let ref2_id: Uuid = ref2["refund"]["id"].as_str().unwrap().parse().unwrap();
    let cn_id: Uuid = ref2["credit_note_id"].as_str().unwrap().parse().unwrap();
    assert_trial_balance_ties(&app, &owner, c, "2026-05-31").await;

    let voided2 = TestApp::ok(
        app.confirm(&owner, c, "payment.refund_void", json!({ "refund_id": ref2_id }))
            .await,
    );
    assert_eq!(voided2["refund"]["status"], "voided");
    assert!(voided2["credit_note_reversal_entry_id"].is_string());
    assert_eq!(voided2["payment"]["status"], "confirmed");
    assert_eq!(voided2["payment"]["refunded_cents"], 0);

    let cn_after = TestApp::ok(app.run(&owner, c, "credit_note.get", json!({ "id": cn_id })).await);
    assert_eq!(cn_after["credit_note"]["status"], "void");
    assert_eq!(cn_after["credit_note"]["amount_applied_cents"], 0);

    let inv1_after_cn_void = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv1 })).await);
    assert_eq!(inv1_after_cn_void["invoice"]["amount_paid_cents"], 12_000);
    assert_eq!(inv1_after_cn_void["invoice"]["balance_due_cents"], 0);

    let tb_after_v2 = assert_trial_balance_ties(&app, &owner, c, "2026-05-31").await;
    assert_eq!(tb_net_debit(&tb_after_v2, ar_setup.ar), 0);
    assert_eq!(tb_net_debit(&tb_after_v2, clearing), 12_000);
    assert_eq!(tb_net_debit(&tb_after_v2, revenue), -12_000);

    // Case 3: Refund in May -> close May -> payment.refund_void is refused with `period_closed`.
    let ref3 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": p1,
                "amount_cents": 3_000,
                "date": "2026-05-15",
                "reason": "Final refund before close",
            }),
        )
        .await,
    );
    let ref3_id: Uuid = ref3["refund"]["id"].as_str().unwrap().parse().unwrap();

    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let may_period_id: Uuid = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-05-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": may_period_id })).await);

    assert_eq!(
        code(
            app.preview(&owner, c, "payment.refund_void", json!({ "refund_id": ref3_id }))
                .await
        ),
        "period_closed"
    );
}

/// Refusals, permissions (`Control` + `person_only`), no `notify_customer` field,
/// over-refundable guard, void-payment guard (`payment_refunded`), and DB
/// append-only trigger on `payment_refunds`.
#[tokio::test]
async fn refund_refusals_permissions_and_void_payment_blocked_by_refund() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let _ar_setup = setup_ar(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Redwood Labs").await;

    let inv = create_posted_invoice(&app, &owner, c, customer, 10_000, "2026-06-01", "2026-06-30").await;
    let p_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-06-05",
                "receipt_mode": "clearing",
                "applications": [{ "invoice_id": inv, "amount_cents": 10_000 }],
            }),
        )
        .await,
    );
    let payment_id: Uuid = p_res["payment_id"].as_str().unwrap().parse().unwrap();

    // Non-control person (Viewer) is refused.
    assert_eq!(
        code(
            app.preview(
                &viewer,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 1_000,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "forbidden"
    );

    // Agent cannot execute person_only `payment.refund`.
    let (agent, _key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    assert_eq!(
        code(
            app.preview(
                &agent,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 1_000,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "person_only"
    );

    // Legacy unused `notify_customer` flag is rejected (deny_unknown_fields).
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 1_000,
                    "date": "2026-06-10",
                    "notify_customer": true,
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Amount == 0 or negative is refused.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 0,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Refund over payment amount is refused with `exceeds_refundable`.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 10_001,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "exceeds_refundable"
    );

    // Partial refund of 6_000 succeeds; requesting 4_001 next is refused with `exceeds_refundable`.
    let r1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({
                "payment_id": payment_id,
                "amount_cents": 6_000,
                "date": "2026-06-10",
                "reason": "Partial",
            }),
        )
        .await,
    );
    let r1_id: Uuid = r1["refund"]["id"].as_str().unwrap().parse().unwrap();

    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": payment_id,
                    "amount_cents": 4_001,
                    "date": "2026-06-11",
                }),
            )
            .await
        ),
        "exceeds_refundable"
    );

    // Voiding a payment that has refunds is refused with `payment_refunded`.
    assert_eq!(
        code(
            app.preview(&owner, c, "payment.void", json!({ "id": payment_id }))
                .await
        ),
        "payment_refunded"
    );

    // DB append-only guard refuses DELETE on payment_refunds.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let err = sqlx::query("DELETE FROM payment_refunds WHERE id = $1")
            .bind(r1_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("payment_refunds rows cannot be deleted"));
        tx.rollback().await.unwrap();
    }

    // Refunding a pending or void payment is refused.
    let pending_rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-06-05",
                "amount_cents": 2_000,
                "status": "pending",
            }),
        )
        .await,
    );
    let pending_id = id_of(&pending_rec, "payment");
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": pending_id,
                    "amount_cents": 1_000,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "payment_pending"
    );

    TestApp::ok(
        app.confirm(&owner, c, "payment.void", json!({ "id": pending_id }))
            .await,
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "payment.refund",
                json!({
                    "payment_id": pending_id,
                    "amount_cents": 1_000,
                    "date": "2026-06-10",
                }),
            )
            .await
        ),
        "payment_void"
    );

    // Once the refund is voided, voiding the payment succeeds cleanly.
    TestApp::ok(
        app.confirm(&owner, c, "payment.refund_void", json!({ "refund_id": r1_id }))
            .await,
    );
    let voided_pmt = TestApp::ok(
        app.confirm(&owner, c, "payment.void", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(voided_pmt["payment"]["status"], "void");
    assert_trial_balance_ties(&app, &owner, c, "2026-06-30").await;
}

/// A refund takes the payment's unapplied money first: returning an
/// overpayment reopens no invoice, and only the shortfall comes back off
/// applications. A concession with nothing to take back off an invoice is
/// refused, and A/R aging still shows a partly refunded payment's remainder.
/// A clearing payment's unapplied money was never booked, so refunding only
/// that is refused.
#[tokio::test]
async fn refund_returns_unapplied_money_first_and_aging_keeps_the_remainder() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, c).await;
    let bank = create_account(&app, &owner, c, "Operating Bank", "asset", Some("bank")).await;
    let customer = create_contact(&app, &owner, c, "Overpaying Customer").await;

    // Clearing payment: its unapplied 4_000 never reached the ledger.
    let inv_c = create_posted_invoice(&app, &owner, c, customer, 6_000, "2026-03-01", "2026-03-31").await;
    let pay_c = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-03-05",
                "receipt_mode": "clearing",
                "amount_cents": 10_000,
                "applications": [{ "invoice_id": inv_c, "amount_cents": 6_000 }],
            }),
        )
        .await,
    );
    let pc: Uuid = pay_c["payment_id"].as_str().unwrap().parse().unwrap();
    let refused = app
        .confirm(
            &owner,
            c,
            "payment.refund",
            json!({ "payment_id": pc, "amount_cents": 3_000, "date": "2026-03-10" }),
        )
        .await;
    assert_eq!(code(refused), "unapplied_clearing_money_not_booked");
    // 5_000 from clearing: 4_000 unapplied (not posted) plus 1_000 off the invoice.
    let rc = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({ "payment_id": pc, "amount_cents": 5_000, "date": "2026-03-10" }),
        )
        .await,
    );
    assert_eq!(rc["refund"]["unapplied_applications"][0]["unapplied_cents"], 1_000);
    let inv_c_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_c })).await);
    assert_eq!(inv_c_after["invoice"]["balance_due_cents"], 1_000);
    let tb_c = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb_c, ar_setup.ar), 1_000);

    // Bank-deposit payment: the whole deposit relieved A/R.
    let inv = create_posted_invoice(&app, &owner, c, customer, 6_000, "2026-03-01", "2026-03-31").await;
    let pay = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-03-05",
                "receipt_mode": "bank_deposit",
                "amount_cents": 10_000,
                "applications": [{ "invoice_id": inv, "amount_cents": 6_000 }],
            }),
        )
        .await,
    );
    let p: Uuid = pay["payment_id"].as_str().unwrap().parse().unwrap();
    post_manual_entry(&app, &owner, c, "2026-03-05", bank, ar_setup.ar, 10_000).await;

    // Concession on money that never paid an invoice is refused.
    let refused = app
        .confirm(
            &owner,
            c,
            "payment.refund",
            json!({ "payment_id": p, "amount_cents": 3_000, "date": "2026-03-10", "concession": true }),
        )
        .await;
    assert_eq!(code(refused), "nothing_to_concede");

    // 3_000 of the 4_000 overpayment goes back; the invoice stays paid.
    let r1 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({ "payment_id": p, "amount_cents": 3_000, "date": "2026-03-10" }),
        )
        .await,
    );
    assert_eq!(r1["refund"]["unapplied_applications"].as_array().unwrap().len(), 0);
    assert_eq!(r1["payment"]["status"], "partially_refunded");
    assert_eq!(r1["payment"]["unapplied_cents"], 1_000);
    let inv_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv })).await);
    assert_eq!(inv_after["invoice"]["balance_due_cents"], 0);

    let aging = TestApp::ok(
        app.run(&owner, c, "report.ar_aging", json!({ "as_of": "2026-03-31" }))
            .await,
    );
    let usd = &aging["currencies"].as_array().unwrap()[0];
    assert_eq!(usd["totals"]["unapplied_payments_cents"], 1_000);

    // 3_000 more: 1_000 unapplied first, then 2_000 off the invoice.
    let r2 = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "payment.refund",
            json!({ "payment_id": p, "amount_cents": 3_000, "date": "2026-03-12" }),
        )
        .await,
    );
    let unapplied = r2["refund"]["unapplied_applications"].as_array().unwrap();
    assert_eq!(unapplied.len(), 1);
    assert_eq!(unapplied[0]["unapplied_cents"], 2_000);
    let inv_final = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv })).await);
    assert_eq!(inv_final["invoice"]["balance_due_cents"], 2_000);

    // A/R: 1_000 still owed on the clearing invoice plus 2_000 on this one.
    let tb = assert_trial_balance_ties(&app, &owner, c, "2026-03-31").await;
    assert_eq!(tb_net_debit(&tb, ar_setup.ar), 3_000);
    assert_eq!(tb_net_debit(&tb, bank), 4_000);
}
