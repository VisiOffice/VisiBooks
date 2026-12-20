mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::mail::{
    DEFAULT_SES_CONFIGURATION_SET, EmailKind, HEADER_INVOICE_ID, HEADER_SES_CONFIGURATION_SET, OutboxStatus,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::entitlement::{
    BoxFuture, Entitlement, EntitlementError, EntitlementInfo, EntitlementStatus, Plan,
};
use visibooks_server::mailer::RecordingMailer;
use visibooks_store::mail as mail_store;

struct StaticPlanEntitlement {
    plan: Plan,
}

impl Entitlement for StaticPlanEntitlement {
    fn check<'a>(&'a self, _subject: &'a str) -> BoxFuture<'a, Result<EntitlementStatus, EntitlementError>> {
        let plan = self.plan;
        Box::pin(async move {
            Ok(EntitlementStatus::Suite {
                info: EntitlementInfo {
                    plan,
                    until: None,
                    grace: false,
                    max_age: 300,
                    stale_ok: 86_400,
                },
                stale: false,
            })
        })
    }
}

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

fn extract_pdf_text(bytes: &[u8]) -> String {
    assert!(bytes.starts_with(b"%PDF-"), "expected valid PDF header");
    let doc = lopdf::Document::load_mem(bytes).expect("PDF must parse cleanly");
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    assert!(!pages.is_empty());
    doc.extract_text(&pages).expect("PDF text extraction must succeed")
}

async fn get_http(app: &TestApp, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

async fn setup_posting_accounts(app: &TestApp, owner: &Actor, company: Uuid) {
    let ar = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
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
                json!({ "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
            )
            .await,
        ),
        "account",
    );
    let tax_payable = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Sales Tax Payable", "account_type": "liability" }),
            )
            .await,
        ),
        "account",
    );
    let sales_discounts = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Sales Discounts", "account_type": "revenue" }),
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
                "default_revenue_account_id": revenue,
                "tax_payable_account_id": tax_payable,
                "sales_discounts_account_id": sales_discounts,
            }),
        )
        .await,
    );
}

async fn create_customer(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    name: &str,
    email: Option<&str>,
    email_recipients: &[&str],
    billing_address: Value,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            owner,
            company,
            "contact.create",
            json!({
                "name": name,
                "contact_type": "customer",
                "email": email,
                "email_recipients": email_recipients,
                "billing_address": billing_address,
            }),
        )
        .await,
    );
    id_of(&res, "contact")
}

async fn create_sample_draft(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    tax_rate_id: Option<Uuid>,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-14",
                "default_tax_rate_id": tax_rate_id,
                "discount_cents": 2500,
                "notes": "Net 30. Thank you for your business!",
                "lines": [
                    { "description": "Bookkeeping Setup", "quantity": "2", "unit_price_cents": 15000, "position": 1 },
                    { "description": "Monthly Advisory", "quantity": "1.5", "unit_price_cents": 10000, "position": 2 }
                ]
            }),
        )
        .await,
    );
    id_of(&created, "invoice")
}

