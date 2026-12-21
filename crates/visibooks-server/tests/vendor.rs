//! Integration tests for issue #98: `vendor.get` and MCP `get_vendor`
//! (vendor detail, name resolution, open bills with `gl_recorded`, credit on
//! account, net due, and recent non-void payments with bill applications).
//!
//! Ported from Rails `spec/requests/api/v1/books/agent_vendor_spec.rb`.

mod common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;

fn id_of(v: &Value, key: &str) -> Uuid {
    Uuid::parse_str(v[key]["id"].as_str().unwrap()).unwrap()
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

fn parse_tool_body(res: &Value) -> Value {
    assert_ne!(
        res["result"]["isError"], true,
        "expected MCP tool success, got error: {res}"
    );
    let text = res["result"]["content"][0]["text"].as_str().expect("tool text");
    serde_json::from_str(text).expect("tool JSON")
}

fn parse_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got: {res}");
    let text = res["result"]["content"][0]["text"].as_str().expect("error text");
    serde_json::from_str(text).expect("error JSON")
}

struct Setup {
    owner: Actor,
    company: Uuid,
    expense: Uuid,
}

async fn setup_company(app: &TestApp) -> Setup {
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let ap = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "2000",
                    "name": "Accounts Payable",
                    "account_type": "liability",
                    "sub_type": "accounts_payable",
                }),
            )
            .await,
        ),
        "account",
    );
    let expense = id_of(
        &TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({
                    "number": "5100",
                    "name": "Hauling Expense",
                    "account_type": "expense",
                    "sub_type": "other_expense",
                }),
            )
            .await,
        ),
        "account",
    );

    TestApp::ok(
        app.run(&owner, company, "settings.update", json!({ "ap_account_id": ap }))
            .await,
    );

    Setup {
        owner,
        company,
        expense,
    }
}

async fn create_vendor(app: &TestApp, s: &Setup, payload: Value) -> Uuid {
    id_of(
        &TestApp::ok(app.run(&s.owner, s.company, "contact.create", payload).await),
        "contact",
    )
}

async fn create_draft_bill(
    app: &TestApp,
    s: &Setup,
    vendor: Uuid,
    cents: i64,
    invoice_no: &str,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    id_of(
        &TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "bill.create",
                json!({
                    "contact_id": vendor,
                    "vendor_invoice_number": invoice_no,
                    "issue_date": issue_date,
                    "due_date": due_date,
                    "lines": [
                        {
                            "description": "Service",
                            "quantity": "1",
                            "unit_price_cents": cents,
                            "account_id": s.expense,
                        }
                    ],
                }),
            )
            .await,
        ),
        "bill",
    )
}

async fn create_posted_bill(
    app: &TestApp,
    s: &Setup,
    vendor: Uuid,
    cents: i64,
    invoice_no: &str,
    issue_date: &str,
    due_date: &str,
) -> Uuid {
    let bill_id = create_draft_bill(app, s, vendor, cents, invoice_no, issue_date, due_date).await;
    TestApp::ok(
        app.confirm(&s.owner, s.company, "bill.post", json!({ "id": bill_id }))
            .await,
    );
    bill_id
}

#[allow(clippy::too_many_arguments)]
async fn record_and_apply_payment(
    app: &TestApp,
    s: &Setup,
    vendor: Uuid,
    amount_cents: i64,
    paid_at: &str,
    reference: &str,
    duplicate_of: Option<Uuid>,
    applications: Value,
) -> Uuid {
    let mut payload = json!({
        "contact_id": vendor,
        "paid_at": paid_at,
        "amount_cents": amount_cents,
        "currency": "USD",
        "method": "other",
        "status": "confirmed",
        "payment_reference": reference,
    });
    if let Some(orig) = duplicate_of {
        payload["duplicate_of_vendor_payment_id"] = json!(orig);
    }
    let vp_id = id_of(
        &TestApp::ok(app.run(&s.owner, s.company, "vendor_payment.record", payload).await),
        "vendor_payment",
    );

    if let Some(arr) = applications.as_array()
        && !arr.is_empty()
    {
        TestApp::ok(
            app.run(
                &s.owner,
                s.company,
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": vp_id,
                    "applications": applications,
                    "post_gl": false,
                }),
            )
            .await,
        );
    }
    vp_id
}

