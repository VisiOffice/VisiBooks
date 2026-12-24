//! Integration tests for the Payvy ledger API for vendor payments (Issue #96):
//! - Ported from Rails `payvy_ledger_spec.rb` and `ledger_concurrency_spec.rb`.
//! - Covers `PUT /api/v1/books/vendor_payments/by_external/payvy/:external_id`,
//!   `PUT .../bank_reference`, `POST .../void`, and
//!   `POST /api/v1/books/payvy/vendor_payments/:id/void`.
//! - Covers idempotency, `bank_reference` hash exclusion & set-once semantics,
//!   all five Payvy methods, validation & atomic rollback on GL failure,
//!   clearing settlement net-to-zero and void refusal while settled,
//!   append-only `bill_applications` history with `payvy_payment_voided` and
//!   `voided_on`, closed-period void reversals, true Postgres concurrency
//!   overlap, and `409 BUSY` on lock timeout.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{NaiveDate, TimeZone, Utc};
use common::TestApp;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invariants::CHECK_CLEARING_COMES_BACK_TO_ZERO;
use visibooks_domain::payvy::PayvyReceiptKind;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::{bills, payvy, vendor_payments};

struct Fixture {
    app: TestApp,
    owner: Actor,
    company: Uuid,
    key: String,
    vendor_id: Uuid,
    expense_id: Uuid,
    ap_id: Uuid,
    bank_id: Uuid,
    cash_id: Uuid,
    clearing_id: Uuid,
}

async fn setup() -> Option<Fixture> {
    let app = TestApp::new().await?;
    let owner = app.person("Morgan Controller").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let ap = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "2000",
                "name": "Accounts Payable",
                "account_type": "liability",
                "sub_type": "accounts_payable"
            }),
        )
        .await,
    );
    let ap_id = Uuid::parse_str(ap["account"]["id"].as_str().unwrap()).unwrap();

    let clearing = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1150",
                "name": "Undeposited Funds",
                "account_type": "asset",
                "sub_type": "clearing"
            }),
        )
        .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            company,
            "settings.update",
            json!({
                "ap_account_id": ap_id,
                "payment_clearing_account_id": clearing_id
            }),
        )
        .await,
    );

    let expense = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "5200",
                "name": "Shop Supplies",
                "account_type": "expense",
                "sub_type": "other_expense"
            }),
        )
        .await,
    );
    let expense_id = Uuid::parse_str(expense["account"]["id"].as_str().unwrap()).unwrap();

    let bank = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1010",
                "name": "Operating Checking",
                "account_type": "asset",
                "sub_type": "bank"
            }),
        )
        .await,
    );
    let bank_id = Uuid::parse_str(bank["account"]["id"].as_str().unwrap()).unwrap();

    let cash = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "1020",
                "name": "Petty Cash",
                "account_type": "asset",
                "sub_type": "cash"
            }),
        )
        .await,
    );
    let cash_id = Uuid::parse_str(cash["account"]["id"].as_str().unwrap()).unwrap();

    let vendor = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Redwood Fabrication LLC",
                "contact_type": "vendor",
                "email": "ar@redwood-fab.example"
            }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();

    let (_actor, key) = app.agent(company, &owner, &[Permission::Read, Permission::Post]).await;

    Some(Fixture {
        app,
        owner,
        company,
        key,
        vendor_id,
        expense_id,
        ap_id,
        bank_id,
        cash_id,
        clearing_id,
    })
}

impl Fixture {
    async fn http(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.http_with_token(method, path, &self.key, body).await
    }

    async fn http_with_token(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let builder = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {bearer}"));
        let req = match body {
            Some(v) => builder
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = visibooks_server::router(self.app.state.clone())
            .oneshot(req)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("non-JSON response ({status}): {e}: {}", String::from_utf8_lossy(&bytes)));
        (status, parsed)
    }