#[tokio::test]
async fn invoice_pdf_renders_totals_billing_address_lines_notes_and_downloads() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&stranger).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.open_books(&owner, c, "2025-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "company.rename", json!({ "name": "Beacon Accounting LLC" }))
            .await,
    );
    setup_posting_accounts(&app, &owner, c).await;

    let tax_rate_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "City Sales Tax", "rate_millipercent": 8875, "kind": "sales" }),
            )
            .await,
        ),
        "tax_rate",
    );

    let customer = create_customer(
        &app,
        &owner,
        c,
        "Cascade Hardware",
        Some("ap@cascade.example.test"),
        &[],
        json!({
            "street1": "742 Evergreen Terrace",
            "street2": "Unit B",
            "city": "Portland",
            "state": "OR",
            "postal_code": "97205",
            "country": "USA"
        }),
    )
    .await;

    // Subtotal = 300.00 + 150.00 = 450.00
    // Discount = 25.00
    // Tax (8.875% per line): 300.00 * 8.875% = 26.63; 150.00 * 8.875% = 13.31 -> 39.94
    // Total = 450.00 - 25.00 + 39.94 = 464.94
    let inv_id = create_sample_draft(&app, &owner, c, customer, Some(tax_rate_id)).await;

    // Draft PDF works for Viewer and read-only agents.
    let (ro_agent, _) = app.agent(c, &owner, &[Permission::Read]).await;
    let draft_pdf = TestApp::ok(app.run(&viewer, c, "invoice.pdf", json!({ "id": inv_id })).await);
    assert_eq!(draft_pdf["content_type"], "application/pdf");
    assert!(draft_pdf["filename"].as_str().unwrap().starts_with("invoice-draft-"));
    let draft_url = draft_pdf["download_url"].as_str().unwrap();
    let draft_sha = draft_pdf["sha256"].as_str().unwrap().to_owned();
    assert!(draft_pdf["download_url_expires_at"].as_str().is_some());

    // Read-only agent can also call invoice.pdf.
    TestApp::ok(app.run(&ro_agent, c, "invoice.pdf", json!({ "id": inv_id })).await);

    // Company isolation: another company gets not_found.
    assert_eq!(
        code(
            app.run(&stranger, other_c, "invoice.pdf", json!({ "id": inv_id }))
                .await
        ),
        "not_found"
    );

    // Download draft PDF via existing `/api/blobs/download` route and extract text.
    let (status, headers, bytes) = get_http(&app, draft_url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/pdf");
    let text = extract_pdf_text(&bytes);
    assert!(text.contains("Beacon Accounting LLC"), "{text}");
    assert!(text.contains("INVOICE"), "{text}");
    assert!(text.contains("Draft"), "{text}");
    assert!(text.contains("Cascade Hardware"), "{text}");
    assert!(text.contains("742 Evergreen Terrace"), "{text}");
    assert!(text.contains("Unit B"), "{text}");
    assert!(text.contains("Portland, OR 97205"), "{text}");
    assert!(text.contains("USA"), "{text}");
    assert!(text.contains("ap@cascade.example.test"), "{text}");
    assert!(text.contains("Bookkeeping Setup"), "{text}");
    assert!(text.contains("Monthly Advisory"), "{text}");
    assert!(text.contains("1.5"), "{text}");
    assert!(text.contains("Subtotal"), "{text}");
    assert!(text.contains("$450.00"), "{text}");
    assert!(text.contains("Discount"), "{text}");
    assert!(text.contains("-$25.00"), "{text}");
    assert!(text.contains("Tax (8.875%)"), "{text}");
    assert!(text.contains("$39.94"), "{text}");
    assert!(text.contains("Total"), "{text}");
    assert!(text.contains("$464.94"), "{text}");
    assert!(text.contains("Paid"), "{text}");
    assert!(text.contains("$0.00"), "{text}");
    assert!(text.contains("Balance Due"), "{text}");
    assert!(text.contains("Net 30. Thank you for your business!"), "{text}");
    assert!(
        !text.contains("Payment due by"),
        "draft should not show payment due callout"
    );

    // Post invoice and apply a $200.00 partial payment -> PDF updates to show Paid & Balance Due.
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    let payment = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "received_at": "2026-01-20",
                "amount_cents": 20000,
                "method": "ach",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 20000 }]
            }),
        )
        .await,
    );
    assert_eq!(payment["payment"]["amount_cents"], 20000);

    let posted_pdf = TestApp::ok(app.run(&owner, c, "invoice.pdf", json!({ "id": inv_id })).await);
    assert_eq!(posted_pdf["filename"], "INV-00001.pdf");
    assert_ne!(posted_pdf["sha256"].as_str().unwrap(), draft_sha);
    let posted_url = posted_pdf["download_url"].as_str().unwrap();

    let (status2, headers2, bytes2) = get_http(&app, posted_url).await;
    assert_eq!(status2, StatusCode::OK);
    assert!(
        headers2
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("INV-00001.pdf")
    );
    let text2 = extract_pdf_text(&bytes2);
    assert!(text2.contains("INV-00001"), "{text2}");
    assert!(text2.contains("Posted"), "{text2}");
    assert!(text2.contains("$200.00"), "{text2}");
    assert!(text2.contains("$264.94"), "{text2}");
    assert!(text2.contains("Payment due by February 14, 2026"), "{text2}");
}

