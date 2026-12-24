mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

async fn create_contact(app: &TestApp, actor: &Actor, company: Uuid, name: &str, contact_type: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "contact.create",
            json!({ "name": name, "contact_type": contact_type }),
        )
        .await,
    );
    id_of(&res, "contact")
}

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, name: &str, account_type: &str) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "account.create",
            json!({ "name": name, "account_type": account_type }),
        )
        .await,
    );
    id_of(&res, "account")
}

async fn create_tax_rate(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    name: &str,
    rate_millipercent: i32,
    kind: &str,
) -> Uuid {
    let res = TestApp::ok(
        app.run(
            actor,
            company,
            "tax_rate.create",
            json!({
                "name": name,
                "rate_millipercent": rate_millipercent,
                "kind": kind,
            }),
        )
        .await,
    );
    id_of(&res, "tax_rate")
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

/// Ported from `spec/requests/api/books/invoices_spec.rb`:
/// creates a draft invoice with lines, computes totals without floats,
/// and rejects invalid inputs including free `tax_cents`.
#[tokio::test]
async fn create_draft_with_lines_totals_and_validation() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let customer = create_contact(&app, &owner, c, "Acme Corp", "customer").await;

    // Create draft with two lines (ported directly from invoices_spec.rb).
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "lines": [
                    { "description": "Consulting", "quantity": "2", "unit_price_cents": 15000, "position": 1 },
                    { "description": "Expenses", "quantity": "1", "unit_price_cents": 5000, "position": 2 },
                ]
            }),
        )
        .await,
    );
    let inv = &created["invoice"];
    assert_eq!(inv["status"], "draft");
    assert_eq!(inv["invoice_number"], Value::Null);
    assert_eq!(inv["currency"], "USD");
    assert_eq!(inv["contact_name"], "Acme Corp");
    assert_eq!(inv["subtotal_cents"], 35000);
    assert_eq!(inv["discount_cents"], 0);
    assert_eq!(inv["tax_cents"], 0);
    assert_eq!(inv["total_cents"], 35000);
    assert_eq!(inv["amount_paid_cents"], 0);
    assert_eq!(inv["balance_due_cents"], 35000);
    assert_eq!(inv["gl_recorded"], false);
    assert_eq!(inv["lines"].as_array().unwrap().len(), 2);
    assert_eq!(inv["lines"][0]["quantity"], "2");
    assert_eq!(inv["lines"][0]["amount_cents"], 30000);
    assert_eq!(inv["lines"][1]["quantity"], "1");
    assert_eq!(inv["lines"][1]["amount_cents"], 5000);

    // `invoice.get` returns the same detail with lines.
    let inv_id = id_of(&created, "invoice");
    let fetched = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(fetched["invoice"]["id"], inv["id"]);
    assert_eq!(fetched["invoice"]["lines"].as_array().unwrap().len(), 2);

    // Fractional quantities (exact decimal, round half up) & negative unit_price_cents (credit line).
    let frac = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-16",
                "due_date": "2026-02-16",
                "discount_cents": 50,
                "lines": [
                    { "description": "Fractional hour", "quantity": "1.335", "unit_price_cents": 100 },
                    { "description": "Half-cent tie", "quantity": "1.5", "unit_price_cents": 1 },
                    { "description": "Loyalty credit", "quantity": "0.5", "unit_price_cents": -3 },
                ]
            }),
        )
        .await,
    );
    let finv = &frac["invoice"];
    assert_eq!(finv["lines"][0]["amount_cents"], 134); // 133.5 -> 134
    assert_eq!(finv["lines"][1]["amount_cents"], 2); // 1.5 -> 2
    assert_eq!(finv["lines"][2]["amount_cents"], -2); // -1.5 -> -2
    assert_eq!(finv["subtotal_cents"], 134); // 134 + 2 - 2
    assert_eq!(finv["discount_cents"], 50);
    assert_eq!(finv["total_cents"], 84); // 134 - 50 + 0
    assert_eq!(finv["balance_due_cents"], 84);

    // Reject missing required fields.
    assert_eq!(
        code(
            app.run(&owner, c, "invoice.create", json!({ "contact_id": customer }))
                .await
        ),
        "invalid_input"
    );

    // Reject unchecked free `tax_cents` and legacy `tax_rate_bps` (unknown fields denied).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "tax_cents": 999,
                }),
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "tax_rate_bps": 8250,
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Reject float quantity (must be exact decimal string), zero, negative, and >4 decimals.
    for bad_qty in [json!(1.5), json!("0"), json!("-1"), json!("1.23456"), json!("abc")] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    c,
                    "invoice.create",
                    json!({
                        "contact_id": customer,
                        "issue_date": "2026-01-15",
                        "due_date": "2026-02-15",
                        "lines": [{ "description": "Bad qty", "quantity": bad_qty, "unit_price_cents": 100 }],
                    }),
                )
                .await
            ),
            "invalid_input",
            "expected {bad_qty} to be rejected"
        );
    }

    // Duplicate invoice_number within a company is refused; multiple NULL invoice_numbers are fine.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "invoice_number": "INV-10001",
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
            }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "invoice_number": "INV-10001",
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                }),
            )
            .await
        ),
        "duplicate_invoice_number"
    );
}

