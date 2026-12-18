mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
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
    revenue: Uuid,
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

    ArSetup { ar, revenue }
}

#[allow(clippy::too_many_arguments)]
async fn post_invoice(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    contact: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
    currency: Option<&str>,
) -> Uuid {
    let mut body = json!({
        "contact_id": contact,
        "issue_date": issue_date,
        "due_date": due_date,
        "lines": [{ "description": "Consulting", "unit_price_cents": amount_cents }],
    });
    if let Some(cur) = currency {
        body["currency"] = json!(cur);
    }
    let draft = TestApp::ok(app.run(owner, company, "invoice.create", body).await);
    let inv_id = id_of(&draft, "invoice");
    TestApp::ok(
        app.confirm(owner, company, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    inv_id
}

#[tokio::test]
async fn buckets_open_invoices_by_due_date_and_supports_issue_date_basis() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 11, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    setup_ar(&app, &owner, company).await;

    let alpha = create_contact(&app, &owner, company, "Alpha Studio").await;
    let beta = create_contact(&app, &owner, company, "Beta Goods").await;

    // Due 2026-03-01 -> 10 days past due on 2026-03-11 -> 1-30
    post_invoice(&app, &owner, company, alpha, 100_000, "2026-01-15", "2026-03-01", None).await;
    // Due 2026-01-01 -> 69 days past due -> 61-90
    post_invoice(&app, &owner, company, alpha, 200_000, "2025-12-10", "2026-01-01", None).await;
    // Due 2026-04-01 -> not yet due -> current
    post_invoice(&app, &owner, company, beta, 50_000, "2026-03-01", "2026-04-01", None).await;
    // Due 2026-01-25 -> 45 days past due -> 31-60
    post_invoice(&app, &owner, company, beta, 30_000, "2025-12-25", "2026-01-25", None).await;
    // Due 2025-12-01 -> 100 days past due -> 91+
    post_invoice(&app, &owner, company, beta, 75_000, "2025-11-01", "2025-12-01", None).await;

    let res = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-03-11" }))
            .await,
    );

    assert_eq!(res["as_of"], "2026-03-11");
    assert_eq!(res["date_basis"], "due_date");
    assert_eq!(res["invoice_count"], 5);
    assert_eq!(res["issue_date_collapsed"], false);

    let usd = &res["currencies"][0];
    assert_eq!(usd["currency"], "USD");
    assert_eq!(usd["totals"]["buckets"]["current"], 50_000);
    assert_eq!(usd["totals"]["buckets"]["1-30"], 100_000);
    assert_eq!(usd["totals"]["buckets"]["31-60"], 30_000);
    assert_eq!(usd["totals"]["buckets"]["61-90"], 200_000);
    assert_eq!(usd["totals"]["buckets"]["91+"], 75_000);
    assert_eq!(usd["totals"]["gross_balance_due_cents"], 455_000);
    assert_eq!(usd["totals"]["net_balance_cents"], 455_000);
    assert_eq!(usd["invoices"].as_array().unwrap().len(), 5);

    // Customers ordered largest balance first: Alpha (300k) before Beta (155k).
    let customers = usd["customers"].as_array().unwrap();
    assert_eq!(customers.len(), 2);
    assert_eq!(customers[0]["contact_name"], "Alpha Studio");
    assert_eq!(customers[0]["gross_balance_due_cents"], 300_000);
    assert_eq!(customers[1]["contact_name"], "Beta Goods");
    assert_eq!(customers[1]["gross_balance_due_cents"], 155_000);

    // Control account ties to the cent.
    assert_eq!(res["control_tie_out"]["ties"], true);
    assert_eq!(res["control_tie_out"]["difference_cents"], 0);
    assert_eq!(res["control_tie_out"]["control_balance_cents"], 455_000);

    // Now request date_basis = issue_date:
    // - 2026-03-01 -> 10 days -> 1-30 (50k)
    // - 2026-01-15 -> 55 days -> 31-60 (100k)
    // - 2025-12-25 -> 76 days -> 61-90 (30k)
    // - 2025-12-10 -> 91 days -> 91+ (200k)
    // - 2025-11-01 -> 130 days -> 91+ (75k)
    let by_issue = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.ar_aging",
            json!({ "as_of": "2026-03-11", "date_basis": "issue_date" }),
        )
        .await,
    );
    assert_eq!(by_issue["date_basis"], "issue_date");
    let b = &by_issue["currencies"][0]["totals"]["buckets"];
    assert_eq!(b["current"], 0);
    assert_eq!(b["1-30"], 50_000);
    assert_eq!(b["31-60"], 100_000);
    assert_eq!(b["61-90"], 30_000);
    assert_eq!(b["91+"], 275_000);
}

