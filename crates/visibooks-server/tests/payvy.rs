//! Integration tests for the Payvy ledger API for bills (Issue #95):
//! - Ported from Rails `payvy_ledger_spec.rb`, `ledger_concurrency_spec.rb`,
//!   and bill-level guards.
//! - Covers HTTP wire contract (`PUT /api/v1/books/bills/by_external/payvy/:id`,
//!   `PUT .../document_link`, `POST .../void`, `POST /api/v1/books/payvy/bills/:id/void`,
//!   and cached catalog reads `/accounts`, `/periods`, `/contacts`, `/segments`).
//! - Covers idempotency receipts, canonical JSON hashing, service-period
//!   normalization, duplicate-invoice serialization, closed-period / void-reversal
//!   rules, segment requirements (expense & AP), auth/scopes/editor role, true
//!   concurrent overlap races, and PostgreSQL lock-timeout -> `409 BUSY`.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::TestApp;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::payvy::PayvyReceiptKind;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::{bills, payvy};

struct Fixture {
    app: TestApp,
    owner: Actor,
    company: Uuid,
    key: String,
    key_id: Uuid,
    vendor_id: Uuid,
    expense_id: Uuid,
    ap_id: Uuid,
    bank_id: Uuid,
}

async fn setup() -> Option<Fixture> {
    let app = TestApp::new().await?;
    let owner = app.person("Pat Owner").await;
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

    TestApp::ok(
        app.run(&owner, company, "settings.update", json!({ "ap_account_id": ap_id }))
            .await,
    );

    let expense = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({
                "number": "5100",
                "name": "Equipment Rental",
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

    let vendor = TestApp::ok(
        app.run(
            &owner,
            company,
            "contact.create",
            json!({
                "name": "Northwind Supply LLC",
                "contact_type": "vendor",
                "email": "billing@northwind.example"
            }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();

    let (actor, key) = app.agent(company, &owner, &[Permission::Read, Permission::Post]).await;
    let Actor::Agent { key_id, .. } = actor else {
        unreachable!()
    };

    Some(Fixture {
        app,
        owner,
        company,
        key,
        key_id,
        vendor_id,
        expense_id,
        ap_id,
        bank_id,
    })
}

impl Fixture {
    fn bill_body(&self) -> Value {
        json!({
            "contact_id": self.vendor_id,
            "vendor_invoice_number": "NW-1001",
            "issue_date": "2026-11-12",
            "due_date": "2026-11-26",
            "currency": "USD",
            "lines": [{
                "account_id": self.expense_id,
                "amount_cents": 34500,
                "description": "Site container rental"
            }]
        })
    }

    async fn http(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.http_with_headers(method, path, Some(&self.key), None, body).await
    }

    async fn http_with_headers(
        &self,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        entity_header: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(tok) = bearer {
            builder = builder.header("authorization", format!("Bearer {tok}"));
        }
        if let Some(ent) = entity_header {
            builder = builder.header("x-books-entity-id", ent);
        }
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

    async fn put_bill(&self, ext_id: &str, bill: Value) -> (StatusCode, Value) {
        self.http(
            Method::PUT,
            &format!("/api/v1/books/bills/by_external/payvy/{ext_id}"),
            Some(json!({ "bill": bill })),
        )
        .await
    }

    async fn posted_bill(&self, ext_id: &str, bill: Value) -> Uuid {
        let (status, body) = self.put_bill(ext_id, bill).await;
        assert_eq!(status, StatusCode::CREATED, "unexpected response: {body}");
        Uuid::parse_str(body["data"]["id"].as_str().unwrap()).unwrap()
    }

    async fn count_bills(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM bills")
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

    async fn count_receipts(&self) -> i64 {
        let mut tx = self.app.store.begin(self.company).await.unwrap();
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM payvy_receipts")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        tx.rollback().await.ok();
        n
    }
}

#[tokio::test]
async fn posts_atomically_and_replays_reordered_json_without_posting_another_journal() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("bill-1", fx.bill_body()).await;
    assert_eq!(fx.count_bills().await, 1);
    assert_eq!(fx.count_entries().await, 1);
    assert_eq!(fx.count_receipts().await, 1);

    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(detail["bill"]["status"], "posted");
    assert_eq!(detail["bill"]["total_cents"], 34500);
    assert_eq!(detail["bill"]["external_source"], "payvy");
    assert_eq!(detail["bill"]["external_id"], "bill-1");

    // Reordered raw JSON keys MUST replay with 200 OK and post zero new entries.
    let reordered_raw = format!(
        r#"{{"bill":{{"lines":[{{"description":"Site container rental","amount_cents":34500,"account_id":"{}"}}],"currency":"USD","due_date":"2026-11-26","issue_date":"2026-11-12","vendor_invoice_number":"NW-1001","contact_id":"{}"}}}}"#,
        fx.expense_id, fx.vendor_id
    );
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/v1/books/bills/by_external/payvy/bill-1")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(reordered_raw))
        .unwrap();
    let resp = visibooks_server::router(fx.app.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["data"]["id"], bill_id.to_string());
    assert_eq!(body["data"]["external_id"], "bill-1");
    assert_eq!(body["data"]["status"], "posted");
    assert_eq!(fx.count_entries().await, 1);
    assert_eq!(fx.count_receipts().await, 1);
}

#[tokio::test]
async fn refuses_changed_body_even_after_period_closes() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("bill-close", fx.bill_body()).await;
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    let je_id = Uuid::parse_str(detail["bill"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": je_id }))
            .await,
    );
    let period_id = Uuid::parse_str(je["journal_entry"]["period_id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": period_id }))
            .await,
    );

    // Same body still replays 200 OK even after period closed.
    let (status, _) = fx.put_bill("bill-close", fx.bill_body()).await;
    assert_eq!(status, StatusCode::OK);

    // Changed body returns 409 BODY_MISMATCH (not PERIOD_CLOSED).
    let mut changed = fx.bill_body();
    changed["notes"] = json!("Changed memo");
    let (status, body) = fx.put_bill("bill-close", changed).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "BODY_MISMATCH");
}

#[tokio::test]
async fn refuses_duplicate_invoice_across_external_ids_and_allows_after_void() {
    let Some(fx) = setup().await else { return };

    fx.posted_bill("bill-dup-1", fx.bill_body()).await;

    // Different external ID with normalized-equivalent vendor invoice number.
    let mut dup = fx.bill_body();
    dup["vendor_invoice_number"] = json!("INV-nw 1001");
    let (status, body) = fx.put_bill("bill-dup-2", dup.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "DUPLICATE_INVOICE");
    assert_eq!(fx.count_bills().await, 1);
    assert_eq!(fx.count_receipts().await, 1);

    // Exact same invoice number under another external ID is also DUPLICATE_INVOICE.
    let (status, body) = fx.put_bill("bill-dup-3", fx.bill_body()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "DUPLICATE_INVOICE");

    // Once voided, a new external ID may record the invoice number cleanly.
    let (status, _) = fx
        .http(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/bill-dup-1/void",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = fx.put_bill("bill-dup-2", fx.bill_body()).await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn refuses_closed_period_and_pre_ledger_start_without_leaving_draft_or_receipt() {
    let Some(fx) = setup().await else { return };

    let created = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "period.create",
                json!({
                    "name": "November 2026",
                    "start_date": "2026-11-01",
                    "end_date": "2026-11-30"
                }),
            )
            .await,
    );
    let period_id = Uuid::parse_str(created["period"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": period_id }))
            .await,
    );

    let (status, body) = fx.put_bill("bill-closed", fx.bill_body()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "PERIOD_CLOSED");
    assert_eq!(fx.count_bills().await, 0);
    assert_eq!(fx.count_receipts().await, 0);

    // Date before ledger_start_date (2026-01-01).
    let mut pre = fx.bill_body();
    pre["issue_date"] = json!("2025-12-31");
    let (status, body) = fx.put_bill("bill-pre-start", pre).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "PERIOD_CLOSED");
    assert_eq!(fx.count_bills().await, 0);
    assert_eq!(fx.count_receipts().await, 0);
}

#[tokio::test]
async fn refuses_unknown_cross_entity_and_ineligible_accounts_and_vendors() {
    let Some(fx) = setup().await else { return };

    // Second company with its own account and vendor.
    let other_company = fx.app.company(&fx.owner).await;
    let other_acct = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "account.create",
                json!({ "number": "5200", "name": "Other Exp", "account_type": "expense" }),
            )
            .await,
    );
    let other_acct_id = Uuid::parse_str(other_acct["account"]["id"].as_str().unwrap()).unwrap();
    let other_vendor = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "contact.create",
                json!({ "name": "Other Vendor Co", "contact_type": "vendor" }),
            )
            .await,
    );
    let other_vendor_id = Uuid::parse_str(other_vendor["contact"]["id"].as_str().unwrap()).unwrap();

    // Cross-entity account -> 422 UNKNOWN_ACCOUNT.
    let mut bad_acct = fx.bill_body();
    bad_acct["lines"][0]["account_id"] = json!(other_acct_id);
    let (status, body) = fx.put_bill("bad-1", bad_acct).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "UNKNOWN_ACCOUNT");

    // Non-expense account (bank) -> 422 UNKNOWN_ACCOUNT.
    let mut bank_acct = fx.bill_body();
    bank_acct["lines"][0]["account_id"] = json!(fx.bank_id);
    let (status, body) = fx.put_bill("bad-2", bank_acct).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "UNKNOWN_ACCOUNT");

    // Cross-entity vendor -> 422 VENDOR_UNLINKED.
    let mut bad_vendor = fx.bill_body();
    bad_vendor["contact_id"] = json!(other_vendor_id);
    let (status, body) = fx.put_bill("bad-3", bad_vendor).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VENDOR_UNLINKED");

    // Customer-only contact -> 422 VENDOR_UNLINKED.
    let cust = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({ "name": "Pinecrest Customer", "contact_type": "customer" }),
            )
            .await,
    );
    let mut cust_bill = fx.bill_body();
    cust_bill["contact_id"] = cust["contact"]["id"].clone();
    let (status, body) = fx.put_bill("bad-4", cust_bill).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VENDOR_UNLINKED");

    // Archived vendor -> 422 VENDOR_UNLINKED.
    let archived = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({ "name": "Old Vendor LLC", "contact_type": "vendor" }),
            )
            .await,
    );
    let archived_id = Uuid::parse_str(archived["contact"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.archive", json!({ "id": archived_id }))
            .await,
    );
    let mut arch_bill = fx.bill_body();
    arch_bill["contact_id"] = json!(archived_id);
    let (status, body) = fx.put_bill("bad-5", arch_bill).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VENDOR_UNLINKED");

    assert_eq!(fx.count_bills().await, 0);
    assert_eq!(fx.count_receipts().await, 0);
}

