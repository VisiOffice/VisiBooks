mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::mail::{
    DEFAULT_SES_CONFIGURATION_SET, EmailKind, HEADER_SES_CONFIGURATION_SET, HEADER_STATEMENT_SEND_EVENT_ID,
    OutboxStatus,
};
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;
use visibooks_server::mailer::RecordingMailer;
use visibooks_store::mail as mail_store;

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

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn parse_mcp_result(res: &Value) -> Value {
    assert_ne!(res["result"]["isError"], true, "unexpected MCP error: {res}");
    let text = res["result"]["content"][0]["text"].as_str().expect("MCP result text");
    serde_json::from_str(text).expect("MCP result JSON")
}

fn parse_mcp_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP error, got: {res}");
    let text = res["result"]["content"][0]["text"].as_str().expect("MCP error text");
    serde_json::from_str(text).expect("MCP error JSON")
}

struct BooksSetup {
    expense: Uuid,
    revenue: Uuid,
}

async fn setup_books(app: &TestApp, owner: &Actor, company: Uuid) -> BooksSetup {
    app.open_books(owner, company, "2024-01-01").await;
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
    let ap = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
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
    let expense = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company,
                "account.create",
                json!({ "name": "Office Supplies", "account_type": "expense", "sub_type": "other_expense" }),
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
    BooksSetup { expense, revenue }
}

async fn create_contact(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    name: &str,
    contact_type: &str,
    email: Option<&str>,
    email_recipients: &[&str],
) -> Uuid {
    let mut payload = json!({
        "name": name,
        "contact_type": contact_type,
    });
    if let Some(e) = email {
        payload["email"] = json!(e);
    }
    if !email_recipients.is_empty() {
        payload["email_recipients"] = json!(email_recipients);
    }
    id_of(
        &TestApp::ok(app.run(owner, company, "contact.create", payload).await),
        "contact",
    )
}

async fn post_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> (Uuid, String) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{ "description": "Consulting services", "quantity": "1", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    let id = id_of(&created, "invoice");
    let posted = TestApp::ok(app.confirm(owner, company, "invoice.post", json!({ "id": id })).await);
    let number = posted["invoice"]["invoice_number"]
        .as_str()
        .expect("posted invoice number")
        .to_owned();
    (id, number)
}

async fn post_credit_note(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    revenue_account_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "credit_note.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "lines": [{
                    "description": "Service adjustment",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                    "revenue_account_id": revenue_account_id,
                }],
            }),
        )
        .await,
    );
    let id = id_of(&created, "credit_note");
    TestApp::ok(
        app.confirm(owner, company, "credit_note.post", json!({ "id": id }))
            .await,
    );
    id
}

#[allow(clippy::too_many_arguments)]
async fn post_bill(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact_id: Uuid,
    expense_account_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "bill.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": due_date,
                "lines": [{
                    "description": "Materials",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                    "account_id": expense_account_id,
                }],
            }),
        )
        .await,
    );
    let id = id_of(&created, "bill");
    TestApp::ok(app.confirm(owner, company, "bill.post", json!({ "id": id })).await);
    id
}