#[tokio::test]
async fn flags_collapsed_issue_dates_and_counts_invoices_without_journal_entry() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 11, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    setup_ar(&app, &owner, company).await;

    let customer = create_contact(&app, &owner, company, "Imported Client").await;
    // Two normal posted invoices sharing issue_date 2026-01-15
    post_invoice(
        &app,
        &owner,
        company,
        customer,
        100_000,
        "2026-01-15",
        "2026-02-15",
        None,
    )
    .await;
    post_invoice(
        &app,
        &owner,
        company,
        customer,
        100_000,
        "2026-01-15",
        "2026-02-20",
        None,
    )
    .await;

    // One migrated posted invoice with NO journal_entry_id, also sharing 2026-01-15
    let mut tx = app.store.begin(company).await.unwrap();
    let migrated_id = visibooks_store::new_id();
    let now = app.now();
    sqlx::query(
        "INSERT INTO invoices (
             id, company_id, contact_id, invoice_number, status, issue_date, due_date,
             currency, subtotal_cents, discount_cents, tax_cents, total_cents,
             amount_paid_cents, balance_due_cents, journal_entry_id, posted_at,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, 'MIG-0001', 'posted', '2026-01-15', '2026-02-25',
             'USD', 100000, 0, 0, 100000, 0, 100000, NULL, $4, $4, $4
         )",
    )
    .bind(migrated_id)
    .bind(company)
    .bind(customer)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let res = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-03-11" }))
            .await,
    );

    assert_eq!(res["invoice_count"], 3);
    assert_eq!(res["without_ledger_entry"], 1);
    assert_eq!(res["issue_date_collapsed"], true);
    assert_eq!(res["issue_date_top_share"], 1.0);
    assert!(
        res["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("issue_date_collapsed"))
    );

    let cust = &res["currencies"][0]["customers"][0];
    assert_eq!(cust["without_ledger_entry"], 1);
    assert_eq!(cust["gross_balance_due_cents"], 300_000);

    // Control account only has $200k (the two GL-posted invoices), so tie-out surfaces the +$100k difference!
    assert_eq!(res["control_tie_out"]["ties"], false);
    assert_eq!(res["control_tie_out"]["subledger_net_cents"], 300_000);
    assert_eq!(res["control_tie_out"]["control_balance_cents"], 200_000);
    assert_eq!(res["control_tie_out"]["difference_cents"], 100_000);
}