#[tokio::test]
async fn lines_resolve_service_defaults_and_invoice_default_tax_rate() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let customer = create_contact(&app, &owner, c, "Beta LLC", "customer").await;
    let rev_default = create_account(&app, &owner, c, "Consulting Revenue", "revenue").await;
    let rev_override = create_account(&app, &owner, c, "Hardware Revenue", "revenue").await;

    let rate_service = create_tax_rate(&app, &owner, c, "CA 8.25%", 8_250, "sales").await;
    let rate_invoice_default = create_tax_rate(&app, &owner, c, "NY 8.875%", 8_875, "both").await;
    let rate_purchase_only = create_tax_rate(&app, &owner, c, "Purchase Tax", 5_000, "purchase").await;

    // Service with all three defaults set.
    let svc_full = TestApp::ok(
        app.run(
            &owner,
            c,
            "service.create",
            json!({
                "name": "Advisory",
                "default_unit_price_cents": 200,
                "revenue_account_id": rev_default,
                "default_tax_rate_id": rate_service,
            }),
        )
        .await,
    );
    let svc_full_id = id_of(&svc_full, "service");

    // Service with unit price & revenue account, no default tax rate.
    let svc_no_tax = TestApp::ok(
        app.run(
            &owner,
            c,
            "service.create",
            json!({
                "name": "Site Visit",
                "default_unit_price_cents": 1000,
                "revenue_account_id": rev_default,
            }),
        )
        .await,
    );
    let svc_no_tax_id = id_of(&svc_no_tax, "service");

    // Purchase-only tax rate is refused on invoice default_tax_rate_id and on lines.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "default_tax_rate_id": rate_purchase_only,
                }),
            )
            .await
        ),
        "tax_rate_not_for_sales"
    );

    // Line missing unit_price_cents without a service default is rejected.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                    "lines": [{ "description": "Missing price" }],
                }),
            )
            .await
        ),
        "invalid_input"
    );

    // Create invoice with default_tax_rate_id = 8.875% and 4 lines exercising all precedence branches:
    //   Line 1: svc_full, all omitted -> inherits $2.00, rev_default, 8.25% (tax = 17c round half up!)
    //   Line 2: svc_full, overrides unit_price=0 & rev_override -> $0.00, rev_override, 8.25% (tax = 0c)
    //   Line 3: svc_no_tax, omits tax -> inherits $10.00, rev_default, falls back to invoice default 8.875% (tax = 89c)
    //   Line 4: no service, explicit price $2.00, omits tax -> falls back to invoice default 8.875% (tax = 18c)
    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "default_tax_rate_id": rate_invoice_default,
                "discount_cents": 100,
                "lines": [
                    { "description": "Advisory default", "service_id": svc_full_id },
                    {
                        "description": "Advisory comped",
                        "service_id": svc_full_id,
                        "unit_price_cents": 0,
                        "revenue_account_id": rev_override,
                    },
                    { "description": "Site visit", "service_id": svc_no_tax_id },
                    { "description": "Ad-hoc", "unit_price_cents": 200 },
                ]
            }),
        )
        .await,
    );

    let inv = &created["invoice"];
    let lines = inv["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4);

    assert_eq!(lines[0]["unit_price_cents"], 200);
    assert_eq!(lines[0]["revenue_account_id"], rev_default.to_string());
    assert_eq!(lines[0]["tax_rate_id"], rate_service.to_string());
    assert_eq!(lines[0]["tax_rate_label"], "8.25%");
    assert_eq!(lines[0]["tax_amount_cents"], 17); // 200 * 8.25% = 16.5 -> 17 (round half up)

    assert_eq!(lines[1]["unit_price_cents"], 0);
    assert_eq!(lines[1]["revenue_account_id"], rev_override.to_string());
    assert_eq!(lines[1]["tax_rate_id"], rate_service.to_string());
    assert_eq!(lines[1]["tax_amount_cents"], 0);

    assert_eq!(lines[2]["unit_price_cents"], 1000);
    assert_eq!(lines[2]["revenue_account_id"], rev_default.to_string());
    assert_eq!(lines[2]["tax_rate_id"], rate_invoice_default.to_string());
    assert_eq!(lines[2]["tax_rate_label"], "8.875%");
    assert_eq!(lines[2]["tax_amount_cents"], 89); // 1000 * 8.875% = 88.75 -> 89

    assert_eq!(lines[3]["unit_price_cents"], 200);
    assert_eq!(lines[3]["tax_rate_id"], rate_invoice_default.to_string());
    assert_eq!(lines[3]["tax_amount_cents"], 18); // 200 * 8.875% = 17.75 -> 18

    assert_eq!(inv["subtotal_cents"], 1400); // 200 + 0 + 1000 + 200
    assert_eq!(inv["discount_cents"], 100);
    assert_eq!(inv["tax_cents"], 124); // 17 + 0 + 89 + 18
    assert_eq!(inv["total_cents"], 1424); // 1400 - 100 + 124
    assert_eq!(inv["balance_due_cents"], 1424);
}