/// Ports `spec/services/books/reports/contact_statement_spec.rb` (AR section)
/// plus the rebuild requirement that lines come from payment applications with
/// unapplied remainders shown on their own `unapplied_payment` lines.
#[tokio::test]
async fn ar_statement_opening_applications_unapplied_and_closing() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_books(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Harbor Works", "customer", Some("ap@harbor.test"), &[]).await;

    // Pre-range invoice ($1,000, issued Jan 10, due Feb 10)
    let (_inv1, inv1_num) = post_invoice(&app, &owner, c, customer, 100_000, "2026-01-10", "2026-02-10").await;
    // Pre-range unapplied payment ($400, received Jan 15)
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-01-15",
                "amount_cents": 40_000,
                "payment_reference": "PRE-400",
            }),
        )
        .await,
    );

    // In-range invoice ($500, issued Feb 5, due Mar 5)
    let (inv2, inv2_num) = post_invoice(&app, &owner, c, customer, 50_000, "2026-02-05", "2026-03-05").await;
    // In-range payment ($300, received Feb 10): $200 applied to inv2, $100 unapplied
    let pmt2_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.record",
            json!({
                "contact_id": customer,
                "received_at": "2026-02-10",
                "amount_cents": 30_000,
                "payment_reference": "CHK-300",
            }),
        )
        .await,
    );
    let pmt2_id = id_of(&pmt2_res, "payment");
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "payment_id": pmt2_id,
                "applied_on": "2026-02-10",
                "applications": [{ "invoice_id": inv2, "amount_cents": 20_000 }],
            }),
        )
        .await,
    );

    let report = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({
                "contact_id": customer,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "currency": "USD",
            }),
        )
        .await,
    );

    assert_eq!(report["contact"]["id"], customer.to_string());
    assert_eq!(report["contact"]["contact_type"], "customer");
    assert!(report["ap"].is_null());

    let ar = &report["ar"];
    assert_eq!(ar["opening_balance_cents"], 60_000); // 1000 - 400
    let lines = ar["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);

    // 1. In-range invoice (+500 -> 1100)
    assert_eq!(lines[0]["type"], "invoice");
    assert_eq!(lines[0]["amount_cents"], 50_000);
    assert_eq!(lines[0]["effect"], "increase");
    assert_eq!(lines[0]["running_balance_cents"], 110_000);

    // 2. Payment application (-200 -> 900)
    assert_eq!(lines[1]["type"], "payment");
    assert_eq!(lines[1]["amount_cents"], 20_000);
    assert_eq!(lines[1]["effect"], "decrease");
    assert_eq!(lines[1]["running_balance_cents"], 90_000);

    // 3. Unapplied remainder of CHK-300 (-100 -> 800)
    assert_eq!(lines[2]["type"], "unapplied_payment");
    assert_eq!(lines[2]["amount_cents"], 10_000);
    assert_eq!(lines[2]["effect"], "decrease");
    assert_eq!(lines[2]["running_balance_cents"], 80_000);

    // One number everywhere: closing_balance == balance_due == aging.net_balance
    assert_eq!(ar["closing_balance_cents"], 80_000);
    assert_eq!(ar["balance_due_cents"], 80_000);
    assert_eq!(report["balance_due_cents"], 80_000);
    assert_eq!(report["total_balance_due_cents"], 80_000);

    let aging = &ar["aging"];
    assert_eq!(aging["as_of"], "2026-02-28");
    assert_eq!(aging["basis"], "due_date");
    assert_eq!(aging["buckets"]["current"], 30_000); // 500 - 200 applied
    assert_eq!(aging["buckets"]["1-30"], 100_000); // 1000 due Feb 10
    assert_eq!(aging["gross_balance_due_cents"], 130_000);
    assert_eq!(aging["unapplied_payments_cents"], 50_000); // 400 + 100
    assert_eq!(aging["net_balance_cents"], 80_000);
    assert_eq!(aging["overdue_cents"], 100_000);

    let open_nums: Vec<&str> = aging["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["number"].as_str().unwrap())
        .collect();
    assert_eq!(open_nums, vec![inv1_num.as_str(), inv2_num.as_str()]);
}

/// Ports `contact_statement_spec.rb`: excludes drafts, void invoices, and void
/// payments; rolls pre-range activity into opening balance; handles unapplied
/// and applied credit notes without double-counting.
#[tokio::test]
async fn ar_statement_excludes_voids_handles_credit_notes_and_rolls_pre_range() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let setup = setup_books(&app, &owner, c).await;

    // 1. Excludes drafts, void invoices, and void payments.
    let c1 = create_contact(&app, &owner, c, "Void Check Customer", "customer", None, &[]).await;
    // Draft invoice (must not appear)
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": c1,
                "issue_date": "2026-02-02",
                "due_date": "2026-03-02",
                "lines": [{ "description": "Draft", "quantity": "1", "unit_price_cents": 77_700 }],
            }),
        )
        .await,
    );
    // Void invoice (must not appear)
    let (void_inv, _) = post_invoice(&app, &owner, c, c1, 99_900, "2026-02-05", "2026-03-05").await;
    TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": void_inv })).await);
    // Void payment (must not appear)
    let void_pmt = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "payment.record",
                json!({
                    "contact_id": c1,
                    "received_at": "2026-02-10",
                    "amount_cents": 99_900,
                }),
            )
            .await,
        ),
        "payment",
    );
    TestApp::ok(app.confirm(&owner, c, "payment.void", json!({ "id": void_pmt })).await);

    let r1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": c1, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert!(r1["ar"]["lines"].as_array().unwrap().is_empty());
    assert_eq!(r1["ar"]["opening_balance_cents"], 0);
    assert_eq!(r1["ar"]["closing_balance_cents"], 0);

    // 2. Unapplied credit note decreases closing balance and appears as unapplied in aging.
    let c2 = create_contact(&app, &owner, c, "Credit Customer", "customer", None, &[]).await;
    let (_inv2, _) = post_invoice(&app, &owner, c, c2, 100_000, "2026-02-01", "2026-03-01").await;
    let _cn2 = post_credit_note(&app, &owner, c, c2, setup.revenue, 15_000, "2026-02-10").await;

    let r2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": c2, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(r2["ar"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(r2["ar"]["lines"][1]["type"], "credit_note");
    assert_eq!(r2["ar"]["lines"][1]["effect"], "decrease");
    assert_eq!(r2["ar"]["closing_balance_cents"], 85_000);
    assert_eq!(r2["ar"]["aging"]["gross_balance_due_cents"], 100_000);
    assert_eq!(r2["ar"]["aging"]["unapplied_credit_notes_cents"], 15_000);
    assert_eq!(r2["ar"]["aging"]["net_balance_cents"], 85_000);
    assert_eq!(r2["balance_due_cents"], 85_000);

    // 3. Applied credit note is NOT double-counted in aging.
    let c3 = create_contact(&app, &owner, c, "Applied Credit Customer", "customer", None, &[]).await;
    let (inv3, _) = post_invoice(&app, &owner, c, c3, 100_000, "2026-02-01", "2026-03-01").await;
    let cn3 = post_credit_note(&app, &owner, c, c3, setup.revenue, 20_000, "2026-02-10").await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "credit_note.apply",
            json!({
                "id": cn3,
                "applied_on": "2026-02-10",
                "applications": [{ "invoice_id": inv3, "amount_cents": 15_000 }],
            }),
        )
        .await,
    );

    let r3 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": c3, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(r3["ar"]["closing_balance_cents"], 80_000); // 1000 - 200
    assert_eq!(r3["ar"]["aging"]["gross_balance_due_cents"], 85_000); // 1000 - 150 applied
    assert_eq!(r3["ar"]["aging"]["unapplied_credit_notes_cents"], 5_000); // 200 - 150 unapplied
    assert_eq!(r3["ar"]["aging"]["net_balance_cents"], 80_000);
    assert_eq!(r3["balance_due_cents"], 80_000);

    // 4. Pre-range invoices roll into opening balance.
    let c4 = create_contact(&app, &owner, c, "Pre-Range Customer", "customer", None, &[]).await;
    post_invoice(&app, &owner, c, c4, 70_000, "2026-01-05", "2026-02-05").await;
    post_invoice(&app, &owner, c, c4, 30_000, "2026-01-20", "2026-02-20").await;
    let r4 = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": c4, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(r4["ar"]["opening_balance_cents"], 100_000);
    assert!(r4["ar"]["lines"].as_array().unwrap().is_empty());
    assert_eq!(r4["ar"]["closing_balance_cents"], 100_000);
}