#[tokio::test]
async fn payment_applied_after_as_of_does_not_reduce_balance_and_excludes_draft_and_void() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    setup_ar(&app, &owner, company).await;

    let customer = create_contact(&app, &owner, company, "AsOf Customer").await;

    // Posted invoice $1,000 issued 2026-01-15, due 2026-02-15
    let inv = post_invoice(
        &app,
        &owner,
        company,
        customer,
        100_000,
        "2026-01-15",
        "2026-02-15",
        None,
    )
    .await;

    // Draft invoice (must never appear)
    TestApp::ok(
        app.run(
            &owner,
            company,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-20",
                "due_date": "2026-02-20",
                "lines": [{ "description": "Draft work", "unit_price_cents": 99_900 }],
            }),
        )
        .await,
    );

    // Voided invoice (must never appear)
    let to_void = post_invoice(
        &app,
        &owner,
        company,
        customer,
        77_700,
        "2026-01-20",
        "2026-02-20",
        None,
    )
    .await;
    let void_preview = TestApp::ok(
        app.preview(&owner, company, "invoice.void", json!({ "id": to_void }))
            .await,
    );
    assert!(void_preview["confirm_token"].as_str().is_some());
    TestApp::ok(
        app.confirm(&owner, company, "invoice.void", json!({ "id": to_void }))
            .await,
    );

    // Future posted invoice (issued 2026-04-01; must NOT appear as of March or earlier)
    post_invoice(
        &app,
        &owner,
        company,
        customer,
        55_000,
        "2026-04-01",
        "2026-05-01",
        None,
    )
    .await;

    // Apply $400 via clearing on 2026-02-20
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv, "amount_cents": 40_000 }],
                "received_at": "2026-02-20",
                "applied_on": "2026-02-20",
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );

    // Apply remaining $600 via clearing on 2026-03-10
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv, "amount_cents": 60_000 }],
                "received_at": "2026-03-10",
                "applied_on": "2026-03-10",
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );

    // 1. As of 2026-02-10: neither payment applied -> full $1,000 open (current), ties to AR control.
    let feb10 = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-02-10" }))
            .await,
    );
    assert_eq!(feb10["invoice_count"], 1);
    assert_eq!(feb10["currencies"][0]["totals"]["gross_balance_due_cents"], 100_000);
    assert_eq!(feb10["currencies"][0]["totals"]["buckets"]["current"], 100_000);
    assert_eq!(feb10["currencies"][0]["invoices"][0]["applied_payment_cents"], 0);
    assert_eq!(feb10["control_tie_out"]["ties"], true);
    assert_eq!(feb10["control_tie_out"]["control_balance_cents"], 100_000);

    // 2. As of 2026-02-28: Feb 20 payment ($400) applied, Mar 10 payment ($600) NOT yet applied -> $600 open (1-30)!
    let feb28 = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    assert_eq!(feb28["invoice_count"], 1);
    assert_eq!(feb28["currencies"][0]["totals"]["gross_balance_due_cents"], 60_000);
    assert_eq!(feb28["currencies"][0]["totals"]["buckets"]["1-30"], 60_000);
    assert_eq!(feb28["currencies"][0]["invoices"][0]["applied_payment_cents"], 40_000);
    assert_eq!(feb28["control_tie_out"]["ties"], true);
    assert_eq!(feb28["control_tie_out"]["control_balance_cents"], 60_000);

    // 3. As of 2026-03-15: both payments applied -> invoice closed ($0), excluded!
    let mar15 = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-03-15" }))
            .await,
    );
    assert_eq!(mar15["invoice_count"], 0);
    assert!(mar15["currencies"].as_array().unwrap().is_empty());
    assert_eq!(mar15["control_tie_out"]["ties"], true);
    assert_eq!(mar15["control_tie_out"]["control_balance_cents"], 0);
}