#[tokio::test]
async fn update_draft_replaces_lines_recomputes_totals_and_enforces_no_change() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let customer = create_contact(&app, &owner, c, "Gamma Co", "customer").await;
    let tax = create_tax_rate(&app, &owner, c, "Sales 10%", 10_000, "sales").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "lines": [
                    { "description": "Initial", "quantity": "1", "unit_price_cents": 10000 }
                ]
            }),
        )
        .await,
    );
    let inv_id = id_of(&created, "invoice");

    // Notes-only update keeps lines intact.
    let updated = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update",
            json!({ "id": inv_id, "notes": "Updated notes" }),
        )
        .await,
    );
    assert_eq!(updated["invoice"]["notes"], "Updated notes");
    assert_eq!(updated["invoice"]["lines"].as_array().unwrap().len(), 1);
    assert_eq!(updated["invoice"]["total_cents"], 10000);

    // No-op update fails with `no_change`.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "invoice.update",
                json!({ "id": inv_id, "notes": "Updated notes" }),
            )
            .await
        ),
        "no_change"
    );

    // Discount-only update recomputes total & balance_due from existing lines.
    let discounted = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update",
            json!({ "id": inv_id, "discount_cents": 2500 }),
        )
        .await,
    );
    assert_eq!(discounted["invoice"]["subtotal_cents"], 10000);
    assert_eq!(discounted["invoice"]["discount_cents"], 2500);
    assert_eq!(discounted["invoice"]["total_cents"], 7500);
    assert_eq!(discounted["invoice"]["balance_due_cents"], 7500);

    // Replacing lines replaces the entire line set and recomputes tax & totals.
    let replaced = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.update",
            json!({
                "id": inv_id,
                "default_tax_rate_id": tax,
                "notes": null,
                "lines": [
                    { "description": "Line A", "quantity": "2", "unit_price_cents": 5000 },
                    { "description": "Line B", "quantity": "1", "unit_price_cents": 3000 },
                ]
            }),
        )
        .await,
    );
    assert_eq!(replaced["invoice"]["notes"], Value::Null);
    assert_eq!(replaced["invoice"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(replaced["invoice"]["lines"][0]["description"], "Line A");
    assert_eq!(replaced["invoice"]["subtotal_cents"], 13000);
    assert_eq!(replaced["invoice"]["tax_cents"], 1300); // 1000 + 300
    assert_eq!(replaced["invoice"]["discount_cents"], 2500);
    assert_eq!(replaced["invoice"]["total_cents"], 11800); // 13000 - 2500 + 1300
    assert_eq!(replaced["invoice"]["balance_due_cents"], 11800);

    // Preview rolls back without changing stored state.
    let previewed = TestApp::ok(
        app.preview(
            &owner,
            c,
            "invoice.update",
            json!({ "id": inv_id, "notes": "Preview only" }),
        )
        .await,
    );
    assert_eq!(previewed["preview"], true);
    assert_eq!(previewed["invoice"]["notes"], "Preview only");
    let after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(after["invoice"]["notes"], Value::Null);
}

/// Ported from `invoices_spec.rb`, `agent_ar_spec.rb`, and Issue #70 "Don't carry over":
/// filters by status, contact, date range, open_only, without_ledger_entry, query,
/// returns totals and gl_recorded, and NEVER hides invoices whose contact is a vendor.
#[tokio::test]
async fn list_filters_totals_and_includes_vendor_contacts() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let customer = create_contact(&app, &owner, c, "Alpha Customer", "customer").await;
    let vendor = create_contact(&app, &owner, c, "Vendor Billed", "vendor").await;

    let inv1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "invoice_number": "INV-00001",
                "issue_date": "2026-01-10",
                "due_date": "2026-02-10",
                "lines": [{ "description": "Work 1", "quantity": "1", "unit_price_cents": 332606 }]
            }),
        )
        .await,
    );
    let inv1_id = id_of(&inv1, "invoice");

    let inv2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": vendor,
                "invoice_number": "INV-00002",
                "issue_date": "2026-01-20",
                "due_date": "2026-02-20",
                "lines": [{ "description": "Rebill", "quantity": "1", "unit_price_cents": 41340 }]
            }),
        )
        .await,
    );
    let inv2_id = id_of(&inv2, "invoice");

    // Mark inv1 as posted directly via SQL (posting command is #71) with no JE (like migrated AR).
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE invoices SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(inv1_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Unfiltered list includes BOTH customer and vendor invoices (not hidden by contact_type!).
    let all = TestApp::ok(app.run(&owner, c, "invoice.list", empty()).await);
    assert_eq!(all["count"], 2);
    assert_eq!(all["totals"]["total_cents"], 373_946);
    assert_eq!(all["totals"]["balance_due_cents"], 373_946);
    assert_eq!(all["totals"]["without_ledger_entry"], 2);
    assert!(all.get("invoice_documents").is_none());
    let listed_ids: Vec<String> = all["invoices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(listed_ids.contains(&inv1_id.to_string()));
    assert!(listed_ids.contains(&inv2_id.to_string()));
    for row in all["invoices"].as_array().unwrap() {
        assert_eq!(row["gl_recorded"], false);
    }

    // Filter by status.
    let posted_only = TestApp::ok(app.run(&owner, c, "invoice.list", json!({ "status": "posted" })).await);
    assert_eq!(posted_only["count"], 1);
    assert_eq!(posted_only["invoices"][0]["id"], inv1_id.to_string());

    let draft_only = TestApp::ok(app.run(&owner, c, "invoice.list", json!({ "status": "draft" })).await);
    assert_eq!(draft_only["count"], 1);
    assert_eq!(draft_only["invoices"][0]["id"], inv2_id.to_string());

    // Filter by contact_id.
    let by_vendor = TestApp::ok(
        app.run(&owner, c, "invoice.list", json!({ "contact_id": vendor }))
            .await,
    );
    assert_eq!(by_vendor["count"], 1);
    assert_eq!(by_vendor["invoices"][0]["id"], inv2_id.to_string());

    // Filter by issue_date range.
    let ranged = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.list",
            json!({ "from": "2026-01-15", "to": "2026-01-31" }),
        )
        .await,
    );
    assert_eq!(ranged["count"], 1);
    assert_eq!(ranged["invoices"][0]["id"], inv2_id.to_string());

    // Mark inv1 paid -> open_only excludes it.
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE invoices SET amount_paid_cents = 332606, balance_due_cents = 0 WHERE id = $1")
        .bind(inv1_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let open = TestApp::ok(app.run(&owner, c, "invoice.list", json!({ "open_only": true })).await);
    assert_eq!(open["count"], 1);
    assert_eq!(open["invoices"][0]["id"], inv2_id.to_string());

    // Search by invoice_number or contact name.
    let q_num = TestApp::ok(app.run(&owner, c, "invoice.list", json!({ "query": "00001" })).await);
    assert_eq!(q_num["count"], 1);
    assert_eq!(q_num["invoices"][0]["id"], inv1_id.to_string());

    let q_contact = TestApp::ok(
        app.run(&owner, c, "invoice.list", json!({ "query": "vendor billed" }))
            .await,
    );
    assert_eq!(q_contact["count"], 1);
    assert_eq!(q_contact["invoices"][0]["id"], inv2_id.to_string());
}