/// Verifies the critical rebuild fix: a back-dated statement ages balances AS OF
/// `to`, NOT today's balances, so a payment applied after `to` does not erase
/// the historical open balance or aging buckets.
#[tokio::test]
async fn backdated_statement_aging_differs_from_today() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_books(&app, &owner, c).await;

    let customer = create_contact(
        &app,
        &owner,
        c,
        "Backdate Client",
        "customer",
        Some("ap@backdate.test"),
        &[],
    )
    .await;
    let (inv_id, _) = post_invoice(&app, &owner, c, customer, 100_000, "2026-01-05", "2026-01-20").await;

    // Paid in full on March 10!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "payment.apply",
            json!({
                "contact_id": customer,
                "received_at": "2026-03-10",
                "applied_on": "2026-03-10",
                "applications": [{ "invoice_id": inv_id, "amount_cents": 100_000 }],
            }),
        )
        .await,
    );

    // Back-dated statement as of Feb 28: March 10 payment has not occurred yet.
    let feb = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({
                "contact_id": customer,
                "to": "2026-02-28",
            }),
        )
        .await,
    );
    assert_eq!(feb["from"], "2026-01-05"); // default `from` picks oldest open invoice as of Feb 28!
    assert_eq!(feb["balance_due_cents"], 100_000);
    assert_eq!(feb["overdue_cents"], 100_000);
    // 39 days past due (Jan 20 -> Feb 28) -> 31-60 bucket.
    assert_eq!(feb["ar"]["aging"]["buckets"]["31-60"], 100_000);
    assert_eq!(feb["ar"]["aging"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(feb["ar"]["aging"]["items"][0]["days_past_due"], 39);

    // Today's statement as of March 20: paid in full -> $0 open, $0 overdue.
    let today = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({
                "contact_id": customer,
                "from": "2026-01-01",
                "to": "2026-03-20",
            }),
        )
        .await,
    );
    assert_eq!(today["balance_due_cents"], 0);
    assert_eq!(today["overdue_cents"], 0);
    assert_eq!(today["ar"]["aging"]["gross_balance_due_cents"], 0);
    assert!(today["ar"]["aging"]["items"].as_array().unwrap().is_empty());
}