#[tokio::test]
async fn unapplied_payments_are_separate_line_never_netted_and_multi_currency_is_grouped() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    setup_ar(&app, &owner, company).await;

    let alpha = create_contact(&app, &owner, company, "Alpha USD").await;
    let beta = create_contact(&app, &owner, company, "Beta Prepay").await;
    let euro = create_contact(&app, &owner, company, "Euro Client").await;

    // Alpha USD invoice: $1,000, issued 2026-01-01, due 2026-01-15 (45 days past on Mar 1 -> 31-60)
    let inv_usd = post_invoice(
        &app,
        &owner,
        company,
        alpha,
        100_000,
        "2026-01-01",
        "2026-01-15",
        Some("USD"),
    )
    .await;

    // Record $600 confirmed payment for Alpha on 2026-02-01, apply $250 on 2026-02-01,
    // and apply the other $350 on 2026-03-15 (AFTER as_of = 2026-03-01!).
    let pmt = TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.record",
            json!({
                "contact_id": alpha,
                "received_at": "2026-02-01",
                "amount_cents": 60_000,
                "currency": "USD",
                "method": "wire",
                "payment_reference": "WIRE-42",
            }),
        )
        .await,
    );
    let pmt_id = id_of(&pmt, "payment");

    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.apply",
            json!({
                "payment_id": pmt_id,
                "applications": [{ "invoice_id": inv_usd, "amount_cents": 25_000 }],
                "applied_on": "2026-02-01",
            }),
        )
        .await,
    );

    // Beta prepayment: $200 confirmed payment on 2026-02-10, never applied
    TestApp::ok(
        app.run(
            &owner,
            company,
            "payment.record",
            json!({
                "contact_id": beta,
                "received_at": "2026-02-10",
                "amount_cents": 20_000,
                "currency": "USD",
                "method": "ach",
                "payment_reference": "PREPAY-9",
            }),
        )
        .await,
    );

    // Euro invoice: €800 issued 2026-02-01, due 2026-03-15 (current on Mar 1)
    post_invoice(
        &app,
        &owner,
        company,
        euro,
        80_000,
        "2026-02-01",
        "2026-03-15",
        Some("EUR"),
    )
    .await;

    let res = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-03-01" }))
            .await,
    );

    let currencies = res["currencies"].as_array().unwrap();
    assert_eq!(currencies.len(), 2);
    assert_eq!(currencies[0]["currency"], "EUR");
    assert_eq!(currencies[0]["totals"]["buckets"]["current"], 80_000);
    assert_eq!(currencies[0]["totals"]["gross_balance_due_cents"], 80_000);

    let usd = &currencies[1];
    assert_eq!(usd["currency"], "USD");
    // Bucket 31-60 holds full $750 open invoice balance — unapplied payments NEVER netted in!
    assert_eq!(usd["totals"]["buckets"]["31-60"], 75_000);
    assert_eq!(usd["totals"]["gross_balance_due_cents"], 75_000);
    assert_eq!(usd["totals"]["unapplied_payment_count"], 2);
    assert_eq!(usd["totals"]["unapplied_payments_cents"], 55_000);
    assert_eq!(usd["totals"]["net_balance_cents"], 20_000);
    assert_eq!(usd["unapplied_payments"].as_array().unwrap().len(), 2);

    // Foreign currency warning surfaced on control tie-out
    assert_eq!(res["control_tie_out"]["has_foreign_currency_items"], true);
    assert_eq!(res["control_tie_out"]["ties"], false);

    // Filtering by currency = "EUR" returns only EUR and omits functional-currency control tie-out.
    let eur_only = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.ar_aging",
            json!({ "as_of": "2026-03-01", "currency": "eur" }),
        )
        .await,
    );
    assert_eq!(eur_only["currencies"].as_array().unwrap().len(), 1);
    assert_eq!(eur_only["currencies"][0]["currency"], "EUR");
    assert!(eur_only["control_tie_out"].is_null());

    // Filtering by contact_id (SEAM(#80) customer statement support) restricts to that contact.
    let alpha_only = TestApp::ok(
        app.run(
            &owner,
            company,
            "report.ar_aging",
            json!({ "as_of": "2026-03-01", "contact_id": alpha }),
        )
        .await,
    );
    assert_eq!(alpha_only["currencies"].as_array().unwrap().len(), 1);
    assert_eq!(alpha_only["currencies"][0]["totals"]["gross_balance_due_cents"], 75_000);
    assert_eq!(
        alpha_only["currencies"][0]["totals"]["unapplied_payments_cents"],
        35_000
    );
    assert_eq!(alpha_only["currencies"][0]["totals"]["net_balance_cents"], 40_000);
    assert!(alpha_only["control_tie_out"].is_null());
}

