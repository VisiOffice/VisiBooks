//! Integration tests for public invoice pages, PDF download, Stripe Connect
//! Checkout creation, and inbound checkout webhook handling (card success,
//! fee-less regression, ACH pending -> settled with re-read fee, ACH failure
//! with in-app notification, overpayment handling, and idempotency) (issue #78).
//!
//! Every company, customer, person, email, invoice number, and amount in this
//! file is invented. Uses `FakeStripeConnect` and `RecordingMailer` in memory
//! (zero network calls).

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::mail::{EmailKind, OutboxStatus};
use visibooks_domain::permissions::Role;
use visibooks_domain::stripe_connect::sign_stripe_webhook;
use visibooks_server::mailer::RecordingMailer;
use visibooks_server::router;
use visibooks_server::stripe_connect::{
    FakeStripeConnect, STRIPE_CONNECT_WEBHOOK_PATH, StripeConnectWebhookConfig, StripePaymentBalanceTransaction,
    StripePaymentIntent,
};
use visibooks_store::mail as mail_store;

const TEST_RETURN_URL: &str = "https://books.example.test/settings/payments";
const TEST_WEBHOOK_SECRET: &str = "whsec_test_fake_public_invoice_secret";

struct Fixture {
    app: TestApp,
    owner: visibooks_server::Actor,
    company_id: Uuid,
    customer_id: Uuid,
    ar_id: Uuid,
    revenue_id: Uuid,
    tax_liability_id: Uuid,
    discount_id: Uuid,
    tax_rate_id: Uuid,
    fake_connect: Arc<FakeStripeConnect>,
    mailer: Arc<RecordingMailer>,
}

async fn setup_fixture() -> Option<Fixture> {
    let mut app = TestApp::new().await?;
    app.set_now(Utc.with_ymd_and_hms(2026, 7, 1, 10, 0, 0).unwrap());

    let fake_connect = Arc::new(FakeStripeConnect::new());
    let mailer = Arc::new(RecordingMailer::default());
    app.state.stripe_connect = fake_connect.clone();
    app.state.stripe_connect_return_url = Some(TEST_RETURN_URL.to_owned());
    app.state.stripe_connect_webhook = Some(Arc::new(StripeConnectWebhookConfig::new(TEST_WEBHOOK_SECRET).unwrap()));
    app.state.public_origin = Some("https://books.example.test".to_owned());
    app.state.mailer = mailer.clone();

    let owner = app.person("Morgan Reed").await;
    let company_id = app.company(&owner).await;
    TestApp::ok(
        app.run(
            &owner,
            company_id,
            "company.rename",
            json!({ "name": "Northwind Studio LLC" }),
        )
        .await,
    );
    app.open_books(&owner, company_id, "2026-01-01").await;

    let ar = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({
                "number": "1200",
                "name": "Accounts Receivable",
                "account_type": "asset",
                "sub_type": "accounts_receivable",
            }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();

    let rev = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({
                "number": "4000",
                "name": "Consulting Revenue",
                "account_type": "revenue",
                "sub_type": "income",
            }),
        )
        .await,
    );
    let revenue_id = Uuid::parse_str(rev["account"]["id"].as_str().unwrap()).unwrap();

    let tax_liab = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({
                "number": "2100",
                "name": "Sales Tax Payable",
                "account_type": "liability",
                "sub_type": "tax_payable",
            }),
        )
        .await,
    );
    let tax_liability_id = Uuid::parse_str(tax_liab["account"]["id"].as_str().unwrap()).unwrap();

    let disc = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "account.create",
            json!({
                "number": "4050",
                "name": "Sales Discounts",
                "account_type": "revenue",
                "sub_type": "other_income",
            }),
        )
        .await,
    );
    let discount_id = Uuid::parse_str(disc["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            &owner,
            company_id,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": revenue_id,
                "tax_payable_account_id": tax_liability_id,
                "sales_discounts_account_id": discount_id,
            }),
        )
        .await,
    );

    let tax_rate = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "tax_rate.create",
            json!({
                "name": "County Sales Tax",
                "rate_millipercent": 8875,
                "collected_account_id": tax_liability_id,
            }),
        )
        .await,
    );
    let tax_rate_id = Uuid::parse_str(tax_rate["tax_rate"]["id"].as_str().unwrap()).unwrap();

    let contact = TestApp::ok(
        app.run(
            &owner,
            company_id,
            "contact.create",
            json!({
                "name": "Cedar Ridge Supply",
                "contact_type": "customer",
                "email": "billing@cedarridge.test",
                "email_recipients": ["ap@cedarridge.test"],
            }),
        )
        .await,
    );
    let customer_id = Uuid::parse_str(contact["contact"]["id"].as_str().unwrap()).unwrap();

    Some(Fixture {
        app,
        owner,
        company_id,
        customer_id,
        ar_id,
        revenue_id,
        tax_liability_id,
        discount_id,
        tax_rate_id,
        fake_connect,
        mailer,
    })
}

async fn onboard_stripe_connect(f: &Fixture) -> (String, Uuid, Uuid) {
    let auth = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "stripe_connect.authorize", empty())
            .await,
    );
    let acct_id = auth["stripe_connect_account_id"].as_str().unwrap().to_owned();
    f.fake_connect.set_charges_enabled(&acct_id, true);
    let status = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "stripe_connect.status", empty())
            .await,
    );
    assert_eq!(status["connected"], true);
    assert_eq!(status["available"], true);
    let clearing_id = Uuid::parse_str(status["payment_clearing_account_id"].as_str().unwrap()).unwrap();
    let fee_id = Uuid::parse_str(status["processing_fee_account_id"].as_str().unwrap()).unwrap();
    (acct_id, clearing_id, fee_id)
}

async fn create_and_post_invoice(f: &Fixture, amount_cents: i64, description: &str) -> (Uuid, String, String) {
    let created = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "invoice.create",
                json!({
                    "contact_id": f.customer_id,
                    "issue_date": "2026-07-01",
                    "due_date": "2026-07-31",
                    "lines": [{
                        "description": description,
                        "quantity": "1",
                        "unit_price_cents": amount_cents,
                    }]
                }),
            )
            .await,
    );
    let id = Uuid::parse_str(created["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(
        f.app
            .confirm(&f.owner, f.company_id, "invoice.post", json!({ "id": id }))
            .await,
    );
    let token = posted["invoice"]["payment_token"].as_str().unwrap().to_owned();
    let number = posted["invoice"]["invoice_number"].as_str().unwrap().to_owned();
    (id, number, token)
}