#[tokio::test]
async fn invoice_send_enforces_rules_records_outbox_and_emits_event() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let other_owner = app.person("OtherOwner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&other_owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    app.open_books(&owner, c, "2025-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "company.rename", json!({ "name": "Harbor Books" }))
            .await,
    );
    setup_posting_accounts(&app, &owner, c).await;

    let customer_no_email = create_customer(&app, &owner, c, "No Email Co", None, &[], json!({})).await;
    let customer_with_email = create_customer(
        &app,
        &owner,
        c,
        "Riverfront Builders",
        Some("billing@riverfront.example.test"),
        &["ap@riverfront.example.test", "BILLING@riverfront.example.test"],
        json!({ "street1": "100 River Rd", "city": "Bend", "state": "OR", "postal_code": "97701" }),
    )
    .await;

    let draft_id = create_sample_draft(&app, &owner, c, customer_with_email, None).await;

    // Permissions: Viewer -> forbidden, Agent -> person_only.
    assert_eq!(
        code(app.preview(&viewer, c, "invoice.send", json!({ "id": draft_id })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&agent, c, "invoice.send", json!({ "id": draft_id })).await),
        "person_only"
    );

    // Draft invoice cannot be sent.
    assert_eq!(
        code(app.preview(&owner, c, "invoice.send", json!({ "id": draft_id })).await),
        "invoice_not_posted"
    );

    // Post an invoice for customer with NO email -> refuses with `no_recipients`.
    let no_email_inv = create_sample_draft(&app, &owner, c, customer_no_email, None).await;
    TestApp::ok(
        app.confirm(&owner, c, "invoice.post", json!({ "id": no_email_inv }))
            .await,
    );
    assert_eq!(
        code(
            app.preview(&owner, c, "invoice.send", json!({ "id": no_email_inv }))
                .await
        ),
        "no_recipients"
    );

    // Post the real invoice.
    let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": draft_id })).await);
    let payment_token = posted["invoice"]["payment_token"].as_str().unwrap().to_owned();
    assert_eq!(mailer.count(), 0, "auto_send_on_post defaults to false");

    // Malformed explicit `to` is rejected.
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "invoice.send",
                json!({ "id": draft_id, "to": ["bad-email\r\nBcc: evil@example.test"] }),
            )
            .await
        ),
        "invalid_input"
    );

    // Commit without confirm_token is refused (`needs_confirmation`).
    assert_eq!(
        code(app.run(&owner, c, "invoice.send", json!({ "id": draft_id })).await),
        "needs_confirmation"
    );

    // Preview does NOT send email, does NOT insert outbox, does NOT set last_sent_at, does NOT burn daily cap.
    let prev = TestApp::ok(app.preview(&owner, c, "invoice.send", json!({ "id": draft_id })).await);
    assert_eq!(prev["preview"], true);
    assert_eq!(prev["sent"], false);
    assert_eq!(
        prev["recipients"],
        json!(["billing@riverfront.example.test", "ap@riverfront.example.test"])
    );
    assert_eq!(mailer.count(), 0);

    let before_send = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(before_send["invoice"]["last_sent_at"], Value::Null);
    assert_eq!(before_send["invoice"]["last_send_status"], Value::Null);

    // Confirm sends the email with PDF attachment, tracking headers, and public view/pay links.
    let sent = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": draft_id })).await);
    assert_eq!(sent["sent"], true);
    assert_eq!(
        sent["recipients"],
        json!(["billing@riverfront.example.test", "ap@riverfront.example.test"])
    );
    assert_eq!(sent["attach_pdf"], true);
    assert_eq!(sent["daily_emails_sent"], 1);
    assert_eq!(sent["daily_email_cap"], 50);
    assert!(sent["last_sent_at"].as_str().is_some());
    assert_eq!(sent["invoice"]["last_send_status"], "sent");
    assert_eq!(sent["invoice"]["last_send_error"], Value::Null);

    // Inspect recorded outbound email.
    assert_eq!(mailer.count(), 1);
    let recorded = &mailer.sent()[0];
    assert_eq!(recorded.kind, EmailKind::InvoicePosted);
    assert_eq!(recorded.from, "Harbor Books via VisiBooks <hello@visibooks.app>");
    assert_eq!(recorded.subject, "Invoice INV-00002 from Harbor Books");
    assert_eq!(
        recorded.to,
        vec!["billing@riverfront.example.test", "ap@riverfront.example.test"]
    );
    assert_eq!(
        recorded.headers.get(HEADER_INVOICE_ID).map(String::as_str),
        Some(draft_id.to_string().as_str())
    );
    assert_eq!(
        recorded.headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
        Some(DEFAULT_SES_CONFIGURATION_SET)
    );
    assert!(
        recorded
            .text_body
            .contains(&format!("/public/invoices/{payment_token}/view"))
    );
    assert!(recorded.text_body.contains(&format!("/public/pay/{payment_token}")));
    assert_eq!(recorded.attachments.len(), 1);
    assert_eq!(recorded.attachments[0].filename, "INV-00002.pdf");
    assert_eq!(recorded.attachments[0].content_type, "application/pdf");
    let attached_pdf_text = extract_pdf_text(&recorded.attachments[0].content);
    assert!(attached_pdf_text.contains("INV-00002"), "{attached_pdf_text}");
    assert!(attached_pdf_text.contains("100 River Rd"), "{attached_pdf_text}");
    assert!(attached_pdf_text.contains("-$25.00"), "{attached_pdf_text}");

    // Outbox row exists in company `c` and is hidden from `other_c` (forced RLS).
    let mut tx = app.store.begin(c).await.unwrap();
    let outbox = mail_store::list_outbox_for_record(&mut tx, "invoice", draft_id)
        .await
        .unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].kind, EmailKind::InvoicePosted);
    assert_eq!(outbox[0].status, OutboxStatus::Sent);
    assert_eq!(outbox[0].recipients, recorded.to);
    assert_eq!(outbox[0].subject, recorded.subject);
    assert_eq!(outbox[0].error, None);
    assert!(outbox[0].provider_message_id.is_some());
    tx.rollback().await.unwrap();

    let mut other_tx = app.store.begin(other_c).await.unwrap();
    let other_outbox = mail_store::list_outbox(&mut other_tx, 50).await.unwrap();
    assert!(other_outbox.is_empty(), "forced RLS must isolate email_outbox");
    other_tx.rollback().await.unwrap();

    // Event log has `invoice_email_sent`.
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let sent_event = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "invoice_email_sent")
        .expect("invoice_email_sent event must exist");
    assert_eq!(sent_event["entity_id"], draft_id.to_string());
    assert_eq!(
        sent_event["payload"]["recipients"],
        json!(["billing@riverfront.example.test", "ap@riverfront.example.test"])
    );

    // Explicit `to` overrides contact email, and `attach_pdf: false` omits PDF attachment.
    let explicit = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "invoice.send",
            json!({
                "id": no_email_inv,
                "to": ["custom@client.example.test"],
                "attach_pdf": false
            }),
        )
        .await,
    );
    assert_eq!(explicit["recipients"], json!(["custom@client.example.test"]));
    assert_eq!(explicit["attach_pdf"], false);
    assert_eq!(mailer.count(), 2);
    assert!(mailer.sent()[1].attachments.is_empty());

    // Transport failure refuses command, preserves daily cap count (2), and records failed outbox row.
    app.set_now(app.now() + Duration::seconds(5));
    mailer.fail_next("simulated SES outage");
    let err = app.confirm(&owner, c, "invoice.send", json!({ "id": draft_id })).await;
    assert_eq!(code(err), "email_delivery_failed");

    let mut tx = app.store.begin(c).await.unwrap();
    assert_eq!(
        mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
            .await
            .unwrap(),
        2
    );
    let rows = mail_store::list_outbox_for_record(&mut tx, "invoice", draft_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].status, OutboxStatus::Failed);
    assert!(rows[0].error.as_deref().unwrap().contains("simulated SES outage"));
    tx.rollback().await.unwrap();

    // Voided invoice cannot be sent.
    TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": draft_id })).await);
    assert_eq!(
        code(app.preview(&owner, c, "invoice.send", json!({ "id": draft_id })).await),
        "invoice_not_posted"
    );
}