#[tokio::test]
async fn posted_and_void_immutability_trigger_and_allowed_payment_fields() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let customer = create_contact(&app, &owner, c, "Delta Inc", "customer").await;

    let created = TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "invoice_number": "INV-00050",
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "lines": [{ "description": "Retainer", "quantity": "1", "unit_price_cents": 50000 }]
            }),
        )
        .await,
    );
    let inv_id = id_of(&created, "invoice");
    let line_id: Uuid = created["invoice"]["lines"][0]["id"].as_str().unwrap().parse().unwrap();

    // Post the invoice via SQL.
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query("UPDATE invoices SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(inv_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Command layer refuses update and delete with 409 Conflict (`invoice_not_draft`).
    let err = app
        .run(&owner, c, "invoice.update", json!({ "id": inv_id, "notes": "sneaky" }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invoice_not_draft");
    assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);

    let err = app
        .preview(&owner, c, "invoice.delete", json!({ "id": inv_id }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invoice_not_draft");
    assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);

    // Database trigger refuses direct SQL modifications to posted document fields and deletion.
    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("UPDATE invoices SET notes = 'sneaky' WHERE id = $1")
        .bind(inv_id)
        .execute(&mut *tx)
        .await;
    assert!(
        res.is_err(),
        "expected trigger to refuse notes update on posted invoice"
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("UPDATE invoices SET total_cents = 0 WHERE id = $1")
        .bind(inv_id)
        .execute(&mut *tx)
        .await;
    assert!(
        res.is_err(),
        "expected trigger to refuse total_cents update on posted invoice"
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("DELETE FROM invoices WHERE id = $1")
        .bind(inv_id)
        .execute(&mut *tx)
        .await;
    assert!(res.is_err(), "expected trigger to refuse deleting posted invoice");
    tx.rollback().await.unwrap();

    // Database trigger refuses modifying, inserting, or deleting lines of a posted invoice.
    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("UPDATE invoice_lines SET description = 'Tampered' WHERE id = $1")
        .bind(line_id)
        .execute(&mut *tx)
        .await;
    assert!(res.is_err(), "expected trigger to refuse updating posted invoice line");
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("DELETE FROM invoice_lines WHERE id = $1")
        .bind(line_id)
        .execute(&mut *tx)
        .await;
    assert!(res.is_err(), "expected trigger to refuse deleting posted invoice line");
    tx.rollback().await.unwrap();

    // Allowed payment, reminder, delivery, and external-sync fields succeed on a posted invoice.
    let policy_id = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                c,
                "reminder_policy.create",
                json!({ "name": "Standard Reminders" }),
            )
            .await,
        ),
        "reminder_policy",
    );
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query(
        "UPDATE invoices
         SET amount_paid_cents = 20000,
             balance_due_cents = 30000,
             reminders_paused = true,
             reminder_policy_id = $2,
             payment_token = 'tok_abc123',
             last_sent_at = $3,
             source = 'external_sync',
             external_id = 'ext-inv-50',
             updated_at = $3
         WHERE id = $1",
    )
    .bind(inv_id)
    .bind(policy_id)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .expect("payment/reminder/sync fields should be mutable on posted invoice");
    tx.commit().await.unwrap();

    // Transition posted -> void (setting voided_at and clearing balance_due_cents = 0) succeeds.
    let mut tx = app.store.begin(c).await.unwrap();
    sqlx::query(
        "UPDATE invoices
         SET status = 'void', voided_at = $2, balance_due_cents = 0, updated_at = $2
         WHERE id = $1",
    )
    .bind(inv_id)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .expect("posted -> void transition should succeed");
    tx.commit().await.unwrap();

    // Once void, reverting to posted or modifying amounts is refused.
    let mut tx = app.store.begin(c).await.unwrap();
    let res = sqlx::query("UPDATE invoices SET status = 'posted' WHERE id = $1")
        .bind(inv_id)
        .execute(&mut *tx)
        .await;
    assert!(
        res.is_err(),
        "expected trigger to refuse reverting void invoice to posted"
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn delete_draft_is_person_only_confirmed_and_respects_permissions() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let c = app.company(&owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    let (agent, _) = app
        .agent(c, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;
    let customer = create_contact(&app, &owner, c, "Epsilon Co", "customer").await;

    // Viewer cannot create drafts.
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "invoice.create",
                json!({
                    "contact_id": customer,
                    "issue_date": "2026-01-15",
                    "due_date": "2026-02-15",
                }),
            )
            .await
        ),
        "forbidden"
    );

    // Agent with Prepare CAN create and update drafts.
    let created = TestApp::ok(
        app.run(
            &agent,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "lines": [{ "description": "Draft item", "quantity": "1", "unit_price_cents": 1000 }]
            }),
        )
        .await,
    );
    let inv_id = id_of(&created, "invoice");

    // Viewer can read.
    let fetched = TestApp::ok(app.run(&viewer, c, "invoice.get", json!({ "id": inv_id })).await);
    assert_eq!(fetched["invoice"]["id"], inv_id.to_string());

    // Agent CANNOT delete draft (`person_only`).
    assert_eq!(
        code(app.preview(&agent, c, "invoice.delete", json!({ "id": inv_id })).await),
        "person_only"
    );

    // Person deleting without confirmation gets `needs_confirmation`.
    assert_eq!(
        code(app.run(&owner, c, "invoice.delete", json!({ "id": inv_id })).await),
        "needs_confirmation"
    );

    // Preview + confirm deletes the draft and cascades its lines.
    let deleted = TestApp::ok(app.confirm(&owner, c, "invoice.delete", json!({ "id": inv_id })).await);
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["invoice_id"], inv_id.to_string());

    assert_eq!(
        code(app.run(&owner, c, "invoice.get", json!({ "id": inv_id })).await),
        "not_found"
    );
}