async fn get_public(
    app: &TestApp,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder.body(Body::empty()).unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, hdrs, body)
}

async fn post_public(app: &TestApp, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder.body(Body::from("{}")).unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into()));
    (status, val)
}

async fn post_signed_webhook(app: &TestApp, payload: &Value) -> (StatusCode, Value) {
    let raw = serde_json::to_vec(payload).unwrap();
    let sig = sign_stripe_webhook(TEST_WEBHOOK_SECRET.as_bytes(), app.now().timestamp(), &raw);
    let req = Request::builder()
        .method("POST")
        .uri(STRIPE_CONNECT_WEBHOOK_PATH)
        .header("content-type", "application/json")
        .header("stripe-signature", sig)
        .body(Body::from(raw))
        .unwrap();
    let resp = router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, val)
}

fn je_lines_map(je: &Value) -> HashMap<Uuid, (i64, i64)> {
    let mut map = HashMap::new();
    for line in je["journal_entry"]["lines"].as_array().unwrap() {
        let id = Uuid::parse_str(line["account_id"].as_str().unwrap()).unwrap();
        let amount = line["amount"].as_i64().unwrap();
        let entry = map.entry(id).or_insert((0, 0));
        match line["side"].as_str().unwrap() {
            "debit" => entry.0 += amount,
            "credit" => entry.1 += amount,
            other => panic!("unexpected side {other}"),
        }
    }
    map
}