#[tokio::test]
async fn shared_daily_email_cap_enforces_free_paid_limits_and_resets_next_day() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();
    app.state.entitlement = Arc::new(StaticPlanEntitlement { plan: Plan::Free });

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    app.open_books(&owner, other_c, "2025-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;
    setup_posting_accounts(&app, &owner, other_c).await;

    let customer = create_customer(
        &app,
        &owner,
        c,
        "Acme Customer",
        Some("acme@example.test"),
        &[],
        json!({}),
    )
    .await;
    let inv_id = create_sample_draft(&app, &owner, c, customer, None).await;
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    // Simulate 49 emails already sent today across other email kinds (reminders, statements, receipts).
    let today = app.now().date_naive();
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query(
        "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
         VALUES ($1, $2, 49, $3)",
    )
    .bind(c)
    .bind(today)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // 50th email succeeds on free plan.
    let fiftieth = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(fiftieth["daily_emails_sent"], 50);
    assert_eq!(fiftieth["daily_email_cap"], 50);

    // 51st email on free plan is refused.
    assert_eq!(
        code(app.preview(&owner, c, "invoice.send", json!({ "id": inv_id })).await),
        "daily_email_cap_reached"
    );

    // Another company's cap is completely unaffected.
    let other_customer = create_customer(
        &app,
        &owner,
        other_c,
        "Other Customer",
        Some("other@example.test"),
        &[],
        json!({}),
    )
    .await;
    let other_inv = create_sample_draft(&app, &owner, other_c, other_customer, None).await;
    TestApp::ok(
        app.confirm(&owner, other_c, "invoice.post", json!({ "id": other_inv }))
            .await,
    );
    let other_sent = TestApp::ok(
        app.confirm(&owner, other_c, "invoice.send", json!({ "id": other_inv }))
            .await,
    );
    assert_eq!(other_sent["daily_emails_sent"], 1);

    // Upgrading the company to the suite bundle (paid) plan raises the cap from 50 -> 500.
    app.set_now(app.now() + Duration::seconds(5));
    app.state.entitlement = Arc::new(StaticPlanEntitlement { plan: Plan::Bundle });
    let paid_51 = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(paid_51["daily_emails_sent"], 51);
    assert_eq!(paid_51["daily_email_cap"], 500);

    // Push counter to 500 -> 501st on paid plan is refused.
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE email_daily_counts SET sent_count = 500 WHERE company_id = $1 AND sent_date = $2")
        .bind(c)
        .bind(today)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        code(app.preview(&owner, c, "invoice.send", json!({ "id": inv_id })).await),
        "daily_email_cap_reached"
    );

    // Moving the clock to the next UTC day resets the daily counter.
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 16, 8, 0, 0).unwrap());
    let next_day = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(next_day["daily_emails_sent"], 1);
    assert_eq!(next_day["daily_email_cap"], 500);
}