#[tokio::test]
async fn control_account_tie_out_surfaces_manual_gl_drift() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    let ar_setup = setup_ar(&app, &owner, company).await;

    let customer = create_contact(&app, &owner, company, "Drift Customer").await;
    post_invoice(
        &app,
        &owner,
        company,
        customer,
        100_000,
        "2026-02-01",
        "2026-03-01",
        None,
    )
    .await;

    // Post a rogue manual journal entry directly to A/R ($150) without an invoice.
    let je = TestApp::ok(
        app.run(
            &owner,
            company,
            "journal.create",
            json!({
                "entry_date": "2026-02-15",
                "memo": "Manual AR adjustment",
                "lines": [
                    { "account_id": ar_setup.ar, "side": "debit", "amount": 15_000 },
                    { "account_id": ar_setup.revenue, "side": "credit", "amount": 15_000 },
                ],
            }),
        )
        .await,
    );
    let je_id = id_of(&je, "journal_entry");
    TestApp::ok(app.run(&owner, company, "journal.post", json!({ "id": je_id })).await);

    let res = TestApp::ok(
        app.run(&owner, company, "report.ar_aging", json!({ "as_of": "2026-03-01" }))
            .await,
    );

    assert_eq!(res["control_tie_out"]["ties"], false);
    assert_eq!(res["control_tie_out"]["subledger_net_cents"], 100_000);
    assert_eq!(res["control_tie_out"]["control_balance_cents"], 115_000);
    assert_eq!(res["control_tie_out"]["difference_cents"], -15_000);
    assert!(
        res["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("ar_control_mismatch"))
    );
}

#[tokio::test]
async fn mcp_get_ar_aging_verb_adapter_and_rls_isolation() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 11, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;
    setup_ar(&app, &owner, company_a).await;
    setup_ar(&app, &owner, company_b).await;

    let cust_a = create_contact(&app, &owner, company_a, "Company A Client").await;
    let cust_b = create_contact(&app, &owner, company_b, "Company B Client").await;
    post_invoice(
        &app,
        &owner,
        company_a,
        cust_a,
        125_000,
        "2026-01-15",
        "2026-03-01",
        None,
    )
    .await;
    post_invoice(
        &app,
        &owner,
        company_b,
        cust_b,
        999_000,
        "2026-01-15",
        "2026-03-01",
        None,
    )
    .await;

    let (_, read_key_a) = app.agent(company_a, &owner, &[Permission::Read]).await;

    // Verify get_ar_aging is advertised to a read-only agent with readOnlyHint + entity prop.
    let list_res = mcp(
        &app,
        &read_key_a,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tool = list_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "get_ar_aging")
        .expect("get_ar_aging should be exposed to read agent");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["inputSchema"]["properties"]["entity"]["type"], "string");

    // Call get_ar_aging with legacy Rails `entity` and `basis` alias.
    let call_res = mcp(
        &app,
        &read_key_a,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_ar_aging",
                "arguments": {
                    "entity": "ignored-legacy-entity",
                    "as_of": "2026-03-11",
                    "basis": "issue_date"
                }
            }
        }),
    )
    .await;
    let body = parse_mcp_result(&call_res);
    assert_eq!(body["date_basis"], "issue_date");
    assert_eq!(body["invoice_count"], 1);
    // Only Company A's $1,250 invoice is visible (never Company B's $9,990).
    assert_eq!(body["currencies"][0]["totals"]["gross_balance_due_cents"], 125_000);
    assert_eq!(
        body["currencies"][0]["customers"][0]["contact_name"],
        "Company A Client"
    );

    // Conflicting date_basis and basis returns invalid_input.
    let conflict = mcp(
        &app,
        &read_key_a,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_ar_aging",
                "arguments": {
                    "date_basis": "due_date",
                    "basis": "issue_date"
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_mcp_error(&conflict)["code"], "invalid_input");

    // Passing Company B's contact_id to Company A's report.ar_aging returns not_found (RLS).
    let cross = app
        .run(&owner, company_a, "report.ar_aging", json!({ "contact_id": cust_b }))
        .await;
    assert_eq!(code(cross), "not_found");
}