#[tokio::test]
async fn refuses_unknown_fields_bad_amounts_currency_and_unreceipted_external_key() {
    let Some(fx) = setup().await else { return };

    // Unsupported class coding on line -> 422 VALIDATION_ERROR.
    let mut extra_line = fx.bill_body();
    extra_line["lines"][0]["class_id"] = json!(12);
    let (status, body) = fx.put_bill("val-1", extra_line).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // Negative amount -> 422 VALIDATION_ERROR.
    let mut neg = fx.bill_body();
    neg["lines"][0]["amount_cents"] = json!(-50);
    let (status, body) = fx.put_bill("val-2", neg).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // Currency mismatch -> 422 CURRENCY.
    let mut eur = fx.bill_body();
    eur["currency"] = json!("EUR");
    let (status, body) = fx.put_bill("val-3", eur).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "CURRENCY");

    // Existing payvy-keyed bill without a receipt is a 409 CONFLICT, never adopted.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor_id,
                    "vendor_invoice_number": "PRE-EXISTING-1",
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "external_source": "payvy",
                    "external_id": "pre-key-1",
                    "lines": [{ "account_id": fx.expense_id, "unit_price_cents": 1000 }]
                }),
            )
            .await,
    );
    let (status, body) = fx.put_bill("pre-key-1", fx.bill_body()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "CONFLICT");
    assert_eq!(fx.count_receipts().await, 0);
}