/// Port of Rails `spec/requests/api/v1/books/agent_vendor_spec.rb`:
/// Invoice 9101 paid twice; the second payment settled 9103 and $380 is left.
/// 9104 is open for $3,100. The vendor owes $380 against it, so net due is $2,720.
#[tokio::test]
async fn agent_vendor_spec_by_contact_id_payments_name_resolution_and_errors() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;

    let ngh = create_vendor(
        &app,
        &s,
        json!({
            "name": "Northgate Hauling (NGH)",
            "contact_type": "vendor",
            "email": "ar@ngh.example",
            "default_expense_account_id": s.expense,
            "source": "erp_sync",
            "external_id": "ngh-42",
        }),
    )
    .await;
    let other = create_vendor(
        &app,
        &s,
        json!({
            "name": "Harbor Storage",
            "contact_type": "vendor",
        }),
    )
    .await;

    let paid_bill = create_posted_bill(&app, &s, ngh, 250_000, "Invoice 9101", "2026-07-02", "2026-08-01").await;
    let orig_vp = record_and_apply_payment(
        &app,
        &s,
        ngh,
        250_000,
        "2026-07-10",
        "Invoice 9101",
        None,
        json!([{ "bill_id": paid_bill, "amount_cents": 250_000 }]),
    )
    .await;

    let settled_bill = create_posted_bill(&app, &s, ngh, 212_000, "9103", "2026-07-05", "2026-08-04").await;
    let dup_vp = record_and_apply_payment(
        &app,
        &s,
        ngh,
        250_000,
        "2026-08-06",
        "Invoice 9101 (RTP) — duplicate",
        Some(orig_vp),
        json!([{ "bill_id": settled_bill, "amount_cents": 212_000 }]),
    )
    .await;

    create_posted_bill(&app, &s, ngh, 310_000, "9104", "2026-07-15", "2026-08-14").await;
    create_posted_bill(&app, &s, other, 350_000, "PS-1", "2026-07-15", "2026-08-14").await;

    // 1. Answers by contact_id with what is owed, what is held, and the net.
    let res = TestApp::ok(
        app.run(&s.owner, s.company, "vendor.get", json!({ "contact_id": ngh }))
            .await,
    );
    assert_eq!(res["vendor"]["id"], ngh.to_string());
    assert_eq!(res["vendor"]["name"], "Northgate Hauling (NGH)");
    assert_eq!(res["vendor"]["email"], "ar@ngh.example");
    assert_eq!(res["vendor"]["contact_type"], "vendor");
    assert_eq!(res["vendor"]["external_source"], "erp_sync");
    assert_eq!(res["vendor"]["external_id"], "ngh-42");
    assert_eq!(res["vendor"]["archived"], false);
    assert_eq!(res["vendor"]["default_expense_account"]["id"], s.expense.to_string());
    assert_eq!(res["vendor"]["default_expense_account"]["number"], "5100");
    assert_eq!(res["vendor"]["default_expense_account"]["name"], "Hauling Expense");

    assert_eq!(res["credit_on_account_cents"], 38_000);
    let credits = res["credits"].as_array().unwrap();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0]["id"], dup_vp.to_string());
    assert_eq!(credits[0]["unapplied_cents"], 38_000);
    assert_eq!(credits[0]["duplicate_of_vendor_payment_id"], orig_vp.to_string());
    assert_eq!(credits[0]["applied_to"][0]["vendor_invoice_number"], "9103");

    assert_eq!(res["open_bills"]["count"], 1);
    assert_eq!(res["open_bills"]["balance_due_cents"], 310_000);
    assert_eq!(res["open_bills"]["net_due_cents"], 272_000);
    let open_bills = res["open_bills"]["bills"].as_array().unwrap();
    assert_eq!(open_bills.len(), 1);
    assert_eq!(open_bills[0]["vendor_invoice_number"], "9104");
    assert_eq!(open_bills[0]["gl_recorded"], true);

    // 2. Shows each payment with what it settled.
    let payments = res["payments"].as_array().unwrap();
    assert_eq!(payments.len(), 2);
    let dup = payments
        .iter()
        .find(|p| p["reference"].as_str().unwrap().contains("duplicate"))
        .expect("duplicate payment row");
    assert_eq!(dup["amount_cents"], 250_000);
    assert_eq!(dup["applied_cents"], 212_000);
    assert_eq!(dup["unapplied_cents"], 38_000);
    assert_eq!(dup["applied_to"][0]["vendor_invoice_number"], "9103");
    assert_eq!(dup["applied_to"][0]["amount_cents"], 212_000);

    // 3. Does not leak another vendor's bills.
    let invoice_numbers: Vec<&str> = open_bills
        .iter()
        .filter_map(|b| b["vendor_invoice_number"].as_str())
        .collect();
    assert!(!invoice_numbers.contains(&"PS-1"));

    // 4. Resolves a name the way the inbox does ("NGH" -> "Northgate Hauling (NGH)").
    let by_name = TestApp::ok(
        app.run(&s.owner, s.company, "vendor.get", json!({ "name": "NGH" }))
            .await,
    );
    assert_eq!(by_name["vendor"]["id"], ngh.to_string());
    assert_eq!(by_name["open_bills"]["net_due_cents"], 272_000);

    // 5. Refuses with vendor_not_found when name matches nothing, naming near-miss candidates.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor.get",
                json!({ "name": "Northgates Wasteful" })
            )
            .await
        ),
        "vendor_not_found"
    );
    let near_err = app
        .run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({ "name": "Northgate Delivery Services" }),
        )
        .await
        .unwrap_err();
    assert_eq!(near_err.code(), "vendor_not_found");
    assert!(
        near_err.to_string().contains("Northgate Hauling (NGH)"),
        "expected near-miss candidate in error message, got: {near_err}"
    );

    // 6. Requires contact_id or name.
    assert_eq!(
        code(app.run(&s.owner, s.company, "vendor.get", json!({})).await),
        "vendor_required"
    );

    // 7. Unknown contact_id returns not_found.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor.get",
                json!({ "contact_id": Uuid::now_v7() })
            )
            .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn vendor_get_open_bills_ordering_gl_recorded_void_exclusion_net_due_floor_and_payment_limits() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;

    let vendor = create_vendor(
        &app,
        &s,
        json!({
            "name": "Apex Disposal",
            "contact_type": "vendor",
        }),
    )
    .await;

    // Draft bill (gl_recorded = false), posted bills out of chronological creation order,
    // and a voided bill (must be excluded).
    let b_newer = create_posted_bill(&app, &s, vendor, 10_000, "INV-NEW", "2026-08-10", "2026-09-10").await;
    let b_draft = create_draft_bill(&app, &s, vendor, 5_000, "INV-DRAFT", "2026-07-01", "2026-08-01").await;
    let b_mid = create_posted_bill(&app, &s, vendor, 15_000, "INV-MID", "2026-07-20", "2026-08-20").await;
    let b_void = create_posted_bill(&app, &s, vendor, 99_000, "INV-VOID", "2026-06-01", "2026-07-01").await;
    TestApp::ok(
        app.confirm(&s.owner, s.company, "bill.void", json!({ "id": b_void }))
            .await,
    );

    // Record 14 non-void payments (all unapplied) plus 1 void payment to verify:
    // - void payment is excluded from both credits and payments
    // - default payments_limit is 12, ordered paid_at DESC
    // - credit exceeding open bills balance floors net_due_cents at 0
    for day in 1..=14u32 {
        let paid_at = format!("2026-08-{day:02}");
        let reference = format!("PAY-{day:02}");
        record_and_apply_payment(&app, &s, vendor, 5_000, &paid_at, &reference, None, json!([])).await;
    }
    let void_vp = record_and_apply_payment(&app, &s, vendor, 50_000, "2026-08-20", "VOID-PAY", None, json!([])).await;
    TestApp::ok(
        app.confirm(
            &s.owner,
            s.company,
            "vendor_payment.void",
            json!({ "id": void_vp, "reason": "cancelled" }),
        )
        .await,
    );

    let res = TestApp::ok(
        app.run(&s.owner, s.company, "vendor.get", json!({ "contact_id": vendor }))
            .await,
    );

    // Open bills: oldest first (draft 2026-07-01, mid 2026-07-20, newer 2026-08-10), void excluded.
    let bills = res["open_bills"]["bills"].as_array().unwrap();
    assert_eq!(res["open_bills"]["count"], 3);
    assert_eq!(bills[0]["id"], b_draft.to_string());
    assert_eq!(bills[0]["status"], "draft");
    assert_eq!(bills[0]["gl_recorded"], false);
    assert_eq!(bills[1]["id"], b_mid.to_string());
    assert_eq!(bills[1]["status"], "posted");
    assert_eq!(bills[1]["gl_recorded"], true);
    assert_eq!(bills[2]["id"], b_newer.to_string());
    assert_eq!(bills[2]["gl_recorded"], true);

    // Total open balance = 5_000 + 15_000 + 10_000 = 30_000;
    // Credit held = 14 * 5_000 = 70_000 (void 50_000 excluded) -> net_due_cents floors at 0.
    assert_eq!(res["open_bills"]["balance_due_cents"], 30_000);
    assert_eq!(res["credit_on_account_cents"], 70_000);
    assert_eq!(res["open_bills"]["net_due_cents"], 0);
    assert_eq!(res["credits"].as_array().unwrap().len(), 14);

    // Default payments_limit = 12, newest first (PAY-14 down to PAY-03); VOID-PAY excluded.
    let payments = res["payments"].as_array().unwrap();
    assert_eq!(payments.len(), 12);
    assert_eq!(payments[0]["reference"], "PAY-14");
    assert_eq!(payments[11]["reference"], "PAY-03");
    assert!(!payments.iter().any(|p| p["reference"] == "VOID-PAY"));

    // Custom payments_limit respected; invalid bounds rejected.
    let limited = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({ "contact_id": vendor, "payments_limit": 2 }),
        )
        .await,
    );
    assert_eq!(limited["payments"].as_array().unwrap().len(), 2);
    assert_eq!(limited["payments"][0]["reference"], "PAY-14");
    assert_eq!(limited["payments"][1]["reference"], "PAY-13");

    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor.get",
                json!({ "contact_id": vendor, "payments_limit": 0 })
            )
            .await
        ),
        "invalid_input"
    );
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor.get",
                json!({ "contact_id": vendor, "payments_limit": 51 })
            )
            .await
        ),
        "invalid_input"
    );

    // Archiving vendor is reflected in `vendor.archived`.
    TestApp::ok(
        app.run(&s.owner, s.company, "contact.archive", json!({ "id": vendor }))
            .await,
    );
    let archived = TestApp::ok(
        app.run(&s.owner, s.company, "vendor.get", json!({ "contact_id": vendor }))
            .await,
    );
    assert_eq!(archived["vendor"]["archived"], true);
}