    async fn posted_bill(&self, ext_id: &str, invoice_number: &str, amount_cents: i64) -> Uuid {
        let (status, body) = self
            .http(
                Method::PUT,
                &format!("/api/v1/books/bills/by_external/payvy/{ext_id}"),
                Some(json!({
                    "bill": {
                        "contact_id": self.vendor_id,
                        "vendor_invoice_number": invoice_number,
                        "issue_date": "2026-11-12",
                        "due_date": "2026-11-26",
                        "currency": "USD",
                        "lines": [{
                            "account_id": self.expense_id,
                            "amount_cents": amount_cents,
                            "description": "Shop materials"
                        }]
                    }
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "unexpected bill post response: {body}");
        Uuid::parse_str(body["data"]["id"].as_str().unwrap()).unwrap()
    }

    fn payment_body(&self, apps: &[(Uuid, i64)]) -> Value {
        let total: i64 = apps.iter().map(|(_, amt)| *amt).sum();
        let applications: Vec<Value> = apps
            .iter()
            .map(|(bill_id, amt)| json!({ "bill_id": bill_id, "amount_cents": amt }))
            .collect();
        json!({
            "contact_id": self.vendor_id,
            "bank_account_id": self.bank_id,
            "method": "ach",
            "paid_on": "2026-11-12",
            "currency": "USD",
            "amount_cents": total,
            "applications": applications
        })
    }

    async fn put_payment(&self, ext_id: &str, payment: Value) -> (StatusCode, Value) {
        self.http(
            Method::PUT,
            &format!("/api/v1/books/vendor_payments/by_external/payvy/{ext_id}"),
            Some(json!({ "payment": payment })),
        )
        .await
    }

    async fn put_bank_reference(&self, ext_id: &str, body: Value) -> (StatusCode, Value) {
        self.http(
            Method::PUT,
            &format!("/api/v1/books/vendor_payments/by_external/payvy/{ext_id}/bank_reference"),
            Some(body),
        )
        .await
    }

    async fn void_payment_by_ext(&self, ext_id: &str) -> (StatusCode, Value) {
        self.http(
            Method::POST,
            &format!("/api/v1/books/vendor_payments/by_external/payvy/{ext_id}/void"),
            Some(json!({})),
        )
        .await
    }

    async fn void_payment_by_id(&self, id: &str) -> (StatusCode, Value) {
        self.http(
            Method::POST,
            &format!("/api/v1/books/payvy/vendor_payments/{id}/void"),
            Some(json!({})),
        )
        .await
    }

    async fn void_bill_by_ext(&self, ext_id: &str) -> (StatusCode, Value) {
        self.http(
            Method::POST,
            &format!("/api/v1/books/bills/by_external/payvy/{ext_id}/void"),
            Some(json!({})),
        )
        .await
    }

    async fn count_vendor_payments(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM vendor_payments")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }

    async fn count_bill_applications(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM bill_applications")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }

    async fn count_entries(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM journal_entries")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }

    async fn count_payment_receipts(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM payvy_receipts WHERE kind = 'vendor_payment'")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }

    async fn count_outbox_emails(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM email_outbox")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }

    async fn trial_balance_net(&self, as_of: &str, account_id: Uuid) -> i64 {
        let tb = TestApp::ok(
            self.app
                .run(
                    &self.owner,
                    self.company,
                    "report.trial_balance",
                    json!({ "as_of": as_of }),
                )
                .await,
        );
        let rows = tb["accounts"].as_array().unwrap();
        let Some(row) = rows.iter().find(|r| r["account_id"] == account_id.to_string()) else {
            return 0;
        };
        let debits = row["debit_total"].as_i64().unwrap();
        let credits = row["credit_total"].as_i64().unwrap();
        debits - credits
    }
}

#[tokio::test]
async fn records_one_payment_across_three_bills_posts_clearing_once_and_replays() {
    let Some(fx) = setup().await else { return };

    let b1 = fx.posted_bill("bill-m1", "RF-101", 21000).await;
    let b2 = fx.posted_bill("bill-m2", "RF-102", 34000).await;
    let b3 = fx.posted_bill("bill-m3", "RF-103", 15000).await;
    let entries_before = fx.count_entries().await;

    let body = fx.payment_body(&[(b3, 15000), (b1, 21000), (b2, 34000)]);
    let (status, resp) = fx.put_payment("pay-multi-1", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payment_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();
    let je_id = Uuid::parse_str(resp["data"]["journal_entry_id"].as_str().unwrap()).unwrap();
    assert_eq!(resp["data"]["external_id"], "pay-multi-1");
    assert_eq!(resp["data"]["status"], "confirmed");

    // Exactly one clearing journal entry posted (Dr AP / Cr Payment Clearing),
    // no bank account posting, and zero vendor remittance emails.
    assert_eq!(fx.count_entries().await, entries_before + 1);
    assert_eq!(fx.count_outbox_emails().await, 0);

    let je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": je_id }))
            .await,
    );
    assert_eq!(je["journal_entry"]["status"], "posted");
    let lines = je["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert!(
        lines
            .iter()
            .any(|l| l["account_id"] == fx.ap_id.to_string() && l["side"] == "debit" && l["amount"] == 70000)
    );
    assert!(
        lines
            .iter()
            .any(|l| l["account_id"] == fx.clearing_id.to_string() && l["side"] == "credit" && l["amount"] == 70000)
    );
    assert!(
        lines.iter().all(|l| l["account_id"] != fx.bank_id.to_string()),
        "bank_account_id must not cause a bank posting"
    );

    // Receipt records `bank_account_id` and links to `payment_id`.
    let mut tx = fx.app.store.begin(fx.company).await.unwrap();
    let receipts = payvy::list(&mut tx, Some(PayvyReceiptKind::VendorPayment))
        .await
        .unwrap();
    tx.rollback().await.ok();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].resource_id, Some(payment_id));
    assert_eq!(receipts[0].bank_account_id, Some(fx.bank_id));

    // All three bills have 0 remaining balance, and payment carries 3 active apps.
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(detail["vendor_payment"]["external_source"], "payvy");
    assert_eq!(detail["vendor_payment"]["external_id"], "pay-multi-1");
    assert_eq!(detail["vendor_payment"]["applications"].as_array().unwrap().len(), 3);
    for bid in [b1, b2, b3] {
        let bd = TestApp::ok(
            fx.app
                .run(&fx.owner, fx.company, "bill.get", json!({ "id": bid }))
                .await,
        );
        assert_eq!(bd["bill"]["balance_due_cents"], 0);
    }

    // Reordered JSON keys replay with 200 OK and zero new journal entries.
    let reordered_raw = format!(
        r#"{{"payment":{{"applications":[{{"amount_cents":15000,"bill_id":"{b3}"}},{{"amount_cents":21000,"bill_id":"{b1}"}},{{"amount_cents":34000,"bill_id":"{b2}"}}],"amount_cents":70000,"currency":"USD","paid_on":"2026-11-12","method":"ach","bank_account_id":"{}","contact_id":"{}"}}}}"#,
        fx.bank_id, fx.vendor_id
    );
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/v1/books/vendor_payments/by_external/payvy/pay-multi-1")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(reordered_raw))
        .unwrap();
    let r = visibooks_server::router(fx.app.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let rv: Value = serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rv["data"]["id"], payment_id.to_string());
    assert_eq!(fx.count_entries().await, entries_before + 1);

    // Retry may fill an initially absent bank_reference.
    let mut with_ref = body.clone();
    with_ref["bank_reference"] = json!("ach-trace-8841");
    let (status, resp) = fx.put_payment("pay-multi-1", with_ref).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(detail["vendor_payment"]["payment_reference"], "ach-trace-8841");

    // Replaying without bank_reference keeps the recorded reference.
    let (status, _) = fx.put_payment("pay-multi-1", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(detail["vendor_payment"]["payment_reference"], "ach-trace-8841");

    // Replaying with a different non-empty bank_reference is BODY_MISMATCH.
    let mut other_ref = body.clone();
    other_ref["bank_reference"] = json!("ach-trace-9999");
    let (status, resp) = fx.put_payment("pay-multi-1", other_ref).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "BODY_MISMATCH");

    // Replaying with a blank bank_reference is VALIDATION_ERROR.
    let mut blank_ref = body.clone();
    blank_ref["bank_reference"] = json!("   ");
    let (status, resp) = fx.put_payment("pay-multi-1", blank_ref).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");

    // Replaying with a changed financial body after period closes is BODY_MISMATCH.
    let period_id = Uuid::parse_str(je["journal_entry"]["period_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": period_id }))
            .await,
    );
    let mut changed = body.clone();
    changed["method"] = json!("wire");
    let (status, resp) = fx.put_payment("pay-multi-1", changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "BODY_MISMATCH");
}

#[tokio::test]
async fn records_and_replays_all_five_payment_methods_and_refuses_unsupported() {
    let Some(fx) = setup().await else { return };

    for (idx, method) in ["ach", "check", "wire", "card", "other"].iter().enumerate() {
        let bill_id = fx
            .posted_bill(&format!("bill-meth-{idx}"), &format!("RF-M-{idx}"), 12500)
            .await;
        let ext_id = format!("pay-meth-{method}");
        let mut body = fx.payment_body(&[(bill_id, 12500)]);
        body["method"] = json!(method);

        let (status, resp) = fx.put_payment(&ext_id, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "method={method}: {resp}");
        let payment_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();

        let detail = TestApp::ok(
            fx.app
                .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
                .await,
        );
        assert_eq!(detail["vendor_payment"]["method"], *method);

        let entries_before = fx.count_entries().await;
        let (status, _) = fx.put_payment(&ext_id, body.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fx.count_entries().await, entries_before);

        // Changing method on an existing key is BODY_MISMATCH.
        let mut bad_replay = body.clone();
        bad_replay["method"] = json!("unsupported");
        let (status, resp) = fx.put_payment(&ext_id, bad_replay).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(resp["error"]["code"], "BODY_MISMATCH");
    }

    // Fresh key with unsupported method (including `cash`, which Payvy never sends) -> 422.
    let bill_id = fx.posted_bill("bill-bad-meth", "RF-BM-1", 10000).await;
    for bad in ["unsupported", "cash", "domestic_wire", "real_time_payment"] {
        let mut body = fx.payment_body(&[(bill_id, 10000)]);
        body["method"] = json!(bad);
        let (status, resp) = fx.put_payment(&format!("pay-bad-{bad}"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "method={bad}: {resp}");
        assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");
    }
    assert_eq!(fx.count_vendor_payments().await, 5);
    assert_eq!(fx.count_payment_receipts().await, 5);
}

#[tokio::test]
async fn sets_bank_reference_once_through_dedicated_endpoint() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("bill-ref-1", "RF-REF-1", 28000).await;
    let (status, resp) = fx.put_payment("pay-ref-1", fx.payment_body(&[(bill_id, 28000)])).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payment_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();

    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert!(detail["vendor_payment"]["payment_reference"].is_null());

    // Set once -> 200 OK.
    let (status, resp) = fx
        .put_bank_reference("pay-ref-1", json!({ "bank_reference": "ach-ref-123" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["id"], payment_id.to_string());
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(detail["vendor_payment"]["payment_reference"], "ach-ref-123");

    // Same reference again -> 200 OK (idempotent replay).
    let (status, resp) = fx
        .put_bank_reference("pay-ref-1", json!({ "bank_reference": "ach-ref-123" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");

    // Different reference -> 409 BODY_MISMATCH.
    let (status, resp) = fx
        .put_bank_reference("pay-ref-1", json!({ "bank_reference": "ach-ref-999" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "BODY_MISMATCH");

    // Blank / missing / null reference -> 422 VALIDATION_ERROR.
    for bad_body in [
        json!({ "bank_reference": "" }),
        json!({ "bank_reference": "   " }),
        json!({ "bank_reference": null }),
        json!({}),
    ] {
        let (status, resp) = fx.put_bank_reference("pay-ref-1", bad_body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");
    }

    // Unknown external_id -> 404 NOT_FOUND.
    let (status, resp) = fx
        .put_bank_reference("never-posted", json!({ "bank_reference": "ach-ref-123" }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(resp["error"]["code"], "NOT_FOUND");

    // Initial POST may also supply bank_reference directly; subsequent calls cannot replace it.
    let bill2 = fx.posted_bill("bill-ref-2", "RF-REF-2", 19000).await;
    let mut initial_with_ref = fx.payment_body(&[(bill2, 19000)]);
    initial_with_ref["bank_reference"] = json!("wire-init-555");
    let (status, resp) = fx.put_payment("pay-ref-2", initial_with_ref).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let p2_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();
    let d2 = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": p2_id }))
            .await,
    );
    assert_eq!(d2["vendor_payment"]["payment_reference"], "wire-init-555");
    let (status, resp) = fx
        .put_bank_reference("pay-ref-2", json!({ "bank_reference": "wire-other-666" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "BODY_MISMATCH");
}

#[tokio::test]
async fn validates_accounts_vendors_periods_applications_and_permissions_atomically() {
    let Some(fx) = setup().await else { return };

    let b1 = fx.posted_bill("bill-val-1", "RF-V-1", 30000).await;
    let b2 = fx.posted_bill("bill-val-2", "RF-V-2", 20000).await;

    // 1. Active `cash` asset account is accepted for bank_account_id.
    let mut cash_body = fx.payment_body(&[(b1, 10000)]);
    cash_body["bank_account_id"] = json!(fx.cash_id);
    let (status, resp) = fx.put_payment("pay-cash-ok", cash_body).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    // Remaining balance on b1 is now 20000.

    // 2. Non-bank/cash accounts (expense, clearing/other_current_asset, inactive bank, cross-entity bank) -> UNKNOWN_ACCOUNT.
    let inactive_bank = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "account.create",
                json!({
                    "number": "1099",
                    "name": "Closed Checking",
                    "account_type": "asset",
                    "sub_type": "bank"
                }),
            )
            .await,
    );
    let inactive_bank_id = Uuid::parse_str(inactive_bank["account"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "account.deactivate",
                json!({ "id": inactive_bank_id }),
            )
            .await,
    );

    let other_company = fx.app.company(&fx.owner).await;
    let other_bank = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({
                    "number": "1010",
                    "name": "Other Co Bank",
                    "account_type": "asset",
                    "sub_type": "bank"
                }),
            )
            .await,
    );
    let other_bank_id = Uuid::parse_str(other_bank["account"]["id"].as_str().unwrap()).unwrap();

    for (idx, bad_acct) in [fx.expense_id, fx.clearing_id, inactive_bank_id, other_bank_id]
        .iter()
        .enumerate()
    {
        let mut body = fx.payment_body(&[(b2, 5000)]);
        body["bank_account_id"] = json!(bad_acct);
        let (status, resp) = fx.put_payment(&format!("pay-bad-acct-{idx}"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_eq!(resp["error"]["code"], "UNKNOWN_ACCOUNT");
    }

    // 3. Customer-only contact, archived vendor, cross-entity vendor -> VENDOR_UNLINKED.
    let customer = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({ "name": "Harbor Retail", "contact_type": "customer" }),
            )
            .await,
    );
    let customer_id = Uuid::parse_str(customer["contact"]["id"].as_str().unwrap()).unwrap();

    let other_vendor = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "contact.create",
                json!({ "name": "Foreign Supply Co", "contact_type": "vendor" }),
            )
            .await,
    );
    let other_vendor_id = Uuid::parse_str(other_vendor["contact"]["id"].as_str().unwrap()).unwrap();

    for (idx, bad_vendor) in [customer_id, other_vendor_id].iter().enumerate() {
        let mut body = fx.payment_body(&[(b2, 5000)]);
        body["contact_id"] = json!(bad_vendor);
        let (status, resp) = fx.put_payment(&format!("pay-bad-vendor-{idx}"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_eq!(resp["error"]["code"], "VENDOR_UNLINKED");
    }

    // 4. Non-USD currency -> CURRENCY.
    let mut eur = fx.payment_body(&[(b2, 5000)]);
    eur["currency"] = json!("EUR");
    let (status, resp) = fx.put_payment("pay-eur", eur).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "CURRENCY");

    // 5. Date before ledger_start_date & closed period -> PERIOD_CLOSED.
    let mut pre = fx.payment_body(&[(b2, 5000)]);
    pre["paid_on"] = json!("2025-12-31");
    let (status, resp) = fx.put_payment("pay-pre-start", pre).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "PERIOD_CLOSED");

    let oct_period = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "period.create",
                json!({
                    "name": "October 2026",
                    "start_date": "2026-10-01",
                    "end_date": "2026-10-31"
                }),
            )
            .await,
    );
    let oct_id = Uuid::parse_str(oct_period["period"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": oct_id }))
            .await,
    );
    let mut closed_p = fx.payment_body(&[(b2, 5000)]);
    closed_p["paid_on"] = json!("2026-10-15");
    let (status, resp) = fx.put_payment("pay-closed-period", closed_p).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "PERIOD_CLOSED");

    // 6. Unbalanced, duplicate, and excessive applications fail atomically.
    let mut unbalanced = fx.payment_body(&[(b2, 20000)]);
    unbalanced["amount_cents"] = json!(20001);
    let (status, resp) = fx.put_payment("pay-unbal", unbalanced).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");

    let mut dup_app = fx.payment_body(&[(b2, 10000), (b2, 10000)]);
    dup_app["amount_cents"] = json!(20000);
    let (status, resp) = fx.put_payment("pay-dup-app", dup_app).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");

    // Multi-bill atomic failure: b1 valid (10000 <= 20000), b2 over-applies (20001 > 20000).
    let over = fx.payment_body(&[(b1, 10000), (b2, 20001)]);
    let (status, resp) = fx.put_payment("pay-over-multi", over).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // Cross-entity bill -> 409 CONFLICT.
    fx.app.open_books(&fx.owner, other_company, "2026-01-01").await;
    let other_ap = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "2000", "name": "AP", "account_type": "liability", "sub_type": "accounts_payable" }),
            )
            .await,
    );
    let other_exp = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "5000", "name": "Exp", "account_type": "expense" }),
            )
            .await,
    );
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "settings.update",
                json!({ "ap_account_id": other_ap["account"]["id"] }),
            )
            .await,
    );
    let other_bill_draft = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "bill.create",
                json!({
                    "contact_id": other_vendor_id,
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "lines": [{ "account_id": other_exp["account"]["id"], "quantity": "1", "unit_price_cents": 5000 }]
                }),
            )
            .await,
    );
    let other_bill_id = Uuid::parse_str(other_bill_draft["bill"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, other_company, "bill.post", json!({ "id": other_bill_id }))
            .await,
    );
    let (status, resp) = fx
        .put_payment("pay-cross-bill", fx.payment_body(&[(other_bill_id, 5000)]))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // Draft bill -> 409 CONFLICT.
    let draft_bill = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor_id,
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "lines": [{ "account_id": fx.expense_id, "quantity": "1", "unit_price_cents": 5000 }]
                }),
            )
            .await,
    );
    let draft_bill_id = Uuid::parse_str(draft_bill["bill"]["id"].as_str().unwrap()).unwrap();
    let (status, resp) = fx
        .put_payment("pay-draft-bill", fx.payment_body(&[(draft_bill_id, 5000)]))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // Different vendor's bill in same company -> 409 CONFLICT.
    let second_vendor = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({ "name": "Summit Welding Inc", "contact_type": "vendor" }),
            )
            .await,
    );
    let second_vendor_id = Uuid::parse_str(second_vendor["contact"]["id"].as_str().unwrap()).unwrap();
    let sv_bill = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": second_vendor_id,
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "lines": [{ "account_id": fx.expense_id, "quantity": "1", "unit_price_cents": 5000 }]
                }),
            )
            .await,
    );
    let sv_bill_id = Uuid::parse_str(sv_bill["bill"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "bill.post", json!({ "id": sv_bill_id }))
            .await,
    );
    let (status, resp) = fx
        .put_payment("pay-wrong-vendor-bill", fx.payment_body(&[(sv_bill_id, 5000)]))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // 7. Cannot adopt an existing externally-keyed vendor payment lacking a receipt.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_payment.record",
                json!({
                    "contact_id": fx.vendor_id,
                    "paid_at": "2026-11-12",
                    "amount_cents": 5000,
                    "currency": "USD",
                    "method": "ach",
                    "external_source": "payvy",
                    "external_id": "legacy-ext-1"
                }),
            )
            .await,
    );
    let (status, resp) = fx.put_payment("legacy-ext-1", fx.payment_body(&[(b2, 5000)])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // 8. Read-only key and viewer role are rejected with 403 before writing.
    let (_ro_actor, ro_key) = fx.app.agent(fx.company, &fx.owner, &[Permission::Read]).await;
    let (status, _) = fx
        .http_with_token(
            Method::PUT,
            "/api/v1/books/vendor_payments/by_external/payvy/pay-ro",
            &ro_key,
            Some(json!({ "payment": fx.payment_body(&[(b2, 5000)]) })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let viewer = fx.app.person("Val Viewer").await;
    fx.app.grant(fx.company, &viewer, Role::Viewer).await;
    let (_v_actor, viewer_key) = fx
        .app
        .agent(fx.company, &viewer, &[Permission::Read, Permission::Post])
        .await;
    let (status, _) = fx
        .http_with_token(
            Method::PUT,
            "/api/v1/books/vendor_payments/by_external/payvy/pay-viewer",
            &viewer_key,
            Some(json!({ "payment": fx.payment_body(&[(b2, 5000)]) })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Only the initial valid cash-account payment + the manually recorded legacy row exist;
    // b1 still has 20000 remaining and b2 still has 20000 remaining.
    assert_eq!(fx.count_payment_receipts().await, 1);
    let b1_detail = TestApp::ok(fx.app.run(&fx.owner, fx.company, "bill.get", json!({ "id": b1 })).await);
    let b2_detail = TestApp::ok(fx.app.run(&fx.owner, fx.company, "bill.get", json!({ "id": b2 })).await);
    assert_eq!(b1_detail["bill"]["balance_due_cents"], 20000);
    assert_eq!(b2_detail["bill"]["balance_due_cents"], 20000);
}

#[tokio::test]
async fn rolls_back_applications_and_receipt_when_payment_journal_posting_fails() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("bill-gl-fail", "RF-GL-1", 45000).await;

    // Case A: Configure payment_clearing_account_id to a bank account (refused by GL rule).
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({ "payment_clearing_account_id": fx.bank_id }),
            )
            .await,
    );
    let (status, resp) = fx
        .put_payment("pay-gl-fail-1", fx.payment_body(&[(bill_id, 45000)]))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "VALIDATION_ERROR");
    assert_eq!(fx.count_vendor_payments().await, 0);
    assert_eq!(fx.count_bill_applications().await, 0);
    assert_eq!(fx.count_payment_receipts().await, 0);
    let bd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(bd["bill"]["balance_due_cents"], 45000);

    // Case B: Restore valid clearing account, enable segmentation, require a segment on AP.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({
                    "payment_clearing_account_id": fx.clearing_id,
                    "segmentation_enabled": true
                }),
            )
            .await,
    );
    let seg_type = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_type.create",
                json!({ "name": "Department", "code": "department" }),
            )
            .await,
    );
    let seg_type_id = Uuid::parse_str(seg_type["segment_type"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_requirement.set",
                json!({ "account_id": fx.ap_id, "segment_type_ids": [seg_type_id] }),
            )
            .await,
    );

    let (status, resp) = fx
        .put_payment("pay-gl-fail-2", fx.payment_body(&[(bill_id, 45000)]))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"]["code"], "MISSING_FIELD");
    assert_eq!(fx.count_vendor_payments().await, 0);
    assert_eq!(fx.count_bill_applications().await, 0);
    assert_eq!(fx.count_payment_receipts().await, 0);
    let bd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(bd["bill"]["balance_due_cents"], 45000);
}