#[tokio::test]
async fn enforces_segment_requirements_and_rolls_back_journal_level_coding_refusals() {
    let Some(fx) = setup().await else { return };

    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({ "segmentation_enabled": true }),
            )
            .await,
    );

    let job_type = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_type.create",
                json!({ "name": "Job", "code": "job" }),
            )
            .await,
    );
    let job_type_id = Uuid::parse_str(job_type["segment_type"]["id"].as_str().unwrap()).unwrap();

    let open_seg = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment.create",
                json!({ "segment_type_id": job_type_id, "name": "Oak Site", "code": "oak" }),
            )
            .await,
    );
    let open_seg_id = Uuid::parse_str(open_seg["segment"]["id"].as_str().unwrap()).unwrap();

    let closed_seg = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment.create",
                json!({
                    "segment_type_id": job_type_id,
                    "name": "Closed Site",
                    "code": "closed_site",
                    "status": "closed"
                }),
            )
            .await,
    );
    let closed_seg_id = Uuid::parse_str(closed_seg["segment"]["id"].as_str().unwrap()).unwrap();

    // Require `job` segment on the expense account.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_requirement.set",
                json!({ "account_id": fx.expense_id, "segment_type_ids": [job_type_id] }),
            )
            .await,
    );

    // Missing required segment -> 422 MISSING_FIELD, zero bills/receipts.
    let (status, body) = fx.put_bill("seg-missing", fx.bill_body()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "MISSING_FIELD");
    assert_eq!(fx.count_bills().await, 0);
    assert_eq!(fx.count_receipts().await, 0);

    // Closed segment -> 422 MISSING_FIELD.
    let mut with_closed = fx.bill_body();
    with_closed["lines"][0]["segment_id"] = json!(closed_seg_id);
    let (status, body) = fx.put_bill("seg-closed", with_closed).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "MISSING_FIELD");

    // Valid open segment posts and attaches segment to the journal line.
    let mut with_open = fx.bill_body();
    with_open["lines"][0]["segment_id"] = json!(open_seg_id);
    let bill_id = fx.posted_bill("seg-ok", with_open).await;
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    let je_id = Uuid::parse_str(detail["bill"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": je_id }))
            .await,
    );
    let seg_ids: Vec<&str> = je["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|l| l["segments"].as_array().unwrap())
        .map(|s| s["segment_id"].as_str().unwrap())
        .collect();
    assert_eq!(seg_ids, vec![open_seg_id.to_string()]);

    // Journal-level coding refusal: AP account requires `department` segment type.
    // Posting fails inside journal posting, translates typed domain error to
    // 422 MISSING_FIELD, and rolls back BOTH the draft bill and the receipt.
    let dept_type = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_type.create",
                json!({ "name": "Department", "code": "department" }),
            )
            .await,
    );
    let dept_type_id = Uuid::parse_str(dept_type["segment_type"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_requirement.set",
                json!({ "account_id": fx.ap_id, "segment_type_ids": [dept_type_id] }),
            )
            .await,
    );

    let mut bill2 = fx.bill_body();
    bill2["vendor_invoice_number"] = json!("NW-1002");
    bill2["lines"][0]["segment_id"] = json!(open_seg_id);
    let (status, body) = fx.put_bill("seg-ap-fail", bill2).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "MISSING_FIELD");
    assert_eq!(fx.count_bills().await, 1);
    assert_eq!(fx.count_receipts().await, 1);
}