/// Ports `contact_statement_spec.rb` (vendor and `both` contact types) plus the
/// rebuild rule that AP is ONLY included when `include_ap: true` and NEVER on
/// statements sent to a customer.
#[tokio::test]
async fn ap_section_only_when_explicitly_requested_and_never_emailed() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap());
    let mailer = Arc::new(RecordingMailer::default());
    let mut app = app;
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let setup = setup_books(&app, &owner, c).await;

    // 1. Vendor contact with pre-range bill, in-range bill, and partially applied vendor payment.
    let vendor = create_contact(&app, &owner, c, "Timber Supply", "vendor", Some("ar@timber.test"), &[]).await;
    post_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        80_000,
        "2026-01-10",
        "2026-02-10",
    )
    .await;
    let bill2 = post_bill(
        &app,
        &owner,
        c,
        vendor,
        setup.expense,
        30_000,
        "2026-02-05",
        "2026-03-05",
    )
    .await;
    let vp_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "vendor_payment.record",
                json!({
                    "contact_id": vendor,
                    "paid_at": "2026-02-15",
                    "amount_cents": 50_000,
                    "payment_reference": "VP-500",
                }),
            )
            .await,
        ),
        "vendor_payment",
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "applied_on": "2026-02-15",
                "applications": [{ "bill_id": bill2, "amount_cents": 30_000 }],
            }),
        )
        .await,
    );

    // Default (`include_ap` omitted) -> AP not included.
    let vendor_default = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": vendor, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert!(vendor_default["ar"].is_null());
    assert!(vendor_default["ap"].is_null());

    // Explicit `include_ap: true` -> AP section present.
    let vendor_ap = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({
                "contact_id": vendor,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "include_ap": true,
            }),
        )
        .await,
    );
    assert!(vendor_ap["ar"].is_null());
    let ap = &vendor_ap["ap"];
    assert_eq!(ap["opening_balance_cents"], 80_000);
    let ap_lines = ap["lines"].as_array().unwrap();
    assert_eq!(ap_lines.len(), 3);
    assert_eq!(ap_lines[0]["type"], "bill");
    assert_eq!(ap_lines[0]["running_balance_cents"], 110_000);
    assert_eq!(ap_lines[1]["type"], "vendor_payment");
    assert_eq!(ap_lines[1]["amount_cents"], 30_000);
    assert_eq!(ap_lines[1]["running_balance_cents"], 80_000);
    assert_eq!(ap_lines[2]["type"], "unapplied_vendor_payment");
    assert_eq!(ap_lines[2]["amount_cents"], 20_000);
    assert_eq!(ap_lines[2]["running_balance_cents"], 60_000);
    assert_eq!(ap["closing_balance_cents"], 60_000);
    assert_eq!(ap["aging"]["buckets"]["1-30"], 80_000);
    assert_eq!(ap["aging"]["unapplied_payments_cents"], 20_000);
    assert_eq!(ap["aging"]["net_balance_cents"], 60_000);

    // 2. `both` contact with both AR invoice ($200) and AP bill ($300).
    let dual = create_contact(
        &app,
        &owner,
        c,
        "Dual Partner LLC",
        "both",
        Some("billing@dual.test"),
        &[],
    )
    .await;
    post_invoice(&app, &owner, c, dual, 20_000, "2026-02-01", "2026-03-01").await;
    post_bill(&app, &owner, c, dual, setup.expense, 30_000, "2026-02-05", "2026-03-05").await;

    // Default omits AP!
    let dual_default = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({ "contact_id": dual, "from": "2026-02-01", "to": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(dual_default["ar"]["closing_balance_cents"], 20_000);
    assert!(dual_default["ap"].is_null());

    // Explicit `include_ap: true` includes both.
    let dual_both = TestApp::ok(
        app.run(
            &owner,
            c,
            "report.contact_statement",
            json!({
                "contact_id": dual,
                "from": "2026-02-01",
                "to": "2026-02-28",
                "include_ap": true,
            }),
        )
        .await,
    );
    assert_eq!(dual_both["ar"]["closing_balance_cents"], 20_000);
    assert_eq!(dual_both["ap"]["closing_balance_cents"], 30_000);

    // Sending a statement to a `both` contact NEVER includes Accounts Payable in its PDF!
    TestApp::ok(
        app.run(
            &owner,
            c,
            "contact_statement.send",
            json!({ "contact_id": dual, "from": "2026-02-01", "as_of": "2026-02-28" }),
        )
        .await,
    );
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    let pdf_text = extract_pdf_text(&sent[0].attachments[0].content);
    assert!(pdf_text.contains("Accounts Receivable"), "{pdf_text}");
    assert!(!pdf_text.contains("Accounts Payable"), "{pdf_text}");
}

/// Verifies `contact_statement.pdf` downloads through the same signed blob URL
/// pattern as `invoice.pdf`, renders expected content, and respects preview.
#[tokio::test]
async fn contact_statement_pdf_signed_download_and_preview() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap());
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_books(&app, &owner, c).await;

    let customer = create_contact(&app, &owner, c, "Rose Day LA", "customer", Some("ap@roseday.test"), &[]).await;
    let (_, inv_num) = post_invoice(&app, &owner, c, customer, 20_258, "2026-02-01", "2026-02-15").await;

    // Preview skips blob write and omits download_url.
    let preview = TestApp::ok(
        app.preview(&owner, c, "contact_statement.pdf", json!({ "contact_id": customer }))
            .await,
    );
    assert_eq!(preview["filename"], "statement-rose-day-la-2026-02-01-2026-02-28.pdf");
    assert!(preview["download_url"].is_null());

    // Live call returns signed download URL.
    let pdf_res = TestApp::ok(
        app.run(&owner, c, "contact_statement.pdf", json!({ "contact_id": customer }))
            .await,
    );
    let url = pdf_res["download_url"].as_str().expect("download_url");
    let (status, headers, body) = get_http(&app, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/pdf");

    let text = extract_pdf_text(&body);
    assert!(text.contains("STATEMENT OF ACCOUNT"), "{text}");
    assert!(text.contains("Rose Day LA"), "{text}");
    assert!(text.contains(&inv_num), "{text}");
    assert!(text.contains("$202.58"), "{text}");
}