#[tokio::test]
async fn vendor_get_name_resolution_precedence_merchant_mapping_sender_and_containment() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;

    let small_bins = create_vendor(
        &app,
        &s,
        json!({
            "name": "Small Bins",
            "contact_type": "vendor",
            "email": "billing@smallbins.example",
        }),
    )
    .await;
    let dumpster = create_vendor(
        &app,
        &s,
        json!({
            "name": "Dumpster",
            "contact_type": "vendor",
        }),
    )
    .await;
    let tide = create_vendor(
        &app,
        &s,
        json!({
            "name": "Tide",
            "contact_type": "vendor",
        }),
    )
    .await;
    let tidewell = create_vendor(
        &app,
        &s,
        json!({
            "name": "Tidewell",
            "contact_type": "vendor",
        }),
    )
    .await;
    let _customer_only = create_vendor(
        &app,
        &s,
        json!({
            "name": "Customer Only Co",
            "contact_type": "customer",
            "email": "cust@only.example",
        }),
    )
    .await;

    // 1. Normalized containment: "Tide Well Storage Containers, Inc." -> "Tidewell" (longest wins over "Tide").
    let contained = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({ "name": "Tide Well Storage Containers, Inc." }),
        )
        .await,
    );
    assert_eq!(contained["vendor"]["id"], tidewell.to_string());
    assert_ne!(contained["vendor"]["id"], tide.to_string());

    // 2. Sender address outranks containment guess ("Dumpster" would otherwise match "Metro Dumpster Co").
    let by_sender_over_containment = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({
                "name": "Metro Dumpster Co",
                "email_from": "Sam Rivera <Billing@SmallBins.example>",
            }),
        )
        .await,
    );
    assert_eq!(by_sender_over_containment["vendor"]["id"], small_bins.to_string());

    // Without email_from, "Metro Dumpster Co" falls through to containment -> "Dumpster".
    let by_containment = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({ "name": "Metro Dumpster Co" }),
        )
        .await,
    );
    assert_eq!(by_containment["vendor"]["id"], dumpster.to_string());

    // 3. Address alone when name is omitted.
    let address_only = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({ "email_from": "billing@smallbins.example" }),
        )
        .await,
    );
    assert_eq!(address_only["vendor"]["id"], small_bins.to_string());

    // 4. Explicit merchant mapping outranks everything else.
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "merchant_mapping.create",
            json!({
                "normalized_merchant_name": "METRO DUMPSTER",
                "contact_id": tidewell,
                "default_account_id": s.expense,
            }),
        )
        .await,
    );
    let by_mapping = TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor.get",
            json!({
                "name": "Metro Dumpster Co",
                "email_from": "billing@smallbins.example",
            }),
        )
        .await,
    );
    assert_eq!(by_mapping["vendor"]["id"], tidewell.to_string());

    // 5. Customer-only contacts do not resolve via vendor name or sender lookup.
    assert_eq!(
        code(
            app.run(
                &s.owner,
                s.company,
                "vendor.get",
                json!({ "name": "Customer Only Co", "email_from": "cust@only.example" })
            )
            .await
        ),
        "vendor_not_found"
    );
}