#[tokio::test]
async fn evidence_url_rotation_service_period_normalization_and_document_link_endpoint() {
    let Some(fx) = setup().await else { return };

    // 1. Nested service_period + document_url -> stored flat, replays flat & rotated URL.
    let original_url = "https://app.payvy.example/documents/doc-1?sig=first";
    let mut nested = fx.bill_body();
    nested["document_url"] = json!(original_url);
    nested["service_period"] = json!({ "starts_on": "2026-11-01", "ends_on": "2026-11-28" });

    let bill_id = fx.posted_bill("ev-1", nested).await;
    let detail = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(detail["bill"]["metadata"]["payvy"]["document_url"], original_url);
    assert_eq!(
        detail["bill"]["metadata"]["payvy"]["service_period_start"],
        "2026-11-01"
    );
    assert_eq!(detail["bill"]["metadata"]["payvy"]["service_period_end"], "2026-11-28");

    // Flat spelling + rotated signed URL replays 200 OK and preserves original URL.
    let mut flat_rotated = fx.bill_body();
    flat_rotated["document_url"] = json!("https://app.payvy.example/documents/doc-1?sig=renewed");
    flat_rotated["service_period_start"] = json!("2026-11-01");
    flat_rotated["service_period_end"] = json!("2026-11-28");
    let (status, body) = fx.put_bill("ev-1", flat_rotated).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], bill_id.to_string());
    assert_eq!(fx.count_entries().await, 1);

    let detail2 = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(detail2["bill"]["metadata"]["payvy"]["document_url"], original_url);

    // Omitting document_url also replays 200 OK.
    let mut flat_no_url = fx.bill_body();
    flat_no_url["service_period_start"] = json!("2026-11-01");
    flat_no_url["service_period_end"] = json!("2026-11-28");
    let (status, _) = fx.put_bill("ev-1", flat_no_url).await;
    assert_eq!(status, StatusCode::OK);

    // Non-HTTPS document_url on retry is still refused 422 VALIDATION_ERROR.
    let mut bad_url = fx.bill_body();
    bad_url["document_url"] = json!("http://app.payvy.example/doc");
    bad_url["service_period_start"] = json!("2026-11-01");
    bad_url["service_period_end"] = json!("2026-11-28");
    let (status, body) = fx.put_bill("ev-1", bad_url).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // Changed service period date -> 409 BODY_MISMATCH.
    let mut diff_sp = fx.bill_body();
    diff_sp["service_period"] = json!({ "starts_on": "2026-11-02", "ends_on": "2026-11-28" });
    let (status, body) = fx.put_bill("ev-1", diff_sp).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "BODY_MISMATCH");

    // End before start -> 422 VALIDATION_ERROR.
    let mut bad_range = fx.bill_body();
    bad_range["vendor_invoice_number"] = json!("NW-1002");
    bad_range["service_period"] = json!({ "starts_on": "2026-12-01" });
    bad_range["service_period_end"] = json!("2026-11-28");
    let (status, body) = fx.put_bill("ev-2", bad_range).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // 2. Separate PUT .../document_link endpoint sets and refreshes without reposting.
    let (status, body) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/ev-1/document_link",
            Some(json!({ "document_link": "https://app.payvy.example/bills/ev-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], bill_id.to_string());
    assert_eq!(fx.count_entries().await, 1);

    let (status, _) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/ev-1/document_link",
            Some(json!({ "document_link": "https://app.payvy.example/bills/ev-1?v=2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let detail3 = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
            .await,
    );
    assert_eq!(
        detail3["bill"]["metadata"]["payvy"]["document_url"],
        "https://app.payvy.example/bills/ev-1?v=2"
    );
    // Preserves service period metadata when updating document_link.
    assert_eq!(
        detail3["bill"]["metadata"]["payvy"]["service_period_start"],
        "2026-11-01"
    );

    // Non-HTTPS document_link -> 422 VALIDATION_ERROR.
    let (status, body) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/ev-1/document_link",
            Some(json!({ "document_link": "http://app.payvy.example/bills/ev-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // Unknown external_id -> 404 NOT_FOUND.
    let (status, body) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/never-posted/document_link",
            Some(json!({ "document_link": "https://app.payvy.example/bills/x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NOT_FOUND");

    // Voided bill -> 409 CONFLICT on document_link.
    let (status, _) = fx
        .http(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/ev-1/void",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = fx
        .http(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/ev-1/document_link",
            Some(json!({ "document_link": "https://app.payvy.example/bills/ev-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "CONFLICT");
}

#[tokio::test]
async fn void_guards_idempotency_replay_after_void_and_closed_period_void_reversal() {
    let Some(fx) = setup().await else { return };

    let bill_id = fx.posted_bill("void-1", fx.bill_body()).await;

    // Configure a clearing account and apply a Payvy-recorded vendor payment to
    // the bill (Payvy-posted bills can only be settled through the Payvy ledger
    // API under #97): Payvy void must refuse with 409 CONFLICT while paid.
    let clearing = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "account.create",
                json!({
                    "number": "1090",
                    "name": "Payment Clearing",
                    "account_type": "asset",
                    "sub_type": "clearing"
                }),
            )
            .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({ "payment_clearing_account_id": clearing_id }),
            )
            .await,
    );

    let (vp_status, vp_body) = fx
        .http(
            Method::PUT,
            "/api/v1/books/vendor_payments/by_external/payvy/void-pay-1",
            Some(json!({
                "payment": {
                    "contact_id": fx.vendor_id,
                    "bank_account_id": fx.bank_id,
                    "method": "ach",
                    "paid_on": "2026-11-15",
                    "amount_cents": 34500,
                    "currency": "USD",
                    "applications": [{ "bill_id": bill_id, "amount_cents": 34500 }]
                }
            })),
        )
        .await;
    assert_eq!(vp_status, StatusCode::CREATED, "{vp_body}");
    let vp_id = Uuid::parse_str(vp_body["data"]["id"].as_str().unwrap()).unwrap();

    let (status, body) = fx
        .http(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/void-1/void",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "CONFLICT");

    // Void the vendor payment first; now bill void succeeds!
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "vendor_payment.void", json!({ "id": vp_id }))
            .await,
    );

    let (status, body) = fx
        .http(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/void-1/void",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], bill_id.to_string());
    assert_eq!(body["data"]["status"], "void");

    let entries_after_void = fx.count_entries().await;

    // Repeated void is idempotent (200 OK, zero new journal entries).
    let (status, body) = fx
        .http(
            Method::POST,
            "/api/v1/books/bills/by_external/payvy/void-1/void",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["status"], "void");
    assert_eq!(fx.count_entries().await, entries_after_void);

    // Replaying PUT after void returns 200 OK with status "void" (never reposts).
    let (status, body) = fx.put_bill("void-1", fx.bill_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["id"], bill_id.to_string());
    assert_eq!(body["data"]["status"], "void");
    assert_eq!(fx.count_entries().await, entries_after_void);

    // Void by returned ID cannot void a native (unreceipted) bill in the same company.
    let native = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "bill.create",
                json!({
                    "contact_id": fx.vendor_id,
                    "vendor_invoice_number": "NATIVE-1",
                    "issue_date": "2026-11-12",
                    "due_date": "2026-11-26",
                    "lines": [{ "account_id": fx.expense_id, "unit_price_cents": 5000 }]
                }),
            )
            .await,
    );
    let native_id = Uuid::parse_str(native["bill"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .confirm(&fx.owner, fx.company, "bill.post", json!({ "id": native_id }))
            .await,
    );
    let (status, body) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payvy/bills/{native_id}/void"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NOT_FOUND");

    // Void by returned ID in a closed original period void-reverses into today's open period.
    let mut b2 = fx.bill_body();
    b2["vendor_invoice_number"] = json!("NW-2002");
    let bill2_id = fx.posted_bill("void-2", b2).await;
    let d2 = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill2_id }))
            .await,
    );
    let je2_id = Uuid::parse_str(d2["bill"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je2 = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": je2_id }))
            .await,
    );
    let nov_period_id = Uuid::parse_str(je2["journal_entry"]["period_id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": nov_period_id }))
            .await,
    );

    // Move clock to 2026-12-02: December 2026 period does not exist yet and is auto-created open.
    fx.app.set_now(Utc.with_ymd_and_hms(2026, 12, 2, 14, 0, 0).unwrap());
    let (status, body) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payvy/bills/{bill2_id}/void"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "void");

    let je2_after = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": je2_id }))
            .await,
    );
    let rev_id = Uuid::parse_str(je2_after["journal_entry"]["reversed_by_id"].as_str().unwrap()).unwrap();
    let rev = TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "journal.get", json!({ "id": rev_id }))
            .await,
    );
    assert_eq!(rev["journal_entry"]["entry_date"], "2026-12-02");

    // When both the original period AND today's period are closed, void refuses with 409 PERIOD_CLOSED.
    let dec_period_id = Uuid::parse_str(rev["journal_entry"]["period_id"].as_str().unwrap()).unwrap();
    let mut b3 = fx.bill_body();
    b3["vendor_invoice_number"] = json!("NW-3003");
    b3["issue_date"] = json!("2026-12-05");
    b3["due_date"] = json!("2026-12-19");
    let bill3_id = fx.posted_bill("void-3", b3).await;
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "period.close", json!({ "id": dec_period_id }))
            .await,
    );
    let (status, body) = fx
        .http(
            Method::POST,
            &format!("/api/v1/books/payvy/bills/{bill3_id}/void"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "PERIOD_CLOSED");
}

