mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::{self, Mode};

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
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

struct PostingAccounts {
    ar: Uuid,
    revenue: Uuid,
    tax_payable: Uuid,
    sales_discounts: Uuid,
}

async fn setup_posting_accounts(app: &TestApp, owner: &Actor, company: Uuid) -> PostingAccounts {
    let ar = create_account(
        app,
        owner,
        company,
        "Accounts Receivable",
        "asset",
        Some("accounts_receivable"),
    )
    .await;
    let revenue = create_account(app, owner, company, "Revenue", "revenue", Some("income")).await;
    let tax_payable = create_account(
        app,
        owner,
        company,
        "Sales Tax Payable",
        "liability",
        Some("tax_payable"),
    )
    .await;
    let sales_discounts = create_account(app, owner, company, "Sales Discounts", "revenue", Some("other_income")).await;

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

    PostingAccounts {
        ar,
        revenue,
        tax_payable,
        sales_discounts,
    }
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

#[tokio::test]
async fn settings_receivables_account_validation_and_clearing() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let ar = create_account(&app, &owner, c, "AR", "asset", Some("accounts_receivable")).await;
    let rev = create_account(&app, &owner, c, "Sales", "revenue", Some("income")).await;
    let tax = create_account(&app, &owner, c, "Tax Payable", "liability", Some("tax_payable")).await;
    let disc = create_account(&app, &owner, c, "Discounts", "revenue", Some("other_income")).await;
    let exp = create_account(&app, &owner, c, "Rent", "expense", Some("rent")).await;

    // Wrong account types are refused with stable codes.
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "ar_account_id": rev }))
                .await
        ),
        "invalid_ar_account"
    );
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "tax_payable_account_id": ar }))
                .await
        ),
        "invalid_tax_payable_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "settings.update",
                json!({ "sales_discounts_account_id": exp })
            )
            .await
        ),
        "invalid_sales_discounts_account"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "settings.update",
                json!({ "default_revenue_account_id": ar })
            )
            .await
        ),
        "invalid_default_revenue_account"
    );

    // An asset that is not the receivable control account is refused.
    let bank = create_account(&app, &owner, c, "Checking", "asset", Some("bank")).await;
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "ar_account_id": bank }))
                .await
        ),
        "invalid_ar_account"
    );

    // Non-existent account is refused.
    assert_eq!(
        code(
            app.run(&owner, c, "settings.update", json!({ "ar_account_id": Uuid::now_v7() }))
                .await
        ),
        "account_not_found"
    );

    // Valid accounts save and appear on settings.get, and can be cleared with null.
    let saved = TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({
                "ar_account_id": ar,
                "tax_payable_account_id": tax,
                "sales_discounts_account_id": disc,
                "default_revenue_account_id": rev,
            }),
        )
        .await,
    );
    assert_eq!(saved["settings"]["ar_account_id"], ar.to_string());
    assert_eq!(saved["settings"]["tax_payable_account_id"], tax.to_string());
    assert_eq!(saved["settings"]["sales_discounts_account_id"], disc.to_string());
    assert_eq!(saved["settings"]["default_revenue_account_id"], rev.to_string());

    let cleared = TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "sales_discounts_account_id": null }),
        )
        .await,
    );
    assert_eq!(cleared["settings"]["sales_discounts_account_id"], Value::Null);
    assert_eq!(cleared["settings"]["ar_account_id"], ar.to_string());
}