#[tokio::test]
async fn public_view_pdf_pay_success_escaping_isolation_and_view_deduplication() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let _ = (f.ar_id, f.revenue_id, f.tax_liability_id, f.discount_id);

    // Create a second company to prove strict RLS isolation on public token lookups.
    let other_company = f.app.company(&f.owner).await;
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                other_company,
                "company.rename",
                json!({ "name": "Pinecrest Secret Books" }),
            )
            .await,
    );

    // Unknown token returns plain 404 on every public endpoint without leaking anything.
    for path in [
        "/public/invoices/nonexistent_token_xyz/view",
        "/public/invoices/nonexistent_token_xyz/pdf",
        "/public/pay/nonexistent_token_xyz",
        "/public/pay/nonexistent_token_xyz/success",
    ] {
        let (status, _, body) = get_public(&f.app, path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "path={path}");
        assert_eq!(String::from_utf8_lossy(&body), "Invoice not found");
    }
    let (status, _) = post_public(&f.app, "/public/pay/nonexistent_token_xyz/checkout", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Create invoice with XSS payloads, discount, tax rate, and notes.
    let created = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "invoice.create",
                json!({
                    "contact_id": f.customer_id,
                    "issue_date": "2026-07-01",
                    "due_date": "2026-07-31",
                    "discount_cents": 5_000,
                    "notes": "Wire details <img src=x onerror=alert(1)>",
                    "lines": [{
                        "description": "Design review <script>alert(1)</script>",
                        "quantity": "2",
                        "unit_price_cents": 50_000,
                        "tax_rate_id": f.tax_rate_id,
                    }]
                }),
            )
            .await,
    );
    let inv_id = Uuid::parse_str(created["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(
        f.app
            .confirm(&f.owner, f.company_id, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    let token = posted["invoice"]["payment_token"].as_str().unwrap().to_owned();
    let number = posted["invoice"]["invoice_number"].as_str().unwrap().to_owned();
    // Token has at least 128 bits of CSPRNG entropy (24 bytes = 48 hex chars).
    assert!(token.len() >= 32, "token too short: {}", token.len());

    // 1. View before online payments are enabled: HTML escaped, no Pay link, PDF link present.
    let (status, hdrs, body) = get_public(
        &f.app,
        &format!("/public/invoices/{token}/view"),
        &[("x-forwarded-for", "203.0.113.10"), ("user-agent", "TestBrowser/1.0")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdrs.get("x-robots-tag").unwrap(), "noindex, nofollow");
    assert_eq!(hdrs.get("referrer-policy").unwrap(), "no-referrer");
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains(r#"<meta name="robots" content="noindex, nofollow">"#));
    assert!(html.contains("Northwind Studio LLC"));
    assert!(html.contains("Cedar Ridge Supply"));
    assert!(html.contains(&number));
    assert!(html.contains("Design review &lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(html.contains("Wire details &lt;img src=x onerror=alert(1)&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(!html.contains("<img src=x"));
    assert!(!html.contains("Pinecrest Secret Books"));
    assert!(html.contains("Tax (8.875%)"));
    assert!(html.contains(&format!("/public/invoices/{token}/pdf")));
    assert!(!html.contains(&format!("href=\"/public/pay/{token}\"")));

    // 2. Deduplication of `invoice_viewed`: max once per IP per hour.
    let count_views = |ev: &Value| -> usize {
        ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "invoice_viewed")
            .count()
    };
    let ev1 = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "invoice_viewed" }),
            )
            .await,
    );
    assert_eq!(count_views(&ev1), 1);
    assert_eq!(ev1["events"][0]["payload"]["ip_address"], "203.0.113.10");
    assert_eq!(ev1["events"][0]["payload"]["user_agent"], "TestBrowser/1.0");

    // Same IP 15 minutes later -> deduplicated (still 1).
    f.app.set_now(f.app.now() + Duration::minutes(15));
    let (s, _, _) = get_public(
        &f.app,
        &format!("/public/invoices/{token}/view"),
        &[("x-forwarded-for", "203.0.113.10")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let ev2 = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "invoice_viewed" }),
            )
            .await,
    );
    assert_eq!(count_views(&ev2), 1);

    // Different IP -> recorded immediately (now 2).
    let (s, _, _) = get_public(
        &f.app,
        &format!("/public/invoices/{token}/view"),
        &[("x-forwarded-for", "203.0.113.25")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let ev3 = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "invoice_viewed" }),
            )
            .await,
    );
    assert_eq!(count_views(&ev3), 2);

    // Original IP > 1 hour after first view -> recorded again (now 3).
    f.app.set_now(f.app.now() + Duration::minutes(50));
    let (s, _, _) = get_public(
        &f.app,
        &format!("/public/invoices/{token}/view"),
        &[("x-forwarded-for", "203.0.113.10")],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let ev4 = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "invoice_viewed" }),
            )
            .await,
    );
    assert_eq!(count_views(&ev4), 3);

    // 3. Public PDF download returns a real inline PDF.
    let (pdf_status, pdf_hdrs, pdf_bytes) = get_public(&f.app, &format!("/public/invoices/{token}/pdf"), &[]).await;
    assert_eq!(pdf_status, StatusCode::OK);
    assert_eq!(pdf_hdrs.get("content-type").unwrap(), "application/pdf");
    assert!(
        pdf_hdrs
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("inline;")
    );
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    // 4. Pay page before online payments enabled shows disabled notice.
    let (pay_status, _, pay_body) = get_public(&f.app, &format!("/public/pay/{token}"), &[]).await;
    assert_eq!(pay_status, StatusCode::OK);
    let pay_html = String::from_utf8(pay_body).unwrap();
    assert!(pay_html.contains("Online payments are not enabled"));
    assert!(!pay_html.contains("startCheckout()"));

    // 5. After onboarding Stripe Connect, /view includes Pay link and /pay shows Pay Now.
    onboard_stripe_connect(&f).await;
    let (_, _, view_after) = get_public(&f.app, &format!("/public/invoices/{token}/view"), &[]).await;
    assert!(
        String::from_utf8(view_after)
            .unwrap()
            .contains(&format!("/public/pay/{token}"))
    );

    let (_, _, pay_after) = get_public(&f.app, &format!("/public/pay/{token}"), &[]).await;
    let pay_after_html = String::from_utf8(pay_after).unwrap();
    assert!(pay_after_html.contains("Pay Now"));
    assert!(pay_after_html.contains(&format!("/public/pay/{token}/checkout")));

    // 6. Success page works regardless of remaining balance.
    let (succ_status, succ_hdrs, succ_body) = get_public(&f.app, &format!("/public/pay/{token}/success"), &[]).await;
    assert_eq!(succ_status, StatusCode::OK);
    assert_eq!(succ_hdrs.get("x-robots-tag").unwrap(), "noindex, nofollow");
    assert!(String::from_utf8(succ_body).unwrap().contains("Payment Received"));

    // 7. Verify unscoped queries still see zero invoice rows (RLS was never disabled).
    let mut unscoped = f.app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM invoices")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn voided_invoice_returns_410_and_paid_invoice_shows_already_paid() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    onboard_stripe_connect(&f).await;

    // 1. Voided invoice -> 410 Gone across all public routes.
    let (void_inv_id, _num, void_tok) = create_and_post_invoice(&f, 40_000, "Cancelled audit").await;
    TestApp::ok(
        f.app
            .confirm(&f.owner, f.company_id, "invoice.void", json!({ "id": void_inv_id }))
            .await,
    );

    for path in [
        format!("/public/invoices/{void_tok}/view"),
        format!("/public/invoices/{void_tok}/pdf"),
        format!("/public/pay/{void_tok}"),
        format!("/public/pay/{void_tok}/success"),
    ] {
        let (status, _, _) = get_public(&f.app, &path, &[]).await;
        assert_eq!(status, StatusCode::GONE, "expected 410 for {path}");
    }
    let (checkout_status, _) = post_public(&f.app, &format!("/public/pay/{void_tok}/checkout"), &[]).await;
    assert_eq!(checkout_status, StatusCode::GONE);

    // 2. Paid-in-full invoice -> /pay shows "Already Paid", checkout refused, /success still 200.
    let (paid_inv_id, _num2, paid_tok) = create_and_post_invoice(&f, 55_000, "Monthly bookkeeping").await;
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "payment.apply",
                json!({
                    "applications": [{ "invoice_id": paid_inv_id, "amount_cents": 55_000 }],
                    "method": "check",
                }),
            )
            .await,
    );

    let (pay_status, _, pay_body) = get_public(&f.app, &format!("/public/pay/{paid_tok}"), &[]).await;
    assert_eq!(pay_status, StatusCode::OK);
    let pay_html = String::from_utf8(pay_body).unwrap();
    assert!(pay_html.contains("Already Paid"));
    assert!(pay_html.contains(r#"<meta name="robots" content="noindex, nofollow">"#));

    let (chk_status, _) = post_public(&f.app, &format!("/public/pay/{paid_tok}/checkout"), &[]).await;
    assert_eq!(chk_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(f.fake_connect.checkout_session_calls().is_empty());

    let (succ_status, _, succ_body) = get_public(&f.app, &format!("/public/pay/{paid_tok}/success"), &[]).await;
    assert_eq!(succ_status, StatusCode::OK);
    assert!(String::from_utf8(succ_body).unwrap().contains("Payment Received"));
}

#[tokio::test]
async fn checkout_creates_connected_account_session_and_refuses_when_disabled() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (inv_id, inv_number, token) = create_and_post_invoice(&f, 150_000, "Implementation retainer").await;

    // Refused before Stripe Connect is connected.
    let (status, body) = post_public(&f.app, &format!("/public/pay/{token}/checkout"), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("not enabled"));
    assert!(f.fake_connect.checkout_session_calls().is_empty());

    // Onboard Stripe Connect (default accepted_payment_methods = ["card"]).
    let (acct_id, _, _) = onboard_stripe_connect(&f).await;

    let (status, body) = post_public(
        &f.app,
        &format!("/public/pay/{token}/checkout"),
        &[("x-forwarded-for", "198.51.100.7")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["checkout_url"]
            .as_str()
            .unwrap()
            .starts_with("https://checkout.stripe.test/")
    );
    let session_id = body["session_id"].as_str().unwrap().to_owned();

    let calls = f.fake_connect.checkout_session_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].account_id, acct_id);
    assert_eq!(calls[0].currency, "usd");
    assert_eq!(calls[0].line_item_name, format!("Invoice {inv_number}"));
    assert_eq!(calls[0].unit_amount_cents, Cents(150_000));
    assert_eq!(calls[0].payment_method_types, vec!["card"]);
    assert_eq!(calls[0].request_three_d_secure, "any");
    assert_eq!(calls[0].application_fee_amount_cents, Cents::ZERO);
    assert_eq!(calls[0].invoice_id, inv_id);
    assert_eq!(calls[0].company_id, f.company_id);
    assert_eq!(calls[0].customer_email.as_deref(), Some("billing@cedarridge.test"));
    assert_eq!(
        calls[0].success_url,
        format!("https://books.example.test/public/pay/{token}/success?session_id={{CHECKOUT_SESSION_ID}}")
    );
    assert_eq!(
        calls[0].cancel_url,
        format!("https://books.example.test/public/pay/{token}")
    );

    // Verify `checkout_started` event recorded with amount and IP.
    let events = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "checkout_started" }),
            )
            .await,
    );
    assert_eq!(events["events"].as_array().unwrap().len(), 1);
    assert_eq!(events["events"][0]["payload"]["amount_cents"], 150_000);
    assert_eq!(events["events"][0]["payload"]["ip_address"], "198.51.100.7");
    assert_eq!(events["events"][0]["payload"]["session_id"], session_id);

    // Enable ACH too + apply partial manual payment of $500 -> checkout uses remaining $1,000 balance.
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "stripe_connect.set_payment_methods",
                json!({ "accepted_payment_methods": ["card", "ach"] }),
            )
            .await,
    );
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "payment.apply",
                json!({
                    "applications": [{ "invoice_id": inv_id, "amount_cents": 50_000 }],
                    "method": "check",
                }),
            )
            .await,
    );

    let (status2, _) = post_public(&f.app, &format!("/public/pay/{token}/checkout"), &[]).await;
    assert_eq!(status2, StatusCode::OK);
    let calls = f.fake_connect.checkout_session_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].payment_method_types, vec!["card", "us_bank_account"]);
    assert_eq!(calls[1].unit_amount_cents, Cents(100_000));

    // Toggling online payments off refuses checkout.
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "stripe_connect.toggle",
                json!({ "enabled": false }),
            )
            .await,
    );
    let (status3, _) = post_public(&f.app, &format!("/public/pay/{token}/checkout"), &[]).await;
    assert_eq!(status3, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(f.fake_connect.checkout_session_calls().len(), 2);
}