#[tokio::test]
async fn mcp_get_vendor_surface_legacy_params_tenant_isolation_and_contact_get_preserved() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;

    let ngh = create_vendor(
        &app,
        &s,
        json!({
            "name": "Northgate Hauling (NGH)",
            "contact_type": "vendor",
            "email": "ar@ngh.example",
        }),
    )
    .await;
    create_posted_bill(&app, &s, ngh, 200_000, "INV-1", "2026-07-01", "2026-08-01").await;
    record_and_apply_payment(&app, &s, ngh, 50_000, "2026-07-10", "OVERPAY", None, json!([])).await;

    let (_, read_key) = app.agent(s.company, &s.owner, &[Permission::Read]).await;

    // 1. `get_vendor` is advertised in MCP tools/list under its Rails name (not `vendor_get`).
    let list_res = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    let get_vendor_tool = tools
        .iter()
        .find(|t| t["name"] == "get_vendor")
        .expect("get_vendor tool in tools/list");
    assert_eq!(get_vendor_tool["annotations"]["readOnlyHint"], true);
    assert!(!tools.iter().any(|t| t["name"] == "vendor_get"));

    // 2. Call `get_vendor` via MCP with legacy Rails params (`entity`, `documents_limit`).
    let call_res = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_vendor",
                "arguments": {
                    "entity": "Legacy Co",
                    "name": "NGH",
                    "payments_limit": 5,
                    "documents_limit": 10,
                }
            }
        }),
    )
    .await;
    let body = parse_tool_body(&call_res);
    assert_eq!(body["vendor"]["id"], ngh.to_string());
    assert_eq!(body["credit_on_account_cents"], 50_000);
    assert_eq!(body["open_bills"]["balance_due_cents"], 200_000);
    assert_eq!(body["open_bills"]["net_due_cents"], 150_000);
    assert!(body.get("commitments").is_none());
    assert!(body.get("documents").is_none());

    // 3. Generated name `vendor_get` still works on tools/call, and `id` alias works on `get_vendor`.
    let by_generated = parse_tool_body(
        &mcp(
            &app,
            &read_key,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "vendor_get",
                    "arguments": { "contact_id": ngh }
                }
            }),
        )
        .await,
    );
    assert_eq!(by_generated["vendor"]["id"], ngh.to_string());

    let by_id_alias = parse_tool_body(
        &mcp(
            &app,
            &read_key,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "get_vendor",
                    "arguments": { "id": ngh }
                }
            }),
        )
        .await,
    );
    assert_eq!(by_id_alias["vendor"]["id"], ngh.to_string());

    // Conflicting `contact_id` and `id` rejected.
    let conflict = parse_tool_error(
        &mcp(
            &app,
            &read_key,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "get_vendor",
                    "arguments": { "contact_id": ngh, "id": Uuid::now_v7() }
                }
            }),
        )
        .await,
    );
    assert_eq!(conflict["code"], "invalid_input");

    // 4. Tenant isolation: another company cannot read company A's vendor.
    let bob = app.person("Bob").await;
    let c2 = app.company(&bob).await;
    assert_eq!(
        code(app.run(&bob, c2, "vendor.get", json!({ "contact_id": ngh })).await),
        "not_found"
    );
    assert_eq!(
        code(app.run(&bob, c2, "vendor.get", json!({ "name": "NGH" })).await),
        "vendor_not_found"
    );

    // 5. Existing `contact.get` response fields remain intact.
    let contact_res = TestApp::ok(app.run(&s.owner, s.company, "contact.get", json!({ "id": ngh })).await);
    assert_eq!(contact_res["contact"]["id"], ngh.to_string());
    assert_eq!(contact_res["credit_on_account_cents"], 50_000);
    assert_eq!(contact_res["vendor_credits"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn vendor_get_credit_in_another_currency_does_not_reduce_net_due() {
    let Some(app) = TestApp::new().await else { return };
    let s = setup_company(&app).await;
    let vendor = create_vendor(
        &app,
        &s,
        json!({ "name": "Harbor Freight Lines", "contact_type": "vendor" }),
    )
    .await;

    create_posted_bill(&app, &s, vendor, 10_000, "INV-USD", "2026-07-01", "2026-08-01").await;
    // An unapplied EUR payment is credit on account, but only against EUR bills.
    TestApp::ok(
        app.run(
            &s.owner,
            s.company,
            "vendor_payment.record",
            json!({
                "contact_id": vendor,
                "paid_at": "2026-07-05T12:00:00Z",
                "amount_cents": 4_000,
                "currency": "EUR",
                "method": "other",
                "status": "confirmed",
                "payment_reference": "EUR-PAY",
            }),
        )
        .await,
    );

    let res = TestApp::ok(
        app.run(&s.owner, s.company, "vendor.get", json!({ "contact_id": vendor }))
            .await,
    );
    assert_eq!(res["credit_on_account_cents"], 4_000);
    assert_eq!(res["open_bills"]["balance_due_cents"], 10_000);
    assert_eq!(res["open_bills"]["net_due_cents"], 10_000);
    let by_currency = res["open_bills"]["by_currency"].as_array().expect("by_currency");
    assert_eq!(by_currency.len(), 2);
    assert_eq!(by_currency[0]["currency"], "EUR");
    assert_eq!(by_currency[0]["net_due_cents"], 0);
    assert_eq!(by_currency[1]["currency"], "USD");
    assert_eq!(by_currency[1]["net_due_cents"], 10_000);
}