/// Ported from `spec/requests/api/books/invoices_spec.rb`:
/// posting assigns sequential number, snapshots tax rates, builds grouped
/// revenue/segment/tax/discount/AR entry, issues payment_token unconditionally,
/// and supports preview without side effects.
#[tokio::test]
async fn post_invoice_assigns_number_snapshots_tax_builds_grouped_entry_and_issues_payment_token() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let accts = setup_posting_accounts(&app, &owner, c).await;
    let consulting_rev = create_account(&app, &owner, c, "Consulting Revenue", "revenue", Some("income")).await;
    let custom_tax_acct = create_account(&app, &owner, c, "Local Tax Payable", "liability", Some("tax_payable")).await;
    let customer = create_contact(&app, &owner, c, "Acme Corp").await;

    // Enable segmentation and create a segment type + two segments to test
    // (revenue_account, segment) grouping.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let seg_type_res = TestApp::ok(
        app.run(
            &owner,
            c,
            "segment_type.create",
            json!({ "name": "Department", "code": "dept" }),
        )
        .await,
    );
    let seg_type_id = id_of(&seg_type_res, "segment_type");
    let seg_east = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "segment.create",
                json!({ "segment_type_id": seg_type_id, "name": "East", "code": "EAST" }),
            )
            .await,
        ),
        "segment",
    );
    let seg_west = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "segment.create",
                json!({ "segment_type_id": seg_type_id, "name": "West", "code": "WEST" }),
            )
            .await,
        ),
        "segment",
    );

    // Two sales tax rates: one using company default Tax Payable, one with its own collected_account_id.
    let std_tax = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "State 8.875%", "rate_millipercent": 8875, "kind": "sales" }),
            )
            .await,
        ),
        "tax_rate",
    );
    let local_tax = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({
                    "name": "Local 2%",
                    "rate_millipercent": 2000,
                    "kind": "sales",
                    "collected_account_id": custom_tax_acct,
                }),
            )
            .await,
        ),
        "tax_rate",
    );

    let draft = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "discount_cents": 1000,
                "lines": [
                    {
                        "description": "Strategy A",
                        "quantity": "1",
                        "unit_price_cents": 10000,
                        "revenue_account_id": consulting_rev,
                        "segment_id": seg_east,
                        "tax_rate_id": std_tax,
                        "position": 1
                    },
                    {
                        "description": "Strategy B",
                        "quantity": "1",
                        "unit_price_cents": 5000,
                        "revenue_account_id": consulting_rev,
                        "segment_id": seg_east,
                        "tax_rate_id": std_tax,
                        "position": 2
                    },
                    {
                        "description": "West implementation",
                        "quantity": "2",
                        "unit_price_cents": 10000,
                        "segment_id": seg_west,
                        "tax_rate_id": local_tax,
                        "position": 3
                    }
                ]
            }),
        )
        .await,
    );
    let inv_id = id_of(&draft, "invoice");
    // Totals: subtotal = 35_000, tax = round(10000*8.875%)=888 + round(5000*8.875%)=444 + round(20000*2%)=400 = 1732
    // total = 35_000 - 1_000 + 1_732 = 35_732
    assert_eq!(draft["invoice"]["total_cents"], 35_732);

    // Commit without confirmation is refused (`needs_confirmation`).
    assert_eq!(
        code(app.run(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "needs_confirmation"
    );

    // Preview returns the exact post effect & confirm_token, and rolls back cleanly.
    let preview = TestApp::ok(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    assert_eq!(preview["preview"], true);
    assert!(preview["confirm_token"].as_str().is_some());
    assert_eq!(preview["invoice"]["invoice_number"], "INV-00001");
    assert_eq!(preview["invoice"]["status"], "posted");
    assert_eq!(preview["would_debit_ar_minor"], 35_732);

    let still_draft = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(still_draft["invoice"]["status"], "draft");
    assert_eq!(still_draft["invoice"]["invoice_number"], Value::Null);
    assert_eq!(still_draft["invoice"]["payment_token"], Value::Null);

    // Confirm posts the invoice.
    let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
    let inv = &posted["invoice"];
    assert_eq!(inv["status"], "posted");
    assert_eq!(inv["invoice_number"], "INV-00001");
    assert!(inv["posted_at"].as_str().is_some());
    assert_eq!(inv["gl_recorded"], true);
    assert!(inv["journal_entry_id"].as_str().is_some());
    let token = inv["payment_token"].as_str().expect("payment_token always issued");
    assert_eq!(token.len(), 48);

    // Tax rates are snapshotted on every taxed line.
    assert_eq!(inv["lines"][0]["tax_rate_millipercent_snapshot"], 8875);
    assert_eq!(inv["lines"][1]["tax_rate_millipercent_snapshot"], 8875);
    assert_eq!(inv["lines"][2]["tax_rate_millipercent_snapshot"], 2000);

    // Editing the tax rate later does NOT alter the posted invoice snapshot.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "tax_rate.update",
            json!({ "id": std_tax, "rate_millipercent": 9500 }),
        )
        .await,
    );
    let after_rate_edit = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(
        after_rate_edit["invoice"]["lines"][0]["tax_rate_millipercent_snapshot"],
        8875
    );
    assert_eq!(after_rate_edit["invoice"]["lines"][0]["tax_rate_label"], "8.875%");

    // Inspect the posted journal entry in the ledger.
    let je_id: Uuid = inv["journal_entry_id"].as_str().unwrap().parse().unwrap();
    let je_res = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    let je = &je_res["journal_entry"];
    assert_eq!(je["status"], "posted");
    assert_eq!(je["entry_date"], "2026-01-15");
    assert_eq!(je["memo"], "Invoice INV-00001 - Acme Corp");
    assert_eq!(je["contact_id"], customer.to_string());

    let lines = je["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 6);
    // 1. Cr consulting_rev (15_000, 2 line items, seg_east)
    assert_eq!(lines[0]["account_id"], consulting_rev.to_string());
    assert_eq!(lines[0]["side"], "credit");
    assert_eq!(lines[0]["amount"], 15_000);
    assert_eq!(lines[0]["memo"], "2 line items");
    assert_eq!(lines[0]["segments"][0]["segment_id"], seg_east.to_string());
    // 2. Cr default revenue (20_000, West implementation, seg_west)
    assert_eq!(lines[1]["account_id"], accts.revenue.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 20_000);
    assert_eq!(lines[1]["memo"], "West implementation");
    assert_eq!(lines[1]["segments"][0]["segment_id"], seg_west.to_string());
    // 3. Cr default Tax Payable (888 + 444 = 1332)
    assert_eq!(lines[2]["account_id"], accts.tax_payable.to_string());
    assert_eq!(lines[2]["side"], "credit");
    assert_eq!(lines[2]["amount"], 1_332);
    // 4. Cr custom Local Tax Payable (400)
    assert_eq!(lines[3]["account_id"], custom_tax_acct.to_string());
    assert_eq!(lines[3]["side"], "credit");
    assert_eq!(lines[3]["amount"], 400);
    // 5. Dr Sales Discounts (1000)
    assert_eq!(lines[4]["account_id"], accts.sales_discounts.to_string());
    assert_eq!(lines[4]["side"], "debit");
    assert_eq!(lines[4]["amount"], 1_000);
    // 6. Dr AR (35_732)
    assert_eq!(lines[5]["account_id"], accts.ar.to_string());
    assert_eq!(lines[5]["side"], "debit");
    assert_eq!(lines[5]["amount"], 35_732);

    // Events include invoice.posted and journal.posted.
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"invoice.posted"), "{kinds:?}");
    assert!(kinds.contains(&"journal.posted"), "{kinds:?}");
}