/// Ported from `spec/services/books/payment_processors/stripe_connect_spec.rb`:
/// - Card success posts net to clearing, fee to expense, gross to A/R, and emails receipt.
/// - Fee-less payments still post Dr clearing / Cr A/R and link the JE.
/// - Webhook handling is idempotent on both Stripe event_id and checkout session_id.
#[tokio::test]
async fn webhook_card_success_feeless_regression_and_idempotency() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (acct_id, clearing_id, fee_id) = onboard_stripe_connect(&f).await;

    // ── Case 1: Card payment with Stripe fee from balance transaction ─────────
    let (inv1_id, inv1_num, _tok1) = create_and_post_invoice(&f, 100_000, "Systems setup").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_card_01".into(),
            amount_cents: Cents(100_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: Some(StripePaymentBalanceTransaction {
                id: "txn_test_card_01".into(),
                amount_cents: Cents(100_000),
                fee_cents: Cents(2_930),
                net_cents: Cents(97_070),
            }),
            balance_transaction_id: Some("txn_test_card_01".into()),
        },
    );

    let card_event = json!({
        "id": "evt_test_card_01",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_card_01",
                "payment_intent": "pi_test_card_01",
                "amount_total": 100_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv1_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });

    let (status, resp) = post_signed_webhook(&f.app, &card_event).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["duplicate"], false);
    let pay1_id = Uuid::parse_str(resp["payment_id"].as_str().unwrap()).unwrap();

    let pay1 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay1_id }))
            .await,
    );
    assert_eq!(pay1["payment"]["status"], "confirmed");
    assert_eq!(pay1["payment"]["method"], "card");
    assert_eq!(pay1["payment"]["receipt_mode"], "clearing");
    assert_eq!(pay1["payment"]["amount_cents"], 100_000);
    assert_eq!(pay1["payment"]["gross_amount_cents"], 100_000);
    assert_eq!(pay1["payment"]["fee_cents"], 2_930);
    assert_eq!(pay1["payment"]["fee_account_id"], fee_id.to_string());
    assert_eq!(pay1["payment"]["fee_description"], "Stripe card processing fee");
    assert_eq!(pay1["payment"]["payment_reference"], "Stripe pi_test_card_01");
    assert_eq!(pay1["payment"]["processor"], "stripe_connect");
    assert_eq!(pay1["payment"]["processor_id"], "cs_test_card_01");
    assert_eq!(pay1["payment"]["gl_status"], "posted");

    let je1_id = Uuid::parse_str(pay1["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je1 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "journal.get", json!({ "id": je1_id }))
            .await,
    );
    assert_eq!(
        je_lines_map(&je1),
        HashMap::from([
            (clearing_id, (97_070, 0)),
            (fee_id, (2_930, 0)),
            (f.ar_id, (0, 100_000)),
        ])
    );

    let inv1_after = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv1_id }))
            .await,
    );
    assert_eq!(inv1_after["invoice"]["balance_due_cents"], 0);
    assert_eq!(inv1_after["invoice"]["amount_paid_cents"], 100_000);

    // Receipt email dispatched to customer & recorded in email_outbox.
    let sent = f.mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, EmailKind::PaymentReceipt);
    assert_eq!(sent[0].to, vec!["billing@cedarridge.test", "ap@cedarridge.test"]);
    assert!(sent[0].text_body.contains(&inv1_num));
    assert!(sent[0].text_body.contains("$1,000.00"));

    let outbox = {
        let mut tx = f.app.store.begin(f.company_id).await.unwrap();
        let rows = mail_store::list_outbox_for_record(&mut tx, "payment", pay1_id)
            .await
            .unwrap();
        tx.rollback().await.ok();
        rows
    };
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].status, OutboxStatus::Sent);
    assert_eq!(outbox[0].kind, EmailKind::PaymentReceipt);

    // Replay 1: identical event_id -> duplicate: true, zero extra payments or emails.
    let (dup_status, dup_resp) = post_signed_webhook(&f.app, &card_event).await;
    assert_eq!(dup_status, StatusCode::OK);
    assert_eq!(dup_resp["duplicate"], true);
    assert_eq!(f.mailer.count(), 1);

    // Replay 2: DIFFERENT event_id for the SAME checkout session_id -> never posts twice!
    let mut replay_new_event = card_event.clone();
    replay_new_event["id"] = json!("evt_test_card_01_redelivery");
    let (rep_status, rep_resp) = post_signed_webhook(&f.app, &replay_new_event).await;
    assert_eq!(rep_status, StatusCode::OK);
    assert_eq!(rep_resp["ignored"], "payment_already_recorded");
    let all_payments = TestApp::ok(f.app.run(&f.owner, f.company_id, "payment.list", empty()).await);
    assert_eq!(all_payments["count"], 1);
    assert_eq!(f.mailer.count(), 1);

    // ── Case 2: Fee-less payment still posts Dr clearing / Cr A/R ───────────
    let (inv2_id, _inv2_num, _tok2) = create_and_post_invoice(&f, 75_000, "Advisory session").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_feeless_02".into(),
            amount_cents: Cents(75_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );
    let feeless_event = json!({
        "id": "evt_test_feeless_02",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_feeless_02",
                "payment_intent": "pi_test_feeless_02",
                "amount_total": 75_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv2_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (status2, resp2) = post_signed_webhook(&f.app, &feeless_event).await;
    assert_eq!(status2, StatusCode::OK);
    let pay2_id = Uuid::parse_str(resp2["payment_id"].as_str().unwrap()).unwrap();
    let pay2 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay2_id }))
            .await,
    );
    assert_eq!(pay2["payment"]["gl_status"], "posted");
    assert_eq!(pay2["payment"]["fee_cents"], 0);
    let je2_id = Uuid::parse_str(pay2["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je2 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "journal.get", json!({ "id": je2_id }))
            .await,
    );
    assert_eq!(
        je_lines_map(&je2),
        HashMap::from([(clearing_id, (75_000, 0)), (f.ar_id, (0, 75_000))])
    );

    // ── Case 3: Unexpanded balance_transaction ID falls back to retrieve_balance_transaction ──
    let (inv3_id, _inv3_num, _tok3) = create_and_post_invoice(&f, 40_000, "Quarterly check-in").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_unexp_03".into(),
            amount_cents: Cents(40_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: None,
            balance_transaction_id: Some("txn_test_unexp_03".into()),
        },
    );
    f.fake_connect.set_balance_transaction(
        &acct_id,
        StripePaymentBalanceTransaction {
            id: "txn_test_unexp_03".into(),
            amount_cents: Cents(40_000),
            fee_cents: Cents(1_190),
            net_cents: Cents(38_810),
        },
    );
    let unexp_event = json!({
        "id": "evt_test_unexp_03",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_unexp_03",
                "payment_intent": "pi_test_unexp_03",
                "amount_total": 40_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv3_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (status3, resp3) = post_signed_webhook(&f.app, &unexp_event).await;
    assert_eq!(status3, StatusCode::OK);
    let pay3_id = Uuid::parse_str(resp3["payment_id"].as_str().unwrap()).unwrap();
    let pay3 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay3_id }))
            .await,
    );
    assert_eq!(pay3["payment"]["fee_cents"], 1_190);
    assert_eq!(
        f.fake_connect.retrieve_balance_transaction_calls(),
        vec![(acct_id.clone(), "txn_test_unexp_03".to_owned())]
    );
}