/// Ports `spec/requests/api/v1/books/agent_contact_statement_spec.rb`:
/// - `get_contact_statement` defaults `from` to oldest open invoice
/// - `contact_ids` returns per-contact statements + combined totals
/// - `contact_statement_pdf` renders PDF for one contact
/// - refuses a contact from another company (cross-tenant isolation)
/// - `send_contact_statement` dry-runs by default (no email, no outbox, no cap used)
/// - `send_contact_statement` with `dry_run: false` sends PDF email with merge tags,
///   leaves unknown tags intact, writes `email_outbox` + `contact_statement_email_sent`
///   event with `source = "agent"`, and counts against daily cap
/// - refuses read-only / non-post agent keys.
#[tokio::test]
async fn mcp_agent_contact_statement_and_send_matches_rails_spec() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap());
    let mailer = Arc::new(RecordingMailer::default());
    let mut app = app;
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_books(&app, &owner, c).await;

    // Another company's contact (must never be readable across tenant boundary).
    let other_company = app.company(&owner).await;
    let outsider = create_contact(&app, &owner, other_company, "Elsewhere", "customer", None, &[]).await;

    let customer = create_contact(&app, &owner, c, "Rose Day LA", "customer", Some("ap@roseday.test"), &[]).await;
    let sibling = create_contact(
        &app,
        &owner,
        c,
        "Holiday Road Los Angeles, LLC",
        "customer",
        Some("ap@holiday.test"),
        &[],
    )
    .await;

    let (_agent, key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let (_ro_agent, ro_key) = app.agent(c, &owner, &[Permission::Read]).await;
    let (_prep_agent, prep_key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 1. tools/list advertises both Rails verbs, with send_contact_statement dry_run default true.
    let tools_resp = mcp(
        &app,
        &key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_contact_statement"));
    let send_tool = tools
        .iter()
        .find(|t| t["name"] == "send_contact_statement")
        .expect("send_contact_statement in tools/list");
    assert_eq!(send_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    assert!(tools.iter().any(|t| t["name"] == "contact_statement_pdf"));

    // 2. Oldest open invoice default `from` lists every open invoice (2024 + 2026).
    post_invoice(&app, &owner, c, customer, 20_258, "2024-11-30", "2024-12-30").await;
    post_invoice(&app, &owner, c, customer, 20_258, "2026-09-04", "2026-10-04").await;

    let res = parse_mcp_result(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "get_contact_statement",
                    "arguments": {
                        "entity": "ignored-legacy",
                        "contact_id": customer,
                        "to": "2026-10-14",
                    }
                }
            }),
        )
        .await,
    );
    let st = &res["statements"][0];
    assert_eq!(st["from"], "2024-11-30");
    assert_eq!(st["ar"]["opening_balance_cents"], 0);
    assert_eq!(st["balance_due_cents"], 40_516);
    assert_eq!(st["overdue_cents"], 40_516);
    assert_eq!(st["ar"]["aging"]["items"].as_array().unwrap().len(), 2);
    let line_types: Vec<&str> = st["ar"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["type"].as_str().unwrap())
        .collect();
    assert_eq!(line_types, vec!["invoice", "invoice"]);

    // 3. Multiple contact_ids (comma-separated string & array) return combined totals.
    post_invoice(&app, &owner, c, sibling, 206_700, "2026-09-16", "2026-10-16").await;
    let combined = parse_mcp_result(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "get_contact_statement",
                    "arguments": {
                        "contact_ids": format!("{customer},{sibling}"),
                        "to": "2026-10-14",
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(combined["count"], 2);
    assert_eq!(combined["total_balance_due_cents"], 40_516 + 206_700);
    assert_eq!(combined["total_overdue_cents"], 40_516);

    // 4. PDF download via MCP `contact_statement_pdf`.
    let pdf_mcp = parse_mcp_result(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "contact_statement_pdf",
                    "arguments": { "contact_id": customer }
                }
            }),
        )
        .await,
    );
    let (pdf_status, _, pdf_body) = get_http(&app, pdf_mcp["download_url"].as_str().unwrap()).await;
    assert_eq!(pdf_status, StatusCode::OK);
    assert!(pdf_body.starts_with(b"%PDF-"));

    // 5. Cross-company contact is refused as not_found.
    let err_outsider = parse_mcp_error(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "get_contact_statement",
                    "arguments": { "contact_id": outsider }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_outsider["code"], "not_found");

    // 6. `send_contact_statement` dry-runs by default and sends nothing.
    let dry = parse_mcp_result(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "send_contact_statement",
                    "arguments": { "contact_id": customer }
                }
            }),
        )
        .await,
    );
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["sent"], false);
    assert_eq!(dry["recipients"], json!(["ap@roseday.test"]));
    assert_eq!(dry["balance_due_cents"], 40_516);
    assert_eq!(dry["overdue_cents"], 40_516);
    assert_eq!(mailer.count(), 0);

    // Verify 0 outbox rows and 0 daily count after dry run.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        assert!(mail_store::list_outbox(&mut tx, 20).await.unwrap().is_empty());
        assert_eq!(
            mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
                .await
                .unwrap(),
            0
        );
        tx.rollback().await.unwrap();
    }

    // 7. `send_contact_statement` with `dry_run: false`, merge tags, unknown tag, custom recipients + cc.
    let sent_res = parse_mcp_result(
        &mcp(
            &app,
            &key,
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "send_contact_statement",
                    "arguments": {
                        "contact_id": customer,
                        "dry_run": false,
                        "recipients": ["billing@roseday.test"],
                        "cc": ["ar@northwind.test"],
                        "subject": "Statement from {{ company_name }} for {{ contact_name }} ({{ unknown_tag }})",
                        "message": "Hi {{ customer_name }}, date {{ statement_date }} ({{ from_date }} to {{ to_date }}, {{ currency }}): total {{ total_due }}, overdue {{ overdue_amount }}, keep {{ OTHER_UNKNOWN }}.",
                    }
                }
            }),
        )
        .await,
    );
    assert_eq!(sent_res["dry_run"], false);
    assert_eq!(sent_res["sent"], true);
    assert_eq!(sent_res["recipients"], json!(["billing@roseday.test"]));
    assert_eq!(sent_res["cc"], json!(["ar@northwind.test"]));
    assert_eq!(sent_res["daily_emails_sent"], 1);
    let event_id = sent_res["event_id"].as_i64().expect("event_id");

    // Inspect delivered email.
    let delivered = mailer.sent();
    assert_eq!(delivered.len(), 1);
    let msg = &delivered[0];
    assert_eq!(msg.kind, EmailKind::ContactStatement);
    assert_eq!(msg.to, vec!["billing@roseday.test"]);
    assert_eq!(msg.cc, vec!["ar@northwind.test"]);
    assert_eq!(
        msg.subject,
        "Statement from Test Company for Rose Day LA ({{ unknown_tag }})"
    );
    assert!(msg.text_body.contains(
        "Hi Rose Day LA, date 2026-10-14 (2024-11-30 to 2026-10-14, USD): total $405.16, overdue $405.16, keep {{ OTHER_UNKNOWN }}."
    ));
    assert_eq!(msg.attachments.len(), 1);
    assert_eq!(msg.attachments[0].content_type, "application/pdf");
    assert_eq!(
        msg.headers.get(HEADER_STATEMENT_SEND_EVENT_ID).map(String::as_str),
        Some(event_id.to_string().as_str())
    );
    assert_eq!(
        msg.headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
        Some(DEFAULT_SES_CONFIGURATION_SET)
    );

    // Inspect outbox row, daily cap counter, and event record.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let outbox = mail_store::list_outbox_for_record(&mut tx, "contact", customer)
            .await
            .unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].kind, EmailKind::ContactStatement);
        assert_eq!(outbox[0].status, OutboxStatus::Sent);
        assert_eq!(outbox[0].recipients, vec!["billing@roseday.test"]);
        assert_eq!(
            mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
                .await
                .unwrap(),
            1
        );

        let ev: (String, Value) = sqlx::query_as("SELECT kind, payload FROM events WHERE id = $1")
            .bind(event_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(ev.0, "contact_statement_email_sent");
        assert_eq!(ev.1["source"], "agent");
        assert_eq!(ev.1["recipients"], json!(["billing@roseday.test"]));
        assert_eq!(ev.1["cc"], json!(["ar@northwind.test"]));
        tx.rollback().await.unwrap();
    }

    // 8. Read-scoped and prepare-only keys are refused on `send_contact_statement`.
    let err_ro = parse_mcp_error(
        &mcp(
            &app,
            &ro_key,
            json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "send_contact_statement",
                    "arguments": { "contact_id": customer, "dry_run": false }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_ro["code"], "mutation_not_authorized");

    let err_prep = parse_mcp_error(
        &mcp(
            &app,
            &prep_key,
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "send_contact_statement",
                    "arguments": { "contact_id": customer, "dry_run": false }
                }
            }),
        )
        .await,
    );
    assert_eq!(err_prep["code"], "mutation_not_authorized");
}