#[tokio::test]
async fn optional_line_description_variants_hash_distinctly_and_store_null() {
    let Some(fx) = setup().await else { return };

    let cases: [(&str, Option<Value>); 4] = [
        ("missing", None),
        ("null", Some(Value::Null)),
        ("empty", Some(json!(""))),
        ("whitespace", Some(json!("   \t\n "))),
    ];

    for (label, desc_val) in cases {
        let mut line = json!({ "account_id": fx.expense_id, "amount_cents": 12000 });
        if let Some(v) = desc_val.clone() {
            line["description"] = v;
        }
        let mut body = fx.bill_body();
        body["vendor_invoice_number"] = json!(format!("OPT-{label}"));
        body["lines"] = json!([line]);
        let ext_id = format!("bill-opt-{label}");

        let bill_id = fx.posted_bill(&ext_id, body.clone()).await;
        let detail = TestApp::ok(
            fx.app
                .run(&fx.owner, fx.company, "bill.get", json!({ "id": bill_id }))
                .await,
        );
        assert!(detail["bill"]["lines"][0]["description"].is_null());

        // Same body replays 200 OK.
        let (status, _) = fx.put_bill(&ext_id, body.clone()).await;
        assert_eq!(status, StatusCode::OK);

        // Switching between omitted and explicit null (or blank and null) -> 409 BODY_MISMATCH.
        let mut alt_line = json!({ "account_id": fx.expense_id, "amount_cents": 12000 });
        if label != "null" {
            alt_line["description"] = Value::Null;
        }
        let mut changed = body.clone();
        changed["lines"] = json!([alt_line]);
        let (status, resp) = fx.put_bill(&ext_id, changed).await;
        assert_eq!(status, StatusCode::CONFLICT, "label={label}, resp={resp}");
        assert_eq!(resp["error"]["code"], "BODY_MISMATCH");
    }

    // Non-string description -> 422 VALIDATION_ERROR.
    let mut bad_desc = fx.bill_body();
    bad_desc["vendor_invoice_number"] = json!("OPT-BAD-1");
    bad_desc["lines"] = json!([{ "account_id": fx.expense_id, "amount_cents": 12000, "description": 123 }]);
    let (status, body) = fx.put_bill("opt-bad-1", bad_desc).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // Missing account_id -> 422 MISSING_FIELD.
    let mut no_acct = fx.bill_body();
    no_acct["vendor_invoice_number"] = json!("OPT-BAD-2");
    no_acct["lines"] = json!([{ "description": "Missing account", "amount_cents": 12000 }]);
    let (status, body) = fx.put_bill("opt-bad-2", no_acct).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "MISSING_FIELD");

    // Missing amount_cents -> 422 MISSING_FIELD.
    let mut no_amt = fx.bill_body();
    no_amt["vendor_invoice_number"] = json!("OPT-BAD-3");
    no_amt["lines"] = json!([{ "account_id": fx.expense_id }]);
    let (status, body) = fx.put_bill("opt-bad-3", no_amt).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "MISSING_FIELD");
}