/// Ported from `spec/services/books/payment_processors/stripe_connect_spec.rb`:
/// - ACH checkout starts pending (no fee yet) and notifies customer + owners/admins.
/// - `checkout.session.async_payment_succeeded` re-reads the settled ACH fee,
///   confirms & applies the payment, and books net to clearing / fee to expense / gross to A/R.
/// - `checkout.session.async_payment_failed` marks pending payment void, emits an
///   in-app `stripe_connect.ach_payment_failed` event, and emails customer + owners/admins.
#[tokio::test]
async fn webhook_ach_pending_settled_fee_reread_and_ach_failure() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (acct_id, clearing_id, fee_id) = onboard_stripe_connect(&f).await;

    let admin = f.app.person("Taylor Vance").await;
    let viewer = f.app.person("Jordan Patel").await;
    f.app.grant(f.company_id, &admin, Role::Admin).await;
    f.app.grant(f.company_id, &viewer, Role::Viewer).await;

    // ── ACH Success Lifecycle ────────────────────────────────────────────────
    let (inv1_id, inv1_num, _tok1) = create_and_post_invoice(&f, 385_000, "Annual platform retainer").await;
    // At checkout time, ACH has no balance transaction yet (fee = 0).
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_ach_ok".into(),
            amount_cents: Cents(385_000),
            payment_method_types: vec!["card".into(), "us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );

    let ach_initiated_event = json!({
        "id": "evt_test_ach_init_1",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_ok",
                "payment_intent": "pi_test_ach_ok",
                "amount_total": 385_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv1_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });

    let (st1, res1) = post_signed_webhook(&f.app, &ach_initiated_event).await;
    assert_eq!(st1, StatusCode::OK);
    let ach_pay_id = Uuid::parse_str(res1["payment_id"].as_str().unwrap()).unwrap();

    let pending_pay = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": ach_pay_id }))
            .await,
    );
    assert_eq!(pending_pay["payment"]["status"], "pending");
    assert_eq!(pending_pay["payment"]["method"], "ach");
    assert_eq!(pending_pay["payment"]["fee_cents"], 0);
    assert_eq!(pending_pay["payment"]["journal_entry_id"], Value::Null);

    // Invoice balance is untouched while ACH is pending.
    let inv1_pending = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv1_id }))
            .await,
    );
    assert_eq!(inv1_pending["invoice"]["balance_due_cents"], 385_000);

    // Customer received `payment_initiated`, owners + admins (2 people, NOT viewer) got owner notice.
    let init_emails = f.mailer.sent();
    assert_eq!(init_emails.len(), 2);
    assert_eq!(init_emails[0].kind, EmailKind::PaymentInitiated);
    assert_eq!(init_emails[0].to, vec!["billing@cedarridge.test", "ap@cedarridge.test"]);
    assert_eq!(init_emails[1].kind, EmailKind::OwnerPaymentNotification);
    assert_eq!(init_emails[1].to.len(), 2);
    assert!(init_emails[1].subject.contains("Payment initiated"));
    f.mailer.clear();

    // 3 days later: ACH settles and Stripe attaches the $5.00 (500 cents) balance transaction.
    f.app.set_now(f.app.now() + Duration::days(3));
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_ach_ok".into(),
            amount_cents: Cents(385_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: Some(StripePaymentBalanceTransaction {
                id: "txn_test_ach_settled".into(),
                amount_cents: Cents(385_000),
                fee_cents: Cents(500),
                net_cents: Cents(384_500),
            }),
            balance_transaction_id: Some("txn_test_ach_settled".into()),
        },
    );

    let ach_succeeded_event = json!({
        "id": "evt_test_ach_succ_1",
        "type": "checkout.session.async_payment_succeeded",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_ok",
                "payment_intent": "pi_test_ach_ok",
                "amount_total": 385_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv1_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });

    let (st2, res2) = post_signed_webhook(&f.app, &ach_succeeded_event).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(res2["payment_id"], ach_pay_id.to_string());

    let settled_pay = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": ach_pay_id }))
            .await,
    );
    assert_eq!(settled_pay["payment"]["status"], "confirmed");
    assert_eq!(settled_pay["payment"]["fee_cents"], 500);
    assert_eq!(settled_pay["payment"]["gross_amount_cents"], 385_000);
    assert_eq!(settled_pay["payment"]["fee_description"], "Stripe ACH processing fee");
    assert_eq!(settled_pay["payment"]["gl_status"], "posted");

    let je_id = Uuid::parse_str(settled_pay["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "journal.get", json!({ "id": je_id }))
            .await,
    );
    assert_eq!(
        je_lines_map(&je),
        HashMap::from([(clearing_id, (384_500, 0)), (fee_id, (500, 0)), (f.ar_id, (0, 385_000)),])
    );

    let inv1_paid = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv1_id }))
            .await,
    );
    assert_eq!(inv1_paid["invoice"]["balance_due_cents"], 0);

    let receipt_emails = f.mailer.sent();
    assert_eq!(receipt_emails.len(), 1);
    assert_eq!(receipt_emails[0].kind, EmailKind::PaymentReceipt);
    assert!(receipt_emails[0].text_body.contains(&inv1_num));
    f.mailer.clear();

    // Redelivering async_payment_succeeded with a new event_id is a safe no-op.
    let mut dup_succ = ach_succeeded_event.clone();
    dup_succ["id"] = json!("evt_test_ach_succ_1_replay");
    let (st_rep, res_rep) = post_signed_webhook(&f.app, &dup_succ).await;
    assert_eq!(st_rep, StatusCode::OK);
    assert_eq!(res_rep["ignored"], "payment_not_pending");
    assert_eq!(f.mailer.count(), 0);

    // ── ACH Failure Lifecycle ────────────────────────────────────────────────
    let (inv2_id, inv2_num, _tok2) = create_and_post_invoice(&f, 210_000, "Field audit").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_ach_fail".into(),
            amount_cents: Cents(210_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );

    let ach_fail_init = json!({
        "id": "evt_test_ach_fail_init",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_fail",
                "payment_intent": "pi_test_ach_fail",
                "amount_total": 210_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv2_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st3, res3) = post_signed_webhook(&f.app, &ach_fail_init).await;
    assert_eq!(st3, StatusCode::OK);
    let fail_pay_id = Uuid::parse_str(res3["payment_id"].as_str().unwrap()).unwrap();
    f.mailer.clear();

    let ach_failed_event = json!({
        "id": "evt_test_ach_failed",
        "type": "checkout.session.async_payment_failed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_fail",
                "payment_intent": "pi_test_ach_fail",
                "amount_total": 210_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv2_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st4, _) = post_signed_webhook(&f.app, &ach_failed_event).await;
    assert_eq!(st4, StatusCode::OK);

    let voided_pay = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": fail_pay_id }))
            .await,
    );
    assert_eq!(voided_pay["payment"]["status"], "void");

    // Invoice remains open with full balance due.
    let inv2_after = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv2_id }))
            .await,
    );
    assert_eq!(inv2_after["invoice"]["balance_due_cents"], 210_000);

    // Explicit in-app notification event recorded on the company event log (#78 "Don't carry over").
    let fail_events = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "stripe_connect.ach_payment_failed" }),
            )
            .await,
    );
    assert_eq!(fail_events["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        fail_events["events"][0]["payload"]["payment_id"],
        fail_pay_id.to_string()
    );
    assert_eq!(fail_events["events"][0]["payload"]["invoice_number"], inv2_num);
    assert_eq!(fail_events["events"][0]["payload"]["amount_cents"], 210_000);

    // Both customer and owners/admins receive failure emails via Mailer + outbox.
    let fail_emails = f.mailer.sent();
    assert_eq!(fail_emails.len(), 2);
    assert_eq!(fail_emails[0].kind, EmailKind::PaymentFailed);
    assert_eq!(fail_emails[0].to, vec!["billing@cedarridge.test", "ap@cedarridge.test"]);
    assert_eq!(fail_emails[1].kind, EmailKind::OwnerPaymentNotification);
    assert_eq!(fail_emails[1].to.len(), 2);
    assert!(fail_emails[1].subject.contains("Payment failed"));
}