#[tokio::test]
async fn company_isolation_contact_delete_guard_and_contact_merge() {
    let Some(app) = TestApp::new().await else { return };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let ca = app.company(&alice).await;
    let cb = app.company(&bob).await;

    let survivor = create_contact(&app, &alice, ca, "Acme Holdings", "customer").await;
    let duplicate = create_contact(&app, &alice, ca, "Acme Holdings LLC", "customer").await;

    let draft_inv = TestApp::ok(
        app.run(
            &alice,
            ca,
            "invoice.create",
            json!({
                "contact_id": duplicate,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-15",
                "lines": [{ "description": "Draft work", "quantity": "1", "unit_price_cents": 5000 }]
            }),
        )
        .await,
    );
    let draft_id = id_of(&draft_inv, "invoice");

    let posted_inv = TestApp::ok(
        app.run(
            &alice,
            ca,
            "invoice.create",
            json!({
                "contact_id": duplicate,
                "invoice_number": "INV-00777",
                "issue_date": "2026-01-10",
                "due_date": "2026-02-10",
                "lines": [{ "description": "Posted work", "quantity": "1", "unit_price_cents": 8000 }]
            }),
        )
        .await,
    );
    let posted_id = id_of(&posted_inv, "invoice");

    let mut tx = app.store.begin(ca).await.unwrap();
    sqlx::query("UPDATE invoices SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(posted_id)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Company B cannot see or touch Company A's invoice (ported from invoices_spec.rb).
    assert_eq!(
        code(app.run(&bob, cb, "invoice.get", json!({ "id": draft_id })).await),
        "not_found"
    );
    let bob_list = TestApp::ok(app.run(&bob, cb, "invoice.list", empty()).await);
    assert_eq!(bob_list["count"], 0);

    // Contact referenced by invoices cannot be deleted (`contact_in_use`).
    assert_eq!(
        code(
            app.preview(&alice, ca, "contact.delete", json!({ "id": duplicate }))
                .await
        ),
        "contact_in_use"
    );

    // `contact.merge` reassigns BOTH draft and posted invoices to the survivor.
    TestApp::ok(
        app.confirm(
            &alice,
            ca,
            "contact.merge",
            json!({ "survivor_contact_id": survivor, "merged_contact_id": duplicate }),
        )
        .await,
    );

    let after_draft = TestApp::ok(app.run(&alice, ca, "invoice.get", json!({ "id": draft_id })).await);
    assert_eq!(after_draft["invoice"]["contact_id"], survivor.to_string());
    let after_posted = TestApp::ok(app.run(&alice, ca, "invoice.get", json!({ "id": posted_id })).await);
    assert_eq!(after_posted["invoice"]["contact_id"], survivor.to_string());
}

#[tokio::test]
async fn mcp_list_customer_invoices_exposes_rails_verb_and_aliases() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let (_, read_key) = app.agent(c, &owner, &[Permission::Read]).await;

    let customer = create_contact(&app, &owner, c, "Pacific Goods", "customer").await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "invoice_number": "INV-90001",
                "issue_date": "2026-01-12",
                "due_date": "2026-02-12",
                "lines": [{ "description": "Shipment", "quantity": "1", "unit_price_cents": 25000 }]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "invoice.create",
            json!({
                "contact_id": customer,
                "invoice_number": "INV-90002",
                "issue_date": "2026-02-05",
                "due_date": "2026-03-05",
                "lines": [{ "description": "Storage", "quantity": "1", "unit_price_cents": 10000 }]
            }),
        )
        .await,
    );

    // `tools/list` advertises `list_customer_invoices` as read-only.
    let list_res = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "list_customer_invoices")
        .expect("list_customer_invoices should be advertised in MCP tools/list");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);

    // `tools/call` accepts Rails aliases (`since`, `until`, `q`, `entity`).
    let call_res = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "list_customer_invoices",
                "arguments": {
                    "entity": "legacy-ignored",
                    "since": "2026-01-01",
                    "until": "2026-01-31",
                    "q": "pacific",
                    "open_only": true,
                    "without_ledger_entry": true,
                }
            }
        }),
    )
    .await;
    assert_ne!(call_res["result"]["isError"], true, "unexpected error: {call_res}");
    let body: Value = serde_json::from_str(call_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["count"], 1);
    assert_eq!(body["totals"]["total_cents"], 25000);
    assert_eq!(body["totals"]["without_ledger_entry"], 1);
    assert_eq!(body["invoices"][0]["invoice_number"], "INV-90001");

    // Passing conflicting aliases (`since` + `from`) returns an error.
    let conflict_res = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_customer_invoices",
                "arguments": { "since": "2026-01-01", "from": "2026-01-01" }
            }
        }),
    )
    .await;
    assert_eq!(conflict_res["result"]["isError"], true);
}