/// Tests `contact_statement.bulk_send` (skipping no-email, archived, non-customer,
/// missing contacts, and stopping at the daily cap) plus transport failure audit
/// and cap exhaustion on `contact_statement.send`.
#[tokio::test]
async fn bulk_send_skips_ineligible_stops_at_daily_cap_and_audits_failures() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());
    let mailer = Arc::new(RecordingMailer::default());
    let mut app = app;
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let _setup = setup_books(&app, &owner, c).await;

    // Contacts for bulk send:
    let cust_a = create_contact(
        &app,
        &owner,
        c,
        "Alpha Customer",
        "customer",
        Some("alpha@example.test"),
        &["ap-alpha@example.test"],
    )
    .await;
    let cust_b = create_contact(&app, &owner, c, "Beta Customer", "both", Some("beta@example.test"), &[]).await;
    let cust_c = create_contact(
        &app,
        &owner,
        c,
        "Gamma Customer",
        "customer",
        Some("gamma@example.test"),
        &[],
    )
    .await;
    let no_email = create_contact(&app, &owner, c, "No Email Co", "customer", None, &[]).await;
    let archived = create_contact(
        &app,
        &owner,
        c,
        "Archived Co",
        "customer",
        Some("arch@example.test"),
        &[],
    )
    .await;
    TestApp::ok(app.run(&owner, c, "contact.archive", json!({ "id": archived })).await);
    let vendor = create_contact(&app, &owner, c, "Vendor Only", "vendor", Some("v@example.test"), &[]).await;
    let missing = Uuid::now_v7();

    // 1. Single send refuses no_recipients and non-customer.
    assert_eq!(
        code(
            app.run(&owner, c, "contact_statement.send", json!({ "contact_id": no_email }))
                .await
        ),
        "no_recipients"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "contact_statement.send", json!({ "contact_id": vendor }))
                .await
        ),
        "contact_not_customer"
    );

    // 2. Transport failure on single send writes Failed outbox row and does NOT consume daily cap.
    mailer.fail_next("simulated smtp outage");
    assert_eq!(
        code(
            app.run(&owner, c, "contact_statement.send", json!({ "contact_id": cust_a }))
                .await
        ),
        "email_delivery_failed"
    );
    {
        let mut tx = app.store.begin(c).await.unwrap();
        assert_eq!(
            mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
                .await
                .unwrap(),
            0
        );
        let outbox = mail_store::list_outbox_for_record(&mut tx, "contact", cust_a)
            .await
            .unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].status, OutboxStatus::Failed);
        tx.rollback().await.unwrap();
    }

    // 3. bulk_send requires confirmation & is person_only.
    let (agent, _key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    assert_eq!(
        code(
            app.run(
                &agent,
                c,
                "contact_statement.bulk_send",
                json!({ "contact_ids": [cust_a] }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "contact_statement.bulk_send",
                json!({ "contact_ids": [cust_a] }),
            )
            .await
        ),
        "needs_confirmation"
    );

    // 4. Pre-seed daily count to 48 / 50 (free plan cap) so only 2 of the 3 eligible
    //    contacts can send and the 3rd stops at the cap.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        sqlx::query(
            "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
             VALUES ($1, $2, 48, $3)",
        )
        .bind(c)
        .bind(app.now().date_naive())
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let bulk_res = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "contact_statement.bulk_send",
            json!({
                "contact_ids": [cust_a, no_email, archived, vendor, missing, cust_b, cust_c],
                "cc": ["finance@company.test"],
            }),
        )
        .await,
    );

    assert_eq!(bulk_res["sent_count"], 2);
    assert_eq!(bulk_res["skipped_count"], 5);
    assert_eq!(bulk_res["daily_emails_sent"], 50);
    assert_eq!(bulk_res["daily_email_cap"], 50);

    let sent = bulk_res["sent"].as_array().unwrap();
    assert_eq!(sent[0]["contact_id"], cust_a.to_string());
    assert_eq!(
        sent[0]["recipients"],
        json!(["alpha@example.test", "ap-alpha@example.test"])
    );
    assert_eq!(sent[1]["contact_id"], cust_b.to_string());
    assert_eq!(sent[1]["recipients"], json!(["beta@example.test"]));

    let skipped = bulk_res["skipped"].as_array().unwrap();
    let skipped_codes: Vec<(&str, &str)> = skipped
        .iter()
        .map(|s| (s["contact_id"].as_str().unwrap(), s["code"].as_str().unwrap()))
        .collect();
    assert_eq!(
        skipped_codes,
        vec![
            (no_email.to_string().as_str(), "no_recipients"),
            (archived.to_string().as_str(), "contact_archived"),
            (vendor.to_string().as_str(), "contact_not_customer"),
            (missing.to_string().as_str(), "contact_not_found"),
            (cust_c.to_string().as_str(), "daily_email_cap_reached"),
        ]
    );

    assert_eq!(mailer.count(), 2);

    // 5. Now at 50/50 cap: both single send and bulk_send refuse with daily_email_cap_reached.
    assert_eq!(
        code(
            app.run(&owner, c, "contact_statement.send", json!({ "contact_id": cust_c }))
                .await
        ),
        "daily_email_cap_reached"
    );
    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "contact_statement.bulk_send",
                json!({ "contact_ids": [cust_c] }),
            )
            .await
        ),
        "daily_email_cap_reached"
    );
}