#[tokio::test]
async fn auth_scopes_entity_header_editor_role_and_mcp_hiding() {
    let Some(fx) = setup().await else { return };

    // Missing / bad bearer -> 401 UNAUTHORIZED.
    let (status, body) = fx
        .http_with_headers(Method::GET, "/api/v1/books/accounts", None, None, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");

    let (status, body) = fx
        .http_with_headers(
            Method::GET,
            "/api/v1/books/accounts",
            Some("vbk_invalid_secret_xyz"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");
    assert!(!body.to_string().contains("vbk_invalid_secret_xyz"));

    // Mismatched X-Books-Entity-Id -> 403 ENTITY_NOT_GRANTED.
    let other_id = Uuid::now_v7().to_string();
    let (status, body) = fx
        .http_with_headers(
            Method::GET,
            "/api/v1/books/accounts",
            Some(&fx.key),
            Some(&other_id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "ENTITY_NOT_GRANTED");

    // Matching X-Books-Entity-Id succeeds.
    let (status, _) = fx
        .http_with_headers(
            Method::GET,
            "/api/v1/books/accounts",
            Some(&fx.key),
            Some(&fx.company.to_string()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Read-only key cannot write (403 SCOPE_MISSING), can read (200 OK).
    let (_, read_key) = fx.app.agent(fx.company, &fx.owner, &[Permission::Read]).await;
    let (status, _) = fx
        .http_with_headers(Method::GET, "/api/v1/books/accounts", Some(&read_key), None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = fx
        .http_with_headers(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/ro-1",
            Some(&read_key),
            None,
            Some(json!({ "bill": fx.bill_body() })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "SCOPE_MISSING");

    // Key whose creator was demoted to viewer cannot write (403 FORBIDDEN).
    let second_admin = fx.app.person("Sam Editor").await;
    fx.app.grant(fx.company, &second_admin, Role::Admin).await;
    let (_, sam_key) = fx
        .app
        .agent(fx.company, &second_admin, &[Permission::Read, Permission::Post])
        .await;
    fx.app.grant(fx.company, &second_admin, Role::Viewer).await;
    let (status, body) = fx
        .http_with_headers(
            Method::PUT,
            "/api/v1/books/bills/by_external/payvy/viewer-1",
            Some(&sam_key),
            None,
            Some(json!({ "bill": fx.bill_body() })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "FORBIDDEN");
    assert_eq!(fx.count_bills().await, 0);

    // Paused agents -> 423 AGENTS_PAUSED.
    TestApp::ok(fx.app.run(&fx.owner, fx.company, "agents.pause", json!({})).await);
    let (status, body) = fx.put_bill("paused-1", fx.bill_body()).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(body["error"]["code"], "AGENTS_PAUSED");
    TestApp::ok(fx.app.run(&fx.owner, fx.company, "agents.resume", json!({})).await);

    // MCP tools/list never exposes payvy.* machine commands.
    let mcp_req = Request::post("/mcp")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let mcp_resp = visibooks_server::router(fx.app.state.clone())
        .oneshot(mcp_req)
        .await
        .unwrap();
    let mcp_body: Value = serde_json::from_slice(&mcp_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let names: Vec<&str> = mcp_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with("payvy_")));

    // Revoking key -> 401 UNAUTHORIZED.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "agent_key.revoke",
                json!({ "key_id": fx.key_id }),
            )
            .await,
    );
    let (status, body) = fx.http(Method::GET, "/api/v1/books/accounts", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");
}

#[tokio::test]
async fn cached_catalog_reads_page_by_id_and_isolate_companies() {
    let Some(fx) = setup().await else { return };

    // Add extra records + another company's records to prove isolation and paging.
    let other_company = fx.app.company(&fx.owner).await;
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                other_company,
                "contact.create",
                json!({ "name": "Foreign Vendor", "contact_type": "vendor" }),
            )
            .await,
    );

    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "settings.update",
                json!({ "segmentation_enabled": true }),
            )
            .await,
    );
    let job_type = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_type.create",
                json!({ "name": "Job", "code": "job" }),
            )
            .await,
    );
    let job_type_id = Uuid::parse_str(job_type["segment_type"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "segment_requirement.set",
                json!({ "account_id": fx.expense_id, "segment_type_ids": [job_type_id] }),
            )
            .await,
    );
    for (name, code, status) in [
        ("Cedar Job", "cedar", "open"),
        ("Birch Job", "birch", "active"),
        ("Elm Job", "elm", "closed"),
    ] {
        TestApp::ok(
            fx.app
                .run(
                    &fx.owner,
                    fx.company,
                    "segment.create",
                    json!({ "segment_type_id": job_type_id, "name": name, "code": code, "status": status }),
                )
                .await,
        );
    }

    // Contacts: add a `both` contact with external source/id & tax_id, and an archived vendor.
    TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({
                    "name": "Riverbend Materials",
                    "contact_type": "both",
                    "email": "ap@riverbend.example",
                    "tax_id": "12-3456789",
                    "source": "erp_sync",
                    "external_id": "erp_vendor_44"
                }),
            )
            .await,
    );
    let arch = TestApp::ok(
        fx.app
            .run(
                &fx.owner,
                fx.company,
                "contact.create",
                json!({ "name": "Archived Hauler", "contact_type": "vendor" }),
            )
            .await,
    );
    let arch_id = Uuid::parse_str(arch["contact"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        fx.app
            .run(&fx.owner, fx.company, "contact.archive", json!({ "id": arch_id }))
            .await,
    );

    // 1. Accounts pagination (3 accounts, page size 2 -> 2 pages, strictly increasing IDs).
    let (status, p1) = fx.http(Method::GET, "/api/v1/books/accounts?limit=2", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p1["data"].as_array().unwrap().len(), 2);
    assert_eq!(p1["page"]["has_more"], true);
    let cursor = p1["page"]["next_cursor"].as_str().unwrap();

    let (status, p2) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/accounts?limit=2&after={cursor}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p2["data"].as_array().unwrap().len(), 1);
    assert_eq!(p2["page"]["has_more"], false);
    assert!(p2["page"]["next_cursor"].is_null());

    let mut all_accts = p1["data"].as_array().unwrap().clone();
    all_accts.extend(p2["data"].as_array().unwrap().clone());
    let ids: Vec<Uuid> = all_accts
        .iter()
        .map(|a| Uuid::parse_str(a["id"].as_str().unwrap()).unwrap())
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "IDs must strictly increase");
    let exp_row = all_accts.iter().find(|a| a["id"] == fx.expense_id.to_string()).unwrap();
    assert_eq!(exp_row["required_segment_type_ids"], json!([job_type_id]));

    // limit > 100 refused with 422 VALIDATION_ERROR.
    let (status, body) = fx.http(Method::GET, "/api/v1/books/accounts?limit=101", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");

    // 2. Periods read includes top-level ledger_start_date.
    let (status, periods_resp) = fx.http(Method::GET, "/api/v1/books/periods?limit=100", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(periods_resp["ledger_start_date"], "2026-01-01");
    assert!(!periods_resp["data"].as_array().unwrap().is_empty());

    // 3. Contacts read filters by contact_type, includes archived & external fields, omits tax_id.
    let (status, vendors) = fx
        .http(
            Method::GET,
            "/api/v1/books/contacts?contact_type=vendor&limit=100",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let vendor_rows = vendors["data"].as_array().unwrap();
    assert_eq!(vendor_rows.len(), 2);
    assert!(vendor_rows.iter().all(|c| c["name"] != "Foreign Vendor"));
    assert!(
        vendor_rows
            .iter()
            .any(|c| c["id"] == arch_id.to_string() && c["archived"] == true)
    );

    let (status, both) = fx
        .http(Method::GET, "/api/v1/books/contacts?contact_type=both&limit=100", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let both_rows = both["data"].as_array().unwrap();
    assert_eq!(both_rows.len(), 1);
    assert_eq!(both_rows[0]["external_source"], "erp_sync");
    assert_eq!(both_rows[0]["external_id"], "erp_vendor_44");
    assert!(both_rows[0].get("tax_id").is_none(), "must never emit raw tax_id");

    // 4. Segments read includes segment_type, accepts_postings, and top-level segmentation_enabled.
    let (status, seg_p1) = fx.http(Method::GET, "/api/v1/books/segments?limit=2", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seg_p1["segmentation_enabled"], true);
    assert_eq!(seg_p1["data"].as_array().unwrap().len(), 2);
    assert_eq!(seg_p1["page"]["has_more"], true);
    let seg_cursor = seg_p1["page"]["next_cursor"].as_str().unwrap();

    let (status, seg_p2) = fx
        .http(
            Method::GET,
            &format!("/api/v1/books/segments?limit=2&after={seg_cursor}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut all_segs = seg_p1["data"].as_array().unwrap().clone();
    all_segs.extend(seg_p2["data"].as_array().unwrap().clone());
    assert_eq!(all_segs.len(), 3);
    let elm = all_segs.iter().find(|s| s["code"] == "elm").unwrap();
    assert_eq!(elm["accepts_postings"], false);
    assert_eq!(elm["segment_type"]["code"], "job");
}

#[tokio::test]
async fn concurrent_identical_and_conflicting_requests_serialize_on_receipt_lock() {
    let Some(fx) = setup().await else { return };

    // Test 1: Identical body racing against an uncommitted receipt insert.
    // We simulate true Postgres overlap by opening a raw transaction that
    // claims the receipt and holds it open while a second HTTP request hits
    // the exact same external_id, waiting until pg_stat_activity shows the
    // second connection waiting on a Lock, then creating/posting & committing
    // (or using two real concurrent tasks).
    let ext_same = "race-same-1";
    let body = fx.bill_body();
    let hash = visibooks_domain::payvy::compute_body_hash(PayvyReceiptKind::Bill, body.as_object().unwrap());

    // First, create & post a bill inside a held-open transaction that ALSO
    // claims the receipt, so we can deterministically observe the competing
    // HTTP request blocking on PostgreSQL's unique index lock!
    let mut tx1 = fx.app.store.begin(fx.company).await.unwrap();
    let claimed = payvy::claim_receipt(
        &mut tx1,
        fx.company,
        PayvyReceiptKind::Bill,
        ext_same,
        &hash,
        fx.app.now(),
    )
    .await
    .unwrap();
    let payvy::ClaimOutcome::Claimed(receipt) = claimed else {
        panic!("expected claimed")
    };
    let (draft, _) = bills::create_draft(
        &mut tx1,
        fx.company,
        bills::NewDraftBill {
            contact_id: fx.vendor_id,
            vendor_invoice_number: Some("NW-1001"),
            po_number: None,
            issue_date: chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap(),
            due_date: chrono::NaiveDate::from_ymd_opt(2026, 11, 26).unwrap(),
            currency: "USD",
            subtotal_cents: visibooks_domain::Cents(34500),
            tax_cents: visibooks_domain::Cents::ZERO,
            total_cents: visibooks_domain::Cents(34500),
            balance_due_cents: visibooks_domain::Cents(34500),
            notes: None,
            external_source: Some("payvy"),
            external_id: Some(ext_same),
            metadata: &json!({ "payvy": {} }),
        },
        &[bills::NewBillLine {
            position: 1,
            account_id: Some(fx.expense_id),
            item_id: None,
            disposition: None,
            description: Some("Site container rental"),
            quantity: visibooks_domain::invoice::Quantity::ONE,
            unit_price_cents: visibooks_domain::Cents(34500),
            amount_cents: visibooks_domain::Cents(34500),
            tax_rate_id: None,
            tax_rate_millipercent_snapshot: None,
            tax_amount_cents: visibooks_domain::Cents::ZERO,
            segment_id: None,
        }],
        fx.app.now(),
    )
    .await
    .unwrap();
    payvy::attach_resource(&mut tx1, receipt.id, draft.id, None, fx.app.now())
        .await
        .unwrap();

    // Launch two concurrent HTTP requests while tx1 holds the receipt lock:
    // one with the identical body (must wait, then get 200 OK with draft.id)
    // and one with a different body (must wait, then get 409 BODY_MISMATCH).
    let state_a = fx.app.state.clone();
    let key_a = fx.key.clone();
    let body_a = body.clone();
    let task_same = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::PUT)
            .uri(format!("/api/v1/books/bills/by_external/payvy/{ext_same}"))
            .header("authorization", format!("Bearer {key_a}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "bill": body_a }).to_string()))
            .unwrap();
        let resp = visibooks_server::router(state_a).oneshot(req).await.unwrap();
        let status = resp.status();
        let v: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        (status, v)
    });

    let state_b = fx.app.state.clone();
    let key_b = fx.key.clone();
    let mut body_b = body.clone();
    body_b["notes"] = json!("Different body");
    let task_diff = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::PUT)
            .uri(format!("/api/v1/books/bills/by_external/payvy/{ext_same}"))
            .header("authorization", format!("Bearer {key_b}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "bill": body_b }).to_string()))
            .unwrap();
        let resp = visibooks_server::router(state_b).oneshot(req).await.unwrap();
        let status = resp.status();
        let v: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        (status, v)
    });

    // Wait until PostgreSQL reports at least 2 waiting Lock backends on this DB.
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
            "timed out waiting for concurrent requests to block on receipt lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    // Release tx1 so both waiters unblock cleanly.
    tx1.commit().await.unwrap();

    let (status_same, resp_same) = task_same.await.unwrap();
    let (status_diff, resp_diff) = task_diff.await.unwrap();

    assert_eq!(status_same, StatusCode::OK, "{resp_same}");
    assert_eq!(resp_same["data"]["id"], draft.id.to_string());
    assert_eq!(status_diff, StatusCode::CONFLICT, "{resp_diff}");
    assert_eq!(resp_diff["error"]["code"], "BODY_MISMATCH");
    assert_eq!(fx.count_receipts().await, 1);
    assert_eq!(fx.count_bills().await, 1);

    // Also race two full end-to-end HTTP requests simultaneously on a fresh key:
    // exactly one gets 201 Created and one gets 200 OK, with 1 bill and 1 journal.
    let ext_pair = "race-full-2";
    let mut b_pair = fx.bill_body();
    b_pair["vendor_invoice_number"] = json!("NW-RACE-2");
    let make_req = |state, key: String, b: Value| {
        tokio::spawn(async move {
            let req = Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/v1/books/bills/by_external/payvy/{ext_pair}"))
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "bill": b }).to_string()))
                .unwrap();
            let resp = visibooks_server::router(state).oneshot(req).await.unwrap();
            let status = resp.status();
            let v: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
            (status, v)
        })
    };
    let r1 = make_req(fx.app.state.clone(), fx.key.clone(), b_pair.clone());
    let r2 = make_req(fx.app.state.clone(), fx.key.clone(), b_pair);
    let (res1, res2) = tokio::join!(r1, r2);
    let (s1, v1) = res1.unwrap();
    let (s2, v2) = res2.unwrap();
    let mut statuses = [s1, s2];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CREATED], "r1={v1} r2={v2}");
    assert_eq!(v1["data"]["id"], v2["data"]["id"]);
    assert_eq!(fx.count_bills().await, 2);
    assert_eq!(fx.count_entries().await, 1);
    assert_eq!(fx.count_receipts().await, 2);
}