#[tokio::test]
async fn voids_payment_reverses_clearing_keeps_history_and_handles_closed_periods() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("bill-v1", "RF-VOID-1", 37500).await;
    let (status, resp) = fx.put_payment("pay-v1", fx.payment_body(&[(bill_id, 37500)])).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payment_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();
    let payment_je_id = Uuid::parse_str(resp["data"]["journal_entry_id"].as_str().unwrap()).unwrap();

    // Cannot void bill while active payment application exists.
    let (status, resp) = fx.void_bill_by_ext("bill-v1").await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // Void payment by external_id -> 200 OK.
    let (status, resp) = fx.void_payment_by_ext("pay-v1").await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["id"], payment_id.to_string());
    assert_eq!(resp["data"]["status"], "void");

    // Payment is void, clearing JE is reversed, application history kept with
    // reason `payvy_payment_voided` and `voided_on` set, bill balance restored.
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": payment_id }))
            .await,
    );
    assert_eq!(detail["vendor_payment"]["status"], "void");
    assert_eq!(detail["vendor_payment"]["applications"].as_array().unwrap().len(), 0);
    let hist = detail["vendor_payment"]["application_history"].as_array().unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0]["status"], "voided");
    assert_eq!(hist[0]["void_reason"], "payvy_payment_voided");
    assert_eq!(hist[0]["voided_on"], "2026-11-12");

    let je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": payment_je_id }))
            .await,
    );
    assert_eq!(je["journal_entry"]["status"], "reversed");

    let bd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(bd["bill"]["balance_due_cents"], 37500);

    // Repeating void is idempotent (no new journal entries).
    let entries_after_void = fx.count_entries().await;
    let (status, resp) = fx.void_payment_by_ext("pay-v1").await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["status"], "void");
    assert_eq!(fx.count_entries().await, entries_after_void);

    // Replaying PUT after void returns 200 OK with the voided record (never reposts).
    let (status, resp) = fx.put_payment("pay-v1", fx.payment_body(&[(bill_id, 37500)])).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["id"], payment_id.to_string());
    assert_eq!(resp["data"]["status"], "void");
    assert_eq!(fx.count_entries().await, entries_after_void);

    // Now the bill can be voided cleanly.
    let (status, resp) = fx.void_bill_by_ext("bill-v1").await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["status"], "void");

    // Void by returned UUID (`POST /api/v1/books/payvy/vendor_payments/:id/void`)
    // into today's open period when the original period is closed.
    let bill2 = fx.posted_bill("bill-v2", "RF-VOID-2", 18000).await;
    let (status, resp) = fx.put_payment("pay-v2", fx.payment_body(&[(bill2, 18000)])).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let pay2_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();
    let pay2_je_id = Uuid::parse_str(resp["data"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let pay2_je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": pay2_je_id }))
            .await,
    );
    let nov_period_id = Uuid::parse_str(pay2_je["journal_entry"]["period_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": nov_period_id }))
            .await,
    );

    fx.app.set_now(Utc.with_ymd_and_hms(2026, 12, 2, 14, 0, 0).unwrap());
    let (status, resp) = fx.void_payment_by_id(&pay2_id.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["status"], "void");

    let pay2_detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "vendor_payment.get", json!({ "id": pay2_id }))
            .await,
    );
    let rev_id = Uuid::parse_str(pay2_detail["vendor_payment"]["reversal_entry_id"].as_str().unwrap()).unwrap();
    let rev_je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": rev_id }))
            .await,
    );
    assert_eq!(rev_je["journal_entry"]["entry_date"], "2026-12-02");
    let hist2 = pay2_detail["vendor_payment"]["application_history"].as_array().unwrap();
    assert_eq!(hist2[0]["voided_on"], "2026-12-02");
    assert_eq!(hist2[0]["void_reason"], "payvy_payment_voided");

    // Non-Payvy native vendor payment ID cannot be voided via Payvy route -> 404.
    let native_vp = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "vendor_payment.record",
                json!({
                    "contact_id": fx.vendor_id,
                    "paid_at": "2026-12-02",
                    "amount_cents": 5000,
                    "currency": "USD",
                    "method": "ach"
                }),
            )
            .await,
    );
    let native_id = native_vp["vendor_payment"]["id"].as_str().unwrap();
    let (status, resp) = fx.void_payment_by_id(native_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(resp["error"]["code"], "NOT_FOUND");

    // Voiding when BOTH the original period AND today's period are closed -> 409 PERIOD_CLOSED.
    let (bs3, bv3) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/bill-v3",
            Some(json!({
                "bill": {
                    "contact_id": fx.vendor_id,
                    "vendor_invoice_number": "RF-VOID-3",
                    "issue_date": "2026-12-02",
                    "due_date": "2026-12-16",
                    "currency": "USD",
                    "lines": [{
                        "account_id": fx.expense_id,
                        "amount_cents": 16000,
                        "description": "Shop materials"
                    }]
                }
            })),
        )
        .await;
    assert_eq!(bs3, StatusCode::CREATED, "{bv3}");
    let bill3 = Uuid::parse_str(bv3["data"]["id"].as_str().unwrap()).unwrap();
    let mut p3_body = fx.payment_body(&[(bill3, 16000)]);
    p3_body["paid_on"] = json!("2026-12-02");
    let (status, resp) = fx.put_payment("pay-v3", p3_body).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let p3_je_id = Uuid::parse_str(resp["data"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let p3_je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": p3_je_id }))
            .await,
    );
    let dec_period_id = Uuid::parse_str(p3_je["journal_entry"]["period_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": dec_period_id }))
            .await,
    );
    let (status, resp) = fx.void_payment_by_ext("pay-v3").await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "PERIOD_CLOSED");

    // Cross-entity Payvy payment ID cannot be voided -> 404 NOT_FOUND.
    let other_company = fx.app.company(&fx.owner).await;
    fx.app.open_books(&fx.owner, other_company, "2026-01-01").await;
    let other_ap = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "2000", "name": "AP", "account_type": "liability", "sub_type": "accounts_payable" }),
            )
            .await,
    );
    let other_clr = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "1150", "name": "Clearing", "account_type": "asset", "sub_type": "clearing" }),
            )
            .await,
    );
    let other_exp = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "5000", "name": "Exp", "account_type": "expense" }),
            )
            .await,
    );
    let other_bank = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "1010", "name": "Bank", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
    );
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "settings.update",
                json!({
                    "ap_account_id": other_ap["account"]["id"],
                    "payment_clearing_account_id": other_clr["account"]["id"]
                }),
            )
            .await,
    );
    let other_vendor = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "contact.create",
                json!({ "name": "Cedar Logistics", "contact_type": "vendor" }),
            )
            .await,
    );
    let (_other_actor, other_key) = fx
        .app
        .agent(other_company, &fx.owner, &[Permission::Read, Permission::Post])
        .await;
    let (bs, bv) = fx
        .http_with_token(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/other-bill-1",
            &other_key,
            Some(json!({
                "bill": {
                    "contact_id": other_vendor["contact"]["id"],
                    "vendor_invoice_number": "CL-10",
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "currency": "USD",
                    "lines": [{ "account_id": other_exp["account"]["id"], "amount_cents": 9000 }]
                }
            })),
        )
        .await;
    assert_eq!(bs, StatusCode::CREATED, "{bv}");
    let (ps, pv) = fx
        .http_with_token(
            Method::PUT,
            "/api/v1/books/vendor_payments/by_external/payvy/other-pay-1",
            &other_key,
            Some(json!({
                "payment": {
                    "contact_id": other_vendor["contact"]["id"],
                    "bank_account_id": other_bank["account"]["id"],
                    "method": "ach",
                    "paid_on": "2026-11-12",
                    "currency": "USD",
                    "amount_cents": 9000,
                    "applications": [{ "bill_id": bv["data"]["id"], "amount_cents": 9000 }]
                }
            })),
        )
        .await;
    assert_eq!(ps, StatusCode::CREATED, "{pv}");
    let other_pay_id = pv["data"]["id"].as_str().unwrap();

    // First company's key cannot void second company's Payvy payment!
    let (status, resp) = fx.void_payment_by_id(other_pay_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(resp["error"]["code"], "NOT_FOUND");
}