#[tokio::test]
async fn post_invoice_refuses_missing_accounts_without_creating_them_and_refuses_invalid_states() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let customer = create_contact(&app, &owner, c, "Beta LLC").await;

    // Draft with no lines.
    let empty_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                }),
            )
            .await,
        ),
        "invoice",
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": empty_inv })).await),
        "invoice_has_no_lines"
    );

    // Draft with a line, before books are opened -> `ledger_start_date_missing`.
    let inv_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "discount_cents": 500,
                    "lines": [{ "description": "Work", "quantity": "1", "unit_price_cents": 10000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "ledger_start_date_missing"
    );

    // Open books, but configure NO receivables accounts -> refuses without creating accounts!
    app.open_books(&owner, c, "2026-01-01").await;
    let acct_count_before = TestApp::ok(app.run(&owner, c, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();

    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "ar_account_not_configured"
    );

    let ar = create_account(&app, &owner, c, "AR", "asset", Some("accounts_receivable")).await;
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "ar_account_id": ar }))
            .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "default_revenue_account_not_configured"
    );

    let rev = create_account(&app, &owner, c, "Revenue", "revenue", Some("income")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "default_revenue_account_id": rev }),
        )
        .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "sales_discounts_account_not_configured"
    );

    let disc = create_account(&app, &owner, c, "Sales Discounts", "revenue", Some("other_income")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "sales_discounts_account_id": disc }),
        )
        .await,
    );

    // Add a tax rate to test missing tax_payable_account_id.
    let tax_rate_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "tax_rate.create",
                json!({ "name": "Sales 8%", "rate_millipercent": 8000, "kind": "sales" }),
            )
            .await,
        ),
        "tax_rate",
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update",
            json!({
                "id": inv_id,
                "lines": [{
                    "description": "Work",
                    "quantity": "1",
                    "unit_price_cents": 10000,
                    "tax_rate_id": tax_rate_id
                }]
            }),
        )
        .await,
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "tax_payable_account_not_configured"
    );

    // Verify no accounts were auto-created (only the 3 we explicitly created above).
    let acct_count_after = TestApp::ok(app.run(&owner, c, "account.list", empty()).await)["accounts"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(acct_count_after, acct_count_before + 3);

    // Now configure Tax Payable and post.
    let tax_acct = create_account(&app, &owner, c, "Tax Payable", "liability", Some("tax_payable")).await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "settings.update",
            json!({ "tax_payable_account_id": tax_acct }),
        )
        .await,
    );
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": inv_id })).await);

    // Re-posting an already-posted invoice is refused with `invoice_not_draft`.
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await),
        "invoice_not_draft"
    );
}