#[tokio::test]
async fn auto_send_on_post_sends_and_surfaces_daily_cap_no_recipients_and_failures() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;

    // Setting defaults to false.
    let initial_settings = TestApp::ok(app.run(&owner, c, "settings.get", empty()).await);
    assert_eq!(initial_settings["settings"]["auto_send_on_post"], false);

    // Enable auto_send_on_post.
    let updated_settings = TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "auto_send_on_post": true }))
            .await,
    );
    assert_eq!(updated_settings["settings"]["auto_send_on_post"], true);

    let customer = create_customer(
        &app,
        &owner,
        c,
        "Summit Electric",
        Some("ap@summit.example.test"),
        &[],
        json!({}),
    )
    .await;
    let inv1 = create_sample_draft(&app, &owner, c, customer, None).await;

    // Previewing `invoice.post` with `auto_send_on_post: true` must NOT send an email.
    let prev = TestApp::ok(app.preview(&owner, c, "invoice.post", json!({ "id": inv1 })).await);
    assert_eq!(prev["auto_send"]["attempted"], true);
    assert_eq!(prev["auto_send"]["sent"], false);
    assert_eq!(mailer.count(), 0);

    // Confirming `invoice.post` posts AND auto-sends.
    let posted1 = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv1 })).await);
    assert_eq!(posted1["invoice"]["status"], "posted");
    assert!(posted1["invoice"]["last_sent_at"].as_str().is_some());
    assert_eq!(posted1["invoice"]["last_send_status"], "sent");
    assert_eq!(posted1["auto_send"]["sent"], true);
    assert_eq!(mailer.count(), 1);

    // Contact with no email -> posting succeeds and records `no_recipients`.
    let no_email_customer = create_customer(&app, &owner, c, "Cash Walk-in", None, &[], json!({})).await;
    let inv2 = create_sample_draft(&app, &owner, c, no_email_customer, None).await;
    let posted2 = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv2 })).await);
    assert_eq!(posted2["invoice"]["status"], "posted");
    assert_eq!(posted2["invoice"]["last_sent_at"], Value::Null);
    assert_eq!(posted2["invoice"]["last_send_status"], "no_recipients");
    assert_eq!(posted2["auto_send"]["status"], "no_recipients");
    assert_eq!(mailer.count(), 1);

    // Transport failure during auto-send -> posting STILL succeeds, records `failed`, refunds cap.
    let inv3 = create_sample_draft(&app, &owner, c, customer, None).await;
    mailer.fail_next("transient mail error");
    let posted3 = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv3 })).await);
    assert_eq!(posted3["invoice"]["status"], "posted");
    assert_eq!(posted3["invoice"]["last_sent_at"], Value::Null);
    assert_eq!(posted3["invoice"]["last_send_status"], "failed");
    assert!(
        posted3["invoice"]["last_send_error"]
            .as_str()
            .unwrap()
            .contains("transient mail error")
    );
    assert_eq!(mailer.count(), 1);

    // Daily cap was refunded so count is still 1.
    let mut tx = app.store.begin(c).await.unwrap();
    assert_eq!(
        mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
            .await
            .unwrap(),
        1
    );
    tx.rollback().await.unwrap();

    // Exhaust daily cap (50) -> auto-send records `daily_cap` directly on the invoice (not silent!).
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE email_daily_counts SET sent_count = 50 WHERE company_id = $1 AND sent_date = $2")
        .bind(c)
        .bind(app.now().date_naive())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let inv4 = create_sample_draft(&app, &owner, c, customer, None).await;
    let posted4 = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv4 })).await);
    assert_eq!(posted4["invoice"]["status"], "posted");
    assert_eq!(posted4["invoice"]["last_sent_at"], Value::Null);
    assert_eq!(posted4["invoice"]["last_send_status"], "daily_cap");
    assert_eq!(posted4["auto_send"]["status"], "daily_cap");
    assert_eq!(posted4["auto_send"]["reason"], "daily_cap");
    assert_eq!(mailer.count(), 1);

    // Persisted invoice clearly surfaces `last_send_status = "daily_cap"`.
    let fetched4 = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv4 })).await);
    assert_eq!(fetched4["invoice"]["last_send_status"], "daily_cap");
    assert!(fetched4["invoice"]["last_send_error"].as_str().unwrap().contains("50"));

    // Outbox also records the skipped delivery with error = "daily_cap".
    let mut tx = app.store.begin(c).await.unwrap();
    let outbox4 = mail_store::list_outbox_for_record(&mut tx, "invoice", inv4)
        .await
        .unwrap();
    assert_eq!(outbox4.len(), 1);
    assert_eq!(outbox4[0].status, OutboxStatus::SkippedDailyCap);
    assert_eq!(outbox4[0].error.as_deref(), Some("daily_cap"));
    tx.rollback().await.unwrap();

    // Event log records `invoice_email_skipped` with reason = "daily_cap".
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let skipped = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "invoice_email_skipped" && e["entity_id"] == inv4.to_string())
        .expect("invoice_email_skipped event must be logged");
    assert_eq!(skipped["payload"]["reason"], "daily_cap");
}