#[tokio::test]
async fn recorded_payment_cleared_by_bank_feed_nets_clearing_to_zero_and_blocks_void() {
    let Some(fx) = setup().await else { return };

    // 1. Post bill & record Payvy vendor payment for $420.00.
    let bill_id = fx.posted_bill("bill-clr-1", "RF-CLR-1", 42000).await;
    let (status, resp) = fx.put_payment("pay-clr-1", fx.payment_body(&[(bill_id, 42000)])).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payment_id = Uuid::parse_str(resp["data"]["id"].as_str().unwrap()).unwrap();

    // 2. Attach bank_reference learned after posting.
    let (status, _) = fx
        .put_bank_reference("pay-clr-1", json!({ "bank_reference": "ach-clear-772" }))
        .await;
    assert_eq!(status, StatusCode::OK);

    // Before bank feed clears: AP = 0, Expense = +42000, Clearing = -42000, Bank = 0.
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.ap_id).await, 0);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.expense_id).await, 42000);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.clearing_id).await, -42000);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.bank_id).await, 0);

    // 3. Import matching bank outflow row (-42000) on the Operating Checking feed.
    let conn = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "connection.create",
                json!({ "provider": "csv", "account_ids": [fx.bank_id] }),
            )
            .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let mut tx = fx.app.store.begin(fx.company).await.unwrap();
    let bank_row = match bank_transactions::insert_imported(
        &mut tx,
        fx.company,
        &NewImportedTransaction {
            connection_id,
            feed_account_id: feed_id,
            external_id: "csv:ach-clear-772",
            posted_on: NaiveDate::from_ymd_opt(2026, 11, 13).unwrap(),
            description: Some("ACH DEBIT REDWOOD FABRICATION ach-clear-772"),
            amount: Cents(-42000),
            currency: "USD",
            raw_payload: &json!({ "reference": "ach-clear-772" }),
            memo: Some("Redwood Fabrication LLC"),
            contact_id: Some(fx.vendor_id),
            batch_ref: None,
        },
        fx.app.now(),
    )
    .await
    .unwrap()
    {
        bank_transactions::InsertOutcome::Inserted(r) => r,
        other => panic!("expected inserted bank row, got {other:?}"),
    };
    tx.commit().await.unwrap();

    // 4. `clearing.candidates` surfaces the Payvy vendor payment with its reference.
    let cands = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "clearing.candidates",
                json!({ "imported_transaction_id": bank_row.id }),
            )
            .await,
    );
    let cand_list = cands["candidates"].as_array().unwrap();
    assert_eq!(cand_list.len(), 1);
    assert_eq!(cand_list[0]["payment_id"], payment_id.to_string());
    assert_eq!(cand_list[0]["external_source"], "payvy");
    assert_eq!(cand_list[0]["reference"], "ach-clear-772");

    // 5. Settle the bank outflow against the Payvy vendor payment.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "clearing.settle",
                json!({
                    "imported_transaction_id": bank_row.id,
                    "payment_ids": [payment_id]
                }),
            )
            .await,
    );

    // Clearing nets to ZERO, Bank carries the -42000 outflow, AP is 0, Expense is +42000!
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.clearing_id).await, 0);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.bank_id).await, -42000);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.ap_id).await, 0);
    assert_eq!(fx.trial_balance_net("2026-11-30", fx.expense_id).await, 42000);

    // `clearing_comes_back_to_zero` invariant passes.
    let checks = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "ledger.check_invariants", json!({}))
            .await,
    );
    let passed = checks["passed"].as_array().unwrap();
    assert!(
        passed.iter().any(|c| c == CHECK_CLEARING_COMES_BACK_TO_ZERO),
        "expected {CHECK_CLEARING_COMES_BACK_TO_ZERO} in passed: {checks}"
    );

    // 6. Voiding the Payvy payment is REFUSED while the clearing settlement exists.
    let (status, resp) = fx.void_payment_by_ext("pay-clr-1").await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    let (status, resp) = fx.void_payment_by_id(&payment_id.to_string()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(resp["error"]["code"], "CONFLICT");

    // 7. Once the bank row is unlinked (releasing the clearing settlement), void succeeds.
    TestApp::ok(
        fx.app
            .confirm(
                &fx.owner,
                fx.company,
                "bank_transaction.unlink",
                json!({ "id": bank_row.id }),
            )
            .await,
    );
    let (status, resp) = fx.void_payment_by_ext("pay-clr-1").await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["data"]["status"], "void");

    let bd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(bd["bill"]["balance_due_cents"], 42000);
}