/// Tests #78 "Don't carry over": when a manual payment reduces or clears an
/// invoice's balance while Stripe Checkout is in flight, completion re-checks
/// the balance, applies `min(gross, balance)`, and records the excess
/// explicitly as unapplied credit + `stripe_connect.payment_overpaid` event.
#[tokio::test]
async fn webhook_overpayment_rechecks_balance_and_records_excess_explicitly() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (acct_id, clearing_id, fee_id) = onboard_stripe_connect(&f).await;

    // ── Case A: Partial manual payment recorded while checkout in flight ─────
    let (inv1_id, _inv1_num, _tok1) = create_and_post_invoice(&f, 100_000, "Phase 1 build").await;
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "payment.apply",
                json!({
                    "applications": [{ "invoice_id": inv1_id, "amount_cents": 40_000 }],
                    "method": "check",
                }),
            )
            .await,
    );

    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_overpay_partial".into(),
            amount_cents: Cents(100_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: Some(StripePaymentBalanceTransaction {
                id: "txn_test_overpay_1".into(),
                amount_cents: Cents(100_000),
                fee_cents: Cents(300),
                net_cents: Cents(99_700),
            }),
            balance_transaction_id: Some("txn_test_overpay_1".into()),
        },
    );

    let partial_overpay_event = json!({
        "id": "evt_test_overpay_partial",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_overpay_partial",
                "payment_intent": "pi_test_overpay_partial",
                "amount_total": 100_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv1_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st1, res1) = post_signed_webhook(&f.app, &partial_overpay_event).await;
    assert_eq!(st1, StatusCode::OK);
    let pay1_id = Uuid::parse_str(res1["payment_id"].as_str().unwrap()).unwrap();

    let pay1 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay1_id }))
            .await,
    );
    assert_eq!(pay1["payment"]["amount_cents"], 100_000);
    assert_eq!(pay1["payment"]["applied_cents"], 60_000);
    assert_eq!(pay1["payment"]["unapplied_cents"], 40_000);
    assert_eq!(pay1["payment"]["gl_status"], "posted");

    let je1_id = Uuid::parse_str(pay1["payment"]["journal_entry_id"].as_str().unwrap()).unwrap();
    let je1 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "journal.get", json!({ "id": je1_id }))
            .await,
    );
    assert_eq!(
        je_lines_map(&je1),
        HashMap::from([(clearing_id, (59_700, 0)), (fee_id, (300, 0)), (f.ar_id, (0, 60_000)),])
    );

    let inv1_after = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv1_id }))
            .await,
    );
    assert_eq!(inv1_after["invoice"]["balance_due_cents"], 0);

    // ── Case B: Full manual payment recorded while checkout in flight ────────
    let (inv2_id, _inv2_num, _tok2) = create_and_post_invoice(&f, 50_000, "Phase 2 build").await;
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "payment.apply",
                json!({
                    "applications": [{ "invoice_id": inv2_id, "amount_cents": 50_000 }],
                    "method": "wire",
                }),
            )
            .await,
    );

    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_overpay_full".into(),
            amount_cents: Cents(50_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );
    let full_overpay_event = json!({
        "id": "evt_test_overpay_full",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_overpay_full",
                "payment_intent": "pi_test_overpay_full",
                "amount_total": 50_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv2_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st2, res2) = post_signed_webhook(&f.app, &full_overpay_event).await;
    assert_eq!(st2, StatusCode::OK);
    let pay2_id = Uuid::parse_str(res2["payment_id"].as_str().unwrap()).unwrap();

    // Payment was NOT silently dropped — full $500 recorded explicitly as unapplied credit.
    let pay2 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay2_id }))
            .await,
    );
    assert_eq!(pay2["payment"]["status"], "confirmed");
    assert_eq!(pay2["payment"]["amount_cents"], 50_000);
    assert_eq!(pay2["payment"]["applied_cents"], 0);
    assert_eq!(pay2["payment"]["unapplied_cents"], 50_000);

    // ── Case C: ACH settles after a partial manual payment reduced the balance ──
    let (inv3_id, _inv3_num, _tok3) = create_and_post_invoice(&f, 80_000, "Phase 3 build").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_ach_overpay".into(),
            amount_cents: Cents(80_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );
    let ach_init = json!({
        "id": "evt_test_ach_overpay_init",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_overpay",
                "payment_intent": "pi_test_ach_overpay",
                "amount_total": 80_000,
                "payment_status": "unpaid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv3_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st3_init, res3_init) = post_signed_webhook(&f.app, &ach_init).await;
    assert_eq!(st3_init, StatusCode::OK);
    let pay3_id = Uuid::parse_str(res3_init["payment_id"].as_str().unwrap()).unwrap();

    // Before ACH settles, $300 manual payment lands -> balance is now $500.
    TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "payment.apply",
                json!({
                    "applications": [{ "invoice_id": inv3_id, "amount_cents": 30_000 }],
                    "method": "check",
                }),
            )
            .await,
    );

    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_ach_overpay".into(),
            amount_cents: Cents(80_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: Some(StripePaymentBalanceTransaction {
                id: "txn_test_ach_overpay".into(),
                amount_cents: Cents(80_000),
                fee_cents: Cents(500),
                net_cents: Cents(79_500),
            }),
            balance_transaction_id: Some("txn_test_ach_overpay".into()),
        },
    );
    let ach_succ = json!({
        "id": "evt_test_ach_overpay_succ",
        "type": "checkout.session.async_payment_succeeded",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_ach_overpay",
                "payment_intent": "pi_test_ach_overpay",
                "amount_total": 80_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv3_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st3_succ, _) = post_signed_webhook(&f.app, &ach_succ).await;
    assert_eq!(st3_succ, StatusCode::OK);

    let pay3 = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay3_id }))
            .await,
    );
    assert_eq!(pay3["payment"]["status"], "confirmed");
    assert_eq!(pay3["payment"]["amount_cents"], 80_000);
    assert_eq!(pay3["payment"]["applied_cents"], 50_000);
    assert_eq!(pay3["payment"]["unapplied_cents"], 30_000);
    assert_eq!(pay3["payment"]["fee_cents"], 500);

    let overpay_events = TestApp::ok(
        f.app
            .run(
                &f.owner,
                f.company_id,
                "event.list",
                json!({ "kind": "stripe_connect.payment_overpaid" }),
            )
            .await,
    );
    assert_eq!(overpay_events["events"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn webhook_survives_mailer_failure_and_blocks_cross_company_metadata() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (acct_id, _, _) = onboard_stripe_connect(&f).await;

    // 1. Cross-company metadata mismatch is ignored safely.
    let other_company = f.app.company(&f.owner).await;
    let (inv_id, _num, _tok) = create_and_post_invoice(&f, 30_000, "Monthly support").await;

    let mismatch_event = json!({
        "id": "evt_test_mismatch",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_mismatch",
                "payment_intent": "pi_test_mismatch",
                "amount_total": 30_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv_id.to_string(),
                    "company_id": other_company.to_string(),
                }
            }
        }
    });
    let (st_mm, resp_mm) = post_signed_webhook(&f.app, &mismatch_event).await;
    assert_eq!(st_mm, StatusCode::OK);
    assert_eq!(resp_mm["ignored"], "company_mismatch");
    let inv_untouched = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(inv_untouched["invoice"]["balance_due_cents"], 30_000);

    // 2. Mailer failure records failed outbox row without rolling back the payment.
    f.mailer.fail_next("simulated transport outage");
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_mail_fail".into(),
            amount_cents: Cents(30_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );
    let ok_event = json!({
        "id": "evt_test_mail_fail",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_mail_fail",
                "payment_intent": "pi_test_mail_fail",
                "amount_total": 30_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st_ok, resp_ok) = post_signed_webhook(&f.app, &ok_event).await;
    assert_eq!(st_ok, StatusCode::OK);
    let pay_id = Uuid::parse_str(resp_ok["payment_id"].as_str().unwrap()).unwrap();

    let inv_paid = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(inv_paid["invoice"]["balance_due_cents"], 0);

    let outbox = {
        let mut tx = f.app.store.begin(f.company_id).await.unwrap();
        let rows = mail_store::list_outbox_for_record(&mut tx, "payment", pay_id)
            .await
            .unwrap();
        tx.rollback().await.ok();
        rows
    };
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].status, OutboxStatus::Failed);
    assert!(
        outbox[0]
            .error
            .as_deref()
            .unwrap()
            .contains("simulated transport outage")
    );

    // 3. Checkout completion for a voided invoice is ignored cleanly.
    let (void_inv_id, _vnum, _vtok) = create_and_post_invoice(&f, 20_000, "Voided engagement").await;
    TestApp::ok(
        f.app
            .confirm(&f.owner, f.company_id, "invoice.void", json!({ "id": void_inv_id }))
            .await,
    );
    let void_event = json!({
        "id": "evt_test_void_inv",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_void_inv",
                "payment_intent": "pi_test_void_inv",
                "amount_total": 20_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": void_inv_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });
    let (st_void, resp_void) = post_signed_webhook(&f.app, &void_event).await;
    assert_eq!(st_void, StatusCode::OK);
    assert_eq!(resp_void["ignored"], "invoice_not_posted");
}

#[tokio::test]
async fn webhook_retries_stripe_lookup_failures_and_out_of_order_async_events() {
    let Some(f) = setup_fixture().await else {
        return;
    };
    let (acct_id, _clearing_id, _fee_id) = onboard_stripe_connect(&f).await;

    // ── A transient Stripe lookup failure must not post the payment with fee = 0 ──
    let (inv_id, _num, _tok) = create_and_post_invoice(&f, 50_000, "Quarterly support").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_retry_01".into(),
            amount_cents: Cents(50_000),
            payment_method_types: vec!["card".into()],
            charge_payment_method_type: Some("card".into()),
            balance_transaction: Some(StripePaymentBalanceTransaction {
                id: "txn_test_retry_01".into(),
                amount_cents: Cents(50_000),
                fee_cents: Cents(1_480),
                net_cents: Cents(48_520),
            }),
            balance_transaction_id: Some("txn_test_retry_01".into()),
        },
    );
    let card_event = json!({
        "id": "evt_test_retry_01",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": {
            "object": {
                "id": "cs_test_retry_01",
                "payment_intent": "pi_test_retry_01",
                "amount_total": 50_000,
                "payment_status": "paid",
                "currency": "usd",
                "metadata": {
                    "invoice_id": inv_id.to_string(),
                    "company_id": f.company_id.to_string(),
                }
            }
        }
    });

    f.fake_connect
        .fail_retrieve_payment_intent(Some("connection reset".into()));
    let (st_fail, _) = post_signed_webhook(&f.app, &card_event).await;
    assert_eq!(st_fail, StatusCode::INTERNAL_SERVER_ERROR);
    let inv_after_fail = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": inv_id }))
            .await,
    );
    assert_eq!(inv_after_fail["invoice"]["balance_due_cents"], 50_000);

    // Stripe redelivers the same event once the lookup works: the fee is booked.
    f.fake_connect.fail_retrieve_payment_intent(None);
    let (st_ok, resp_ok) = post_signed_webhook(&f.app, &card_event).await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(resp_ok["duplicate"], false);
    let pay_id = Uuid::parse_str(resp_ok["payment_id"].as_str().unwrap()).unwrap();
    let pay = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": pay_id }))
            .await,
    );
    assert_eq!(pay["payment"]["fee_cents"], 1_480);
    assert_eq!(pay["payment"]["status"], "confirmed");

    // ── An async success delivered before checkout.session.completed is retried ──
    let (ach_inv_id, _n2, _t2) = create_and_post_invoice(&f, 72_000, "Implementation phase two").await;
    f.fake_connect.set_payment_intent(
        &acct_id,
        StripePaymentIntent {
            id: "pi_test_order_02".into(),
            amount_cents: Cents(72_000),
            payment_method_types: vec!["us_bank_account".into()],
            charge_payment_method_type: Some("us_bank_account".into()),
            balance_transaction: None,
            balance_transaction_id: None,
        },
    );
    let session = |status: &str| {
        json!({
            "id": "cs_test_order_02",
            "payment_intent": "pi_test_order_02",
            "amount_total": 72_000,
            "payment_status": status,
            "currency": "usd",
            "metadata": {
                "invoice_id": ach_inv_id.to_string(),
                "company_id": f.company_id.to_string(),
            }
        })
    };
    let succeeded_event = json!({
        "id": "evt_test_order_succeeded",
        "type": "checkout.session.async_payment_succeeded",
        "account": acct_id,
        "data": { "object": session("paid") }
    });
    let completed_event = json!({
        "id": "evt_test_order_completed",
        "type": "checkout.session.completed",
        "account": acct_id,
        "data": { "object": session("unpaid") }
    });

    let (st_early, _) = post_signed_webhook(&f.app, &succeeded_event).await;
    assert_eq!(st_early, StatusCode::INTERNAL_SERVER_ERROR);

    let (st_completed, resp_completed) = post_signed_webhook(&f.app, &completed_event).await;
    assert_eq!(st_completed, StatusCode::OK);
    let ach_pay_id = Uuid::parse_str(resp_completed["payment_id"].as_str().unwrap()).unwrap();

    // The early event was not recorded as processed, so its retry now confirms the payment.
    let (st_retry, resp_retry) = post_signed_webhook(&f.app, &succeeded_event).await;
    assert_eq!(st_retry, StatusCode::OK);
    assert_eq!(resp_retry["duplicate"], false);
    let ach_pay = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "payment.get", json!({ "id": ach_pay_id }))
            .await,
    );
    assert_eq!(ach_pay["payment"]["status"], "confirmed");
    let ach_inv = TestApp::ok(
        f.app
            .run(&f.owner, f.company_id, "invoice.get", json!({ "id": ach_inv_id }))
            .await,
    );
    assert_eq!(ach_inv["invoice"]["balance_due_cents"], 0);
}