/// Ported from `spec/requests/api/books/invoices_spec.rb`:
/// historical invoice predating `ledger_start_date` keeps its `issue_date`
/// while the journal entry lands on `ledger_start_date`; closed periods refuse
/// posting without advancing the invoice sequence.
#[tokio::test]
async fn historical_invoice_uses_ledger_start_and_closed_period_refuses_without_sequence_gap() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-03-01").await;
    setup_posting_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Historic Co").await;

    // Historical invoice predating 2026-03-01.
    let hist = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2025-12-19",
                    "due_date": "2026-01-01",
                    "lines": [{ "description": "Prior work", "quantity": "1", "unit_price_cents": 25000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );

    let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": hist })).await);
    assert_eq!(posted["invoice"]["invoice_number"], "INV-00001");
    assert_eq!(posted["invoice"]["issue_date"], "2025-12-19");
    assert_eq!(posted["journal_entry"]["entry_date"], "2026-03-01");

    // Typed custom invoice number is kept and does NOT consume INV-00002.
    let typed = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "invoice_number": "CUSTOM-99",
                    "issue_date": "2026-03-10",
                    "due_date": "2026-04-10",
                    "lines": [{ "description": "Custom num", "quantity": "1", "unit_price_cents": 12000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    let posted_typed = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": typed })).await);
    assert_eq!(posted_typed["invoice"]["invoice_number"], "CUSTOM-99");

    // Create and close April 2026 period, then try posting an April invoice -> `period_locked`.
    let april_period = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "period.create",
                json!({ "name": "April 2026", "start_date": "2026-04-01", "end_date": "2026-04-30" }),
            )
            .await,
        ),
        "period",
    );
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": april_period })).await);

    let april_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-04-15",
                    "due_date": "2026-05-15",
                    "lines": [{ "description": "April work", "quantity": "1", "unit_price_cents": 9000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    assert_eq!(
        code(app.preview(&owner, c, "invoice.post", json!({ "id": april_inv })).await),
        "period_locked"
    );

    // Next open-period blank invoice still gets INV-00002 (no gap from closed-period failure or typed number!).
    let may_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-05-10",
                    "due_date": "2026-06-10",
                    "lines": [{ "description": "May work", "quantity": "1", "unit_price_cents": 8000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    let posted_may = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": may_inv })).await);
    assert_eq!(posted_may["invoice"]["invoice_number"], "INV-00002");
}

/// Verifies gapless invoice numbering under concurrent parallel posts and
/// row-locking against concurrent double-posting of the same invoice.
#[tokio::test]
async fn parallel_posts_produce_gapless_numbers_and_prevent_double_posting() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Parallel Co").await;

    // Create 10 draft invoices and pre-issue their confirm tokens so all 10
    // commits race simultaneously inside Postgres.
    let mut targets = Vec::new();
    for i in 0..10 {
        let inv_id = id_of(
            &TestApp::ok(
                app.run(
                    &owner,
                    c,
                    "invoice.create",
                    json!({
                        "contact_id": customer,
                        "issue_date": "2026-02-10",
                        "due_date": "2026-03-10",
                        "lines": [{ "description": format!("Parallel {i}"), "quantity": "1", "unit_price_cents": 1000 * (i + 1) }]
                    }),
                )
                .await,
            ),
            "invoice",
        );
        let prev = TestApp::ok(app.preview(&owner, c, "invoice.post", json!({ "id": inv_id })).await);
        let tok = prev["confirm_token"].as_str().unwrap().to_owned();
        targets.push((inv_id, tok));
    }

    let mut join_set = tokio::task::JoinSet::new();
    for (inv_id, tok) in targets {
        let state = app.state.clone();
        let owner_clone = owner.clone();
        join_set.spawn(async move {
            commands::run(
                &state,
                &owner_clone,
                c,
                "invoice.post",
                json!({ "id": inv_id }),
                Mode::Commit {
                    confirm_token: Some(tok),
                },
            )
            .await
        });
    }

    let mut assigned_numbers = Vec::new();
    while let Some(res) = join_set.join_next().await {
        let val = TestApp::ok(res.unwrap());
        assigned_numbers.push(val["invoice"]["invoice_number"].as_str().unwrap().to_owned());
    }
    assigned_numbers.sort();

    let expected: Vec<String> = (1..=10).map(|n| format!("INV-{n:05}")).collect();
    assert_eq!(assigned_numbers, expected);

    // Racing two commits on the SAME draft invoice: one succeeds, one gets `invoice_not_draft`,
    // and sequence advances only once (to INV-00011 -> next 12).
    let dup_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-02-11",
                    "due_date": "2026-03-11",
                    "lines": [{ "description": "Race target", "quantity": "1", "unit_price_cents": 5000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    let tok_a = TestApp::ok(app.preview(&owner, c, "invoice.post", json!({ "id": dup_inv })).await)["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    // Advance clock by 1s so the second preview issues a distinct valid confirm_token
    // and both commits truly race inside `invoice.post`'s FOR UPDATE lock.
    app.set_now(app.now() + chrono::Duration::seconds(1));
    let tok_b = TestApp::ok(app.preview(&owner, c, "invoice.post", json!({ "id": dup_inv })).await)["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let (ra, rb) = tokio::join!(
        commands::run(
            &app.state,
            &owner,
            c,
            "invoice.post",
            json!({ "id": dup_inv }),
            Mode::Commit {
                confirm_token: Some(tok_a)
            }
        ),
        commands::run(
            &app.state,
            &owner,
            c,
            "invoice.post",
            json!({ "id": dup_inv }),
            Mode::Commit {
                confirm_token: Some(tok_b)
            }
        ),
    );
    let (ok_res, err_res) = match (ra, rb) {
        (Ok(v), Err(e)) | (Err(e), Ok(v)) => (v, e),
        (Ok(_), Ok(_)) => panic!("both concurrent posts of the same invoice succeeded!"),
        (Err(e1), Err(e2)) => panic!("both concurrent posts failed: {e1:?} / {e2:?}"),
    };
    assert_eq!(ok_res["invoice"]["invoice_number"], "INV-00011");
    assert_eq!(err_res.code(), "invoice_not_draft");

    // Sequence next_number is 12 (no gap from the losing racer).
    let mut tx = app.store.begin(c).await.unwrap();
    let seq = visibooks_store::invoices::get_sequence(&mut tx, c)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq.next_number, 12);
    tx.rollback().await.unwrap();
}

/// Ported from `spec/requests/api/books/invoices_spec.rb` and
/// `spec/requests/api/v1/books/invoices_spec.rb`:
/// void reverses the posted journal entry, clears balance_due_cents to 0,
/// stamps voided_at, emits `invoice.voided`, refuses drafts/voids and invoices
/// with applied payments.
#[tokio::test]
async fn void_reverses_journal_entry_clears_balance_and_refuses_drafts_or_paid_invoices() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    let accts = setup_posting_accounts(&app, &owner, c).await;
    let customer = create_contact(&app, &owner, c, "Void Corp").await;

    let draft_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-02-15",
                    "due_date": "2026-03-15",
                    "lines": [{ "description": "Retainer", "quantity": "1", "unit_price_cents": 500_000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );

    // Refuses voiding a draft invoice.
    assert_eq!(
        code(app.preview(&owner, c, "invoice.void", json!({ "id": draft_id })).await),
        "invoice_not_posted"
    );

    // Post it first.
    let posted = TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": draft_id })).await);
    let je_id: Uuid = posted["invoice"]["journal_entry_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(posted["invoice"]["balance_due_cents"], 500_000);

    // Needs confirmation without preview.
    assert_eq!(
        code(app.run(&owner, c, "invoice.void", json!({ "id": draft_id })).await),
        "needs_confirmation"
    );

    // Preview rolls back cleanly.
    let preview = TestApp::ok(app.preview(&owner, c, "invoice.void", json!({ "id": draft_id })).await);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["invoice"]["status"], "void");
    assert_eq!(preview["invoice"]["balance_due_cents"], 0);
    assert!(preview["reversal_entry_id"].as_str().is_some());

    let still_posted = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(still_posted["invoice"]["status"], "posted");
    assert_eq!(still_posted["invoice"]["balance_due_cents"], 500_000);

    // Confirm voids the invoice and reverses the journal entry.
    let voided = TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": draft_id })).await);
    assert_eq!(voided["invoice"]["status"], "void");
    assert_eq!(voided["invoice"]["balance_due_cents"], 0);
    assert!(voided["invoice"]["voided_at"].as_str().is_some());
    let rev_id: Uuid = voided["reversal_entry_id"].as_str().unwrap().parse().unwrap();

    // Original JE is marked reversed and linked to reversal JE.
    let orig_je = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": je_id })).await);
    assert_eq!(orig_je["journal_entry"]["status"], "reversed");
    assert_eq!(orig_je["journal_entry"]["reversed_by_id"], rev_id.to_string());

    // Trial balance AR balance returns to zero (AR debit completely reversed).
    let tb = TestApp::ok(
        app.run(&owner, c, "report.trial_balance", json!({ "as_of": "2026-02-28" }))
            .await,
    );
    let ar_row = tb["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == accts.ar.to_string());
    if let Some(row) = ar_row {
        assert_eq!(row["debit_total"], row["credit_total"]);
    }

    // Re-voiding an already-void invoice is refused.
    assert_eq!(
        code(app.preview(&owner, c, "invoice.void", json!({ "id": draft_id })).await),
        "invoice_not_posted"
    );

    // Event log includes invoice.voided.
    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"invoice.voided"), "{kinds:?}");

    // Posted invoice with payments applied (amount_paid_cents > 0) cannot be voided.
    let paid_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-02-20",
                    "due_date": "2026-03-20",
                    "lines": [{ "description": "Paid work", "quantity": "1", "unit_price_cents": 42_500 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    TestApp::ok(app.confirm(&owner, c, "invoice.post", json!({ "id": paid_inv })).await);

    // Simulate payment applied (allowed by posted immutability trigger).
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE invoices SET amount_paid_cents = 42500, balance_due_cents = 0, updated_at = $2 WHERE id = $1")
        .bind(paid_inv)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        code(app.preview(&owner, c, "invoice.void", json!({ "id": paid_inv })).await),
        "invoice_has_payments"
    );

    // Posted invoice without a linked journal entry (e.g. migrated opening balance invoice)
    // still voids cleanly with reversal_entry_id = null and balance_due_cents = 0.
    let no_je_inv = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "invoice_number": "MIG-00001",
                    "issue_date": "2026-01-05",
                    "due_date": "2026-02-05",
                    "lines": [{ "description": "Migrated", "quantity": "1", "unit_price_cents": 15_000 }]
                }),
            )
            .await,
        ),
        "invoice",
    );
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE invoices SET status = 'posted', posted_at = $2, updated_at = $2 WHERE id = $1")
        .bind(no_je_inv)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let voided_no_je = TestApp::ok(app.confirm(&owner, c, "invoice.void", json!({ "id": no_je_inv })).await);
    assert_eq!(voided_no_je["invoice"]["status"], "void");
    assert_eq!(voided_no_je["invoice"]["balance_due_cents"], 0);
    assert_eq!(voided_no_je["reversal_entry_id"], Value::Null);
}