#[tokio::test]
async fn concurrent_payments_cannot_over_apply_last_bill_balance_and_same_key_serializes() {
    let Some(fx) = setup().await else { return };

    // 1. Port of `ledger_concurrency_spec.rb`:
    //    "does not let two different payments consume the last bill balance"
    //    Hold a FOR UPDATE lock on the bill in tx1 while two competing HTTP
    //    requests with DIFFERENT external_ids attempt to pay the full balance.
    //    Wait until Postgres reports both waiting on the bill lock, then release
    //    tx1 so both race deterministically: one wins (201), one gets 409 CONFLICT.
    let bill_id = fx.posted_bill("bill-race-bal", "RF-RACE-1", 10000).await;
    let body = fx.payment_body(&[(bill_id, 10000)]);

    let mut lock_tx = fx.app.store.begin(fx.company).await.unwrap();
    let locked = bills::get_for_update(&mut lock_tx, bill_id).await.unwrap();
    assert!(locked.is_some());

    let spawn_pay = |state, key: String, ext: String, payload: Value| {
        tokio::spawn(async move {
            let req = Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/v1/books/vendor_payments/by_external/payvy/{ext}"))
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "payment": payload }).to_string()))
                .unwrap();
            let resp = visibooks_server::router(state).oneshot(req).await.unwrap();
            let status = resp.status();
            let v: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
            (status, v)
        })
    };

    let t1 = spawn_pay(
        fx.app.state.clone(),
        fx.key.clone(),
        "pay-race-first".into(),
        body.clone(),
    );
    let t2 = spawn_pay(
        fx.app.state.clone(),
        fx.key.clone(),
        "pay-race-second".into(),
        body.clone(),
    );

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(fx.app.store.pool())
        .await
        .unwrap();
        if waiting >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for concurrent payment requests to block on bill lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    // Release the bill lock so both racing payments run under real overlap.
    lock_tx.rollback().await.unwrap();

    let (r1, r2) = tokio::join!(t1, t2);
    let (s1, v1) = r1.unwrap();
    let (s2, v2) = r2.unwrap();
    let mut statuses = [s1, s2];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "r1=({s1}, {v1}) r2=({s2}, {v2})"
    );
    let loser = if s1 == StatusCode::CONFLICT { &v1 } else { &v2 };
    assert_eq!(loser["error"]["code"], "CONFLICT");

    assert_eq!(fx.count_vendor_payments().await, 1);
    assert_eq!(fx.count_payment_receipts().await, 1);
    let bd = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(bd["bill"]["balance_due_cents"], 0);

    // 2. Same external_id racing with identical body: one 201 Created, one 200 OK,
    //    exact same payment id, 1 payment row, 1 journal entry.
    let bill2 = fx.posted_bill("bill-race-same", "RF-RACE-2", 14000).await;
    let body2 = fx.payment_body(&[(bill2, 14000)]);
    let entries_before = fx.count_entries().await;

    let r1 = spawn_pay(
        fx.app.state.clone(),
        fx.key.clone(),
        "pay-same-key".into(),
        body2.clone(),
    );
    let r2 = spawn_pay(
        fx.app.state.clone(),
        fx.key.clone(),
        "pay-same-key".into(),
        body2.clone(),
    );
    let (res1, res2) = tokio::join!(r1, r2);
    let (s1, v1) = res1.unwrap();
    let (s2, v2) = res2.unwrap();
    let mut statuses = [s1, s2];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CREATED], "r1={v1} r2={v2}");
    assert_eq!(v1["data"]["id"], v2["data"]["id"]);
    assert_eq!(fx.count_vendor_payments().await, 2);
    assert_eq!(fx.count_entries().await, entries_before + 1);

    // 3. Lock timeout maps to 409 BUSY on payment receipt lock.
    let mut hold_tx = fx.app.store.begin(fx.company).await.unwrap();
    let locked_vp = vendor_payments::get_for_update(
        &mut hold_tx,
        Uuid::parse_str(v1["data"]["id"].as_str().unwrap()).unwrap(),
    )
    .await
    .unwrap();
    assert!(locked_vp.is_some());

    let base_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let db_name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(fx.app.store.pool())
        .await
        .unwrap();
    let (prefix, _) = base_url.rsplit_once('/').unwrap();
    let short_url = format!("{prefix}/{db_name}?options=-c%20lock_timeout%3D50ms");
    let short_store = visibooks_store::Store::connect(&short_url).await.unwrap();
    let mut short_state = fx.app.state.clone();
    short_state.store = short_store;

    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/v1/books/vendor_payments/by_external/payvy/pay-same-key/bank_reference")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "bank_reference": "ach-busy-1" }).to_string()))
        .unwrap();
    let resp = visibooks_server::router(short_state).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let resp_body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(resp_body["error"]["code"], "BUSY");

    hold_tx.rollback().await.ok();
}