#[tokio::test]
async fn lock_timeout_maps_to_409_busy() {
    let Some(fx) = setup().await else { return };

    // Post a bill first so its receipt exists.
    fx.posted_bill("busy-1", fx.bill_body()).await;

    // Hold a FOR UPDATE lock on the receipt row in tx1.
    let mut tx1 = fx.app.store.begin(fx.company).await.unwrap();
    let locked = payvy::get_by_external_id_for_update(&mut tx1, PayvyReceiptKind::Bill, "busy-1")
        .await
        .unwrap();
    assert!(locked.is_some());

    // In tx2 with a short lock_timeout, trying to lock the same receipt triggers
    // Postgres 55P03 (lock_not_available), which payvy store maps to Busy.
    let mut tx2 = fx.app.store.begin(fx.company).await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '50ms'")
        .execute(&mut *tx2)
        .await
        .unwrap();
    let err = payvy::get_by_external_id_for_update(&mut tx2, PayvyReceiptKind::Bill, "busy-1")
        .await
        .unwrap_err();
    assert!(
        matches!(err, payvy::PayvyStoreError::Busy),
        "expected Busy, got {err:?}"
    );
    tx2.rollback().await.ok();

    // Verify `claim_receipt` also returns Busy under lock_timeout.
    let mut tx3 = fx.app.store.begin(fx.company).await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '50ms'")
        .execute(&mut *tx3)
        .await
        .unwrap();
    let hash = visibooks_domain::payvy::compute_body_hash(PayvyReceiptKind::Bill, fx.bill_body().as_object().unwrap());
    let err = payvy::claim_receipt(
        &mut tx3,
        fx.company,
        PayvyReceiptKind::Bill,
        "busy-1",
        &hash,
        fx.app.now(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, payvy::PayvyStoreError::Busy),
        "expected Busy, got {err:?}"
    );
    tx3.rollback().await.ok();

    // Verify end-to-end HTTP 409 BUSY when a request hits PostgreSQL lock_timeout
    // against a locked receipt row using a connection-scoped `lock_timeout`
    // option (no global ALTER DATABASE / ALTER ROLE side effects).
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
        .uri("/api/v1/books/bills/by_external/payvy/busy-1")
        .header("authorization", format!("Bearer {}", fx.key))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "bill": fx.bill_body() }).to_string()))
        .unwrap();
    let resp = visibooks_server::router(short_state).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let resp_body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(resp_body["error"]["code"], "BUSY");
    assert!(resp_body["error"]["details"].is_object());

    tx1.rollback().await.ok();
}