/// Ported from `spec/requests/api/v1/books/agent_ar_spec.rb`:
/// - `invoice.post` and `invoice.void` are person-only (never advertised to agents,
///   refuse direct calls with `person_only`).
/// - MCP `post_invoice` defaults to dry-run returning `would_debit_ar_minor` without
///   changing anything.
/// - Passing `dry_run: false` queues an `invoice_post` proposal (never posts directly);
///   a person approves it via `proposal.approve` to post to the ledger.
/// - Read-scoped keys are refused; non-drafts return `invoice_not_draft`; missing
///   invoices return `not_found`.
#[tokio::test]
async fn mcp_post_invoice_dry_run_proposal_approval_and_person_only_enforcement() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.open_books(&owner, c, "2026-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;

    let (prep_agent, prep_key) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;

    let customer = create_contact(&app, &owner, c, "Northwind Retail LLC").await;
    let draft_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "lines": [{ "description": "Services", "quantity": "1", "unit_price_cents": 42_500 }]
                }),
            )
            .await,
        ),
        "invoice",
    );

    // Viewer cannot post or void.
    assert_eq!(
        code(app.preview(&viewer, c, "invoice.post", json!({ "id": draft_id })).await),
        "forbidden"
    );
    assert_eq!(
        code(app.preview(&viewer, c, "invoice.void", json!({ "id": draft_id })).await),
        "forbidden"
    );

    // Agent calling `invoice.post` or `invoice.void` directly is refused with `person_only`.
    assert_eq!(
        code(
            app.preview(&prep_agent, c, "invoice.post", json!({ "id": draft_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.preview(&prep_agent, c, "invoice.void", json!({ "id": draft_id }))
                .await
        ),
        "person_only"
    );

    // MCP tools/list advertises `post_invoice` with dry_run default true, and never `invoice_post`/`invoice_void`.
    let list_res = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"invoice_post"));
    assert!(!names.contains(&"invoice_void"));
    let post_tool = tools
        .iter()
        .find(|t| t["name"] == "post_invoice")
        .expect("post_invoice should appear in tools/list");
    assert_eq!(post_tool["inputSchema"]["properties"]["dry_run"]["default"], true);

    // 1. Default call (`dry_run` omitted) dry-runs, returns `would_debit_ar_minor`, changes nothing.
    let dry_res = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "post_invoice",
                "arguments": { "invoice_id": draft_id, "entity": "legacy-ignored" }
            }
        }),
    )
    .await;
    assert_ne!(dry_res["result"]["isError"], true, "unexpected error: {dry_res}");
    let dry_body = &dry_res["result"]["structuredContent"];
    assert_eq!(dry_body["dry_run"], true);
    assert_eq!(dry_body["preview"], true);
    assert_eq!(dry_body["posts_to_ledger"], true);
    assert_eq!(dry_body["would_debit_ar_minor"], 42_500);

    // Invoice is still draft, no JE, no proposal created.
    let check = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(check["invoice"]["status"], "draft");
    assert_eq!(check["invoice"]["journal_entry_id"], Value::Null);
    let proposals_after_dry = TestApp::ok(app.run(&owner, c, "proposal.list", empty()).await);
    assert_eq!(proposals_after_dry["proposals"].as_array().unwrap().len(), 0);

    // 2. Read-scoped key is refused on `post_invoice`.
    let ro_res = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "post_invoice",
                "arguments": { "invoice_id": draft_id, "dry_run": false }
            }
        }),
    )
    .await;
    assert_eq!(ro_res["result"]["isError"], true);
    let ro_err: Value = serde_json::from_str(ro_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ro_err["code"], "mutation_not_authorized");

    // 3. `dry_run: false` queues a pending `invoice_post` proposal; invoice STILL stays draft!
    let prop_res = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "post_invoice",
                "arguments": { "invoice_id": draft_id, "dry_run": false }
            }
        }),
    )
    .await;
    assert_ne!(prop_res["result"]["isError"], true, "unexpected error: {prop_res}");
    let prop_body = &prop_res["result"]["structuredContent"];
    assert_eq!(prop_body["dry_run"], false);
    assert_eq!(prop_body["would_debit_ar_minor"], 42_500);
    assert_eq!(prop_body["proposal"]["kind"], "invoice_post");
    assert_eq!(prop_body["proposal"]["status"], "pending");
    let proposal_id: Uuid = prop_body["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Still draft until a person approves.
    let before_approve = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(before_approve["invoice"]["status"], "draft");

    // 4. Person approves the proposal -> invoice posts to the ledger!
    let approved = TestApp::ok(
        app.run(&owner, c, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["result"]["invoice_id"], draft_id.to_string());
    assert_eq!(approved["proposal"]["result"]["invoice_number"], "INV-00001");
    assert!(approved["proposal"]["result"]["journal_entry_id"].as_str().is_some());

    let after_approve = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(after_approve["invoice"]["status"], "posted");
    assert_eq!(after_approve["invoice"]["gl_recorded"], true);
    assert_eq!(after_approve["invoice"]["invoice_number"], "INV-00001");
    assert!(after_approve["invoice"]["payment_token"].as_str().is_some());

    // 5. Calling `post_invoice` on an already-posted invoice returns `invoice_not_draft`.
    let already = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {
                "name": "post_invoice",
                "arguments": { "invoice_id": draft_id, "dry_run": false }
            }
        }),
    )
    .await;
    assert_eq!(already["result"]["isError"], true);
    let already_err: Value = serde_json::from_str(already["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(already_err["code"], "invoice_not_draft");

    // 6. Calling `post_invoice` on a missing invoice returns `not_found`.
    let missing = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {
                "name": "post_invoice",
                "arguments": { "invoice_id": Uuid::now_v7(), "dry_run": false }
            }
        }),
    )
    .await;
    assert_eq!(missing["result"]["isError"], true);
    let missing_err: Value = serde_json::from_str(missing["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(missing_err["code"], "not_found");

    // Verify `invoice_sequences` has forced RLS (company B cannot see company A's sequence).
    let bob = app.person("Bob").await;
    let cb = app.company(&bob).await;
    let mut tx = app.store.begin(cb).await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM invoice_sequences")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);
    tx.rollback().await.unwrap();
}
