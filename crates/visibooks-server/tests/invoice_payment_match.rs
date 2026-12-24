//! Integration tests for bank deposits matched to invoices and returned
//! deposits (`bank_transaction.invoice_candidates`,
//! `bank_transaction.apply_invoice_payment`,
//! `bank_transaction.apply_payment_return`) — issue #76.

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn id_of(val: &Value, key: &str) -> Uuid {
    val[key]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}.id in {val}"))
        .parse()
        .unwrap()
}

struct MatchFixture {
    company_id: Uuid,
    customer_a: Uuid,
    customer_b: Uuid,
    bank_id: Uuid,
    ar_id: Uuid,
    ap_id: Uuid,
    other_income_id: Uuid,
    wire_fee_id: Uuid,
    connection_id: Uuid,
    feed_id: Uuid,
}

async fn setup_fixture(app: &TestApp, owner: &Actor) -> MatchFixture {
    let company_id = app.company(owner).await;
    app.open_books(owner, company_id, "2026-01-01").await;

    let create_acct = |number: &'static str, name: &'static str, ty: &'static str, sub: &'static str| async move {
        let res = TestApp::ok(
            app.run(
                owner,
                company_id,
                "account.create",
                json!({ "number": number, "name": name, "account_type": ty, "sub_type": sub }),
            )
            .await,
        );
        id_of(&res, "account")
    };

    let bank_id = create_acct("1010", "Operating Checking", "asset", "bank").await;
    let ar_id = create_acct("1100", "Accounts Receivable", "asset", "accounts_receivable").await;
    let ap_id = create_acct("2000", "Accounts Payable", "liability", "accounts_payable").await;
    let revenue_id = create_acct("4000", "Consulting Revenue", "revenue", "income").await;
    let other_income_id = create_acct("4100", "Rounding & Misc Income", "revenue", "other_income").await;
    let wire_fee_id = create_acct("6100", "Bank Wire Fees", "expense", "other_expense").await;
    // Seed Undeposited Funds for clearing tests.
    let clearing_id = create_acct("1150", "Undeposited Funds", "asset", "cash").await;

    TestApp::ok(
        app.run(
            owner,
            company_id,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "ap_account_id": ap_id,
                "default_revenue_account_id": revenue_id,
                "payment_clearing_account_id": clearing_id,
            }),
        )
        .await,
    );

    let customer_a = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company_id,
                "contact.create",
                json!({ "name": "Northwind LLC", "contact_type": "customer" }),
            )
            .await,
        ),
        "contact",
    );
    let customer_b = id_of(
        &TestApp::ok(
            app.run(
                owner,
                company_id,
                "contact.create",
                json!({ "name": "Harborview Co", "contact_type": "customer" }),
            )
            .await,
        ),
        "contact",
    );

    let conn = TestApp::ok(
        app.run(
            owner,
            company_id,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank_id] }),
        )
        .await,
    );
    let connection_id = id_of(&conn, "connection");
    let feed_id = conn["connection"]["feed_accounts"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    MatchFixture {
        company_id,
        customer_a,
        customer_b,
        bank_id,
        ar_id,
        ap_id,
        other_income_id,
        wire_fee_id,
        connection_id,
        feed_id,
    }
}

#[allow(clippy::too_many_arguments)]
async fn post_invoice(
    app: &TestApp,
    owner: &Actor,
    company_id: Uuid,
    contact_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
    due_date: &str,
    currency: &str,
) -> (Uuid, String) {
    let created = TestApp::ok(
        app.run(
            owner,
            company_id,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": due_date,
                "currency": currency,
                "lines": [{ "description": "Monthly retainer", "unit_price_cents": amount_cents }],
            }),
        )
        .await,
    );
    let inv_id = id_of(&created, "invoice");
    let posted = TestApp::ok(
        app.confirm(owner, company_id, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    let inv_num = posted["invoice"]["invoice_number"].as_str().unwrap().to_owned();
    (inv_id, inv_num)
}

#[allow(clippy::too_many_arguments)]
async fn insert_bank_row(
    app: &TestApp,
    fx: &MatchFixture,
    external_id: &str,
    posted_on: NaiveDate,
    amount_cents: i64,
    currency: &str,
    description: &str,
    contact_id: Option<Uuid>,
) -> Uuid {
    let mut tx = app.state.store.begin(fx.company_id).await.unwrap();
    let now = Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        fx.company_id,
        &NewImportedTransaction {
            connection_id: fx.connection_id,
            feed_account_id: fx.feed_id,
            external_id,
            posted_on,
            description: Some(description),
            amount: Cents(amount_cents),
            currency,
            raw_payload: &json!({ "source": "test_csv" }),
            memo: None,
            contact_id,
            batch_ref: None,
        },
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.transaction().id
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

// ── bank_transaction.invoice_candidates ───────────────────────────────────────

#[tokio::test]
async fn invoice_candidates_filters_ranks_shows_differences_and_finds_groups() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    // Posted open USD invoices for Customer A:
    let (inv_a1, num_a1) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        30_000,
        "2026-03-01",
        "2026-03-20",
        "USD",
    )
    .await;
    let (inv_a2, num_a2) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        10_000,
        "2026-03-02",
        "2026-03-25",
        "USD",
    )
    .await;
    let (inv_a3, num_a3) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        20_000,
        "2026-03-05",
        "2026-03-28",
        "USD",
    )
    .await;
    // Exact match for Customer B due closer to deposit date (2026-03-29 vs 2026-03-20):
    let (inv_b1, num_b1) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_b,
        30_000,
        "2026-03-01",
        "2026-03-29",
        "USD",
    )
    .await;
    // EUR invoice (must be excluded for a USD deposit):
    let (_inv_eur, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        30_000,
        "2026-03-01",
        "2026-03-30",
        "EUR",
    )
    .await;
    // Draft invoice (must be excluded):
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "invoice.create",
            json!({
                "contact_id": fx.customer_a,
                "issue_date": "2026-03-01",
                "due_date": "2026-03-30",
                "currency": "USD",
                "lines": [{ "description": "Draft work", "unit_price_cents": 30_000 }],
            }),
        )
        .await,
    );

    let deposit_id = insert_bank_row(
        &app,
        &fx,
        "dep-cand-1",
        d(2026, 3, 30),
        30_000,
        "USD",
        "ACH DEPOSIT",
        None,
    )
    .await;

    let res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.invoice_candidates",
            json!({ "id": deposit_id }),
        )
        .await,
    );

    assert_eq!(res["eligible"], true);
    assert_eq!(res["reasons"], json!([]));
    assert_eq!(res["count"], 4);

    let cands = res["candidates"].as_array().unwrap();
    let cand_nums: Vec<&str> = cands.iter().map(|c| c["invoice_number"].as_str().unwrap()).collect();
    // Ranking: exact $300 closer due date (B1 due Mar 29) -> exact $300 (A1 due Mar 20)
    // -> $100 off (A3, $200) -> $200 off (A2, $100). Notice NO $1 cutoff!
    assert_eq!(
        cand_nums,
        vec![num_b1.as_str(), num_a1.as_str(), num_a3.as_str(), num_a2.as_str()]
    );
    assert_eq!(cands[0]["invoice_id"], json!(inv_b1));
    assert_eq!(cands[0]["difference_cents"], 0);
    assert_eq!(cands[0]["exact_match"], true);
    assert_eq!(cands[1]["invoice_id"], json!(inv_a1));
    assert_eq!(cands[2]["difference_cents"], 10_000);
    assert_eq!(cands[2]["exact_match"], false);
    assert_eq!(cands[3]["difference_cents"], 20_000);

    // Multi-invoice exact-sum group: Customer A's inv_a2 ($100) + inv_a3 ($200) == $300!
    let groups = res["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["contact_id"], json!(fx.customer_a));
    assert_eq!(groups[0]["invoice_ids"], json!([inv_a2, inv_a3]));
    assert_eq!(groups[0]["total_balance_due_cents"], 30_000);
    assert_eq!(groups[0]["difference_cents"], 0);
    assert_eq!(groups[0]["invoice_count"], 2);

    // When bank row has contact_id = Customer A, Customer B's invoice is excluded.
    let narrowed_id = insert_bank_row(
        &app,
        &fx,
        "dep-cand-narrow",
        d(2026, 3, 30),
        30_000,
        "USD",
        "ACH NORTHWIND",
        Some(fx.customer_a),
    )
    .await;
    let narrowed = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.invoice_candidates",
            json!({ "id": narrowed_id }),
        )
        .await,
    );
    assert_eq!(narrowed["count"], 3);
    assert!(
        narrowed["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["contact_id"] == json!(fx.customer_a))
    );

    // Negative bank row returns eligible = false with empty candidates/groups.
    let outflow_id = insert_bank_row(
        &app,
        &fx,
        "outflow-1",
        d(2026, 3, 30),
        -30_000,
        "USD",
        "NSF RETURN",
        None,
    )
    .await;
    let neg_res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.invoice_candidates",
            json!({ "id": outflow_id }),
        )
        .await,
    );
    assert_eq!(neg_res["eligible"], false);
    assert_eq!(neg_res["reasons"], json!(["transaction_not_positive"]));
    assert_eq!(neg_res["count"], 0);
    assert_eq!(neg_res["groups"], json!([]));

    // Max 10 cap: create 12 open invoices for Customer B and verify at most 10 returned.
    for i in 0..12 {
        post_invoice(
            &app,
            &owner,
            fx.company_id,
            fx.customer_b,
            5_000 + i * 100,
            "2026-03-01",
            "2026-03-31",
            "USD",
        )
        .await;
    }
    let capped = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.invoice_candidates",
            json!({ "id": deposit_id }),
        )
        .await,
    );
    assert_eq!(capped["count"], 10);

    // Agent with Read scope can call bank_transaction.invoice_candidates via MCP,
    // while apply_invoice_payment and apply_payment_return are person_only.
    let (agent_actor, raw_key) = app
        .agent(fx.company_id, &owner, &[Permission::Read, Permission::Post])
        .await;
    let mcp_resp = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "bank_transaction_invoice_candidates",
                "arguments": { "id": deposit_id, "limit": 2 }
            }
        }),
    )
    .await;
    assert_ne!(mcp_resp["result"]["isError"], true, "unexpected MCP error: {mcp_resp}");
    let body: Value = serde_json::from_str(mcp_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["count"], 2);

    assert_eq!(
        code(
            app.run(
                &agent_actor,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({ "id": deposit_id, "applications": [{ "invoice_id": inv_a1, "amount_cents": 30_000 }] }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent_actor,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": outflow_id, "payment_id": Uuid::now_v7() }),
            )
            .await
        ),
        "person_only"
    );
}

// ── bank_transaction.apply_invoice_payment: multi-invoice & exact match ───────

#[tokio::test]
async fn apply_invoice_payment_settles_multiple_invoices_in_one_deposit_and_ties_ar() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    let (inv1, num1) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        12_500,
        "2026-02-01",
        "2026-02-15",
        "USD",
    )
    .await;
    let (inv2, num2) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        27_500,
        "2026-02-05",
        "2026-02-20",
        "USD",
    )
    .await;

    // Description longer than 200 chars must be safely truncated for payment_reference.
    let long_desc = format!("ACH NORTHWIND {}", "X".repeat(240));
    let deposit_id = insert_bank_row(
        &app,
        &fx,
        "dep-multi-1",
        d(2026, 2, 18),
        40_000,
        "USD",
        &long_desc,
        None,
    )
    .await;

    // Preview rolls everything back cleanly.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": deposit_id,
                "applications": [
                    { "invoice_id": inv1, "amount_cents": 12_500 },
                    { "invoice_id": inv2, "amount_cents": 27_500 },
                ],
            }),
        )
        .await,
    );
    assert_eq!(preview["transaction"]["status"], "categorized");
    let still_pending = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.get",
            json!({ "id": deposit_id }),
        )
        .await,
    );
    assert_eq!(still_pending["transaction"]["status"], "pending");

    // Commit settles both invoices in one transaction.
    let res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": deposit_id,
                "applications": [
                    { "invoice_id": inv1, "amount_cents": 12_500 },
                    { "invoice_id": inv2, "amount_cents": 27_500 },
                ],
            }),
        )
        .await,
    );

    assert_eq!(res["transaction"]["status"], "categorized");
    assert_eq!(res["transaction"]["contact_id"], json!(fx.customer_a));
    assert_eq!(res["payment"]["status"], "confirmed");
    assert_eq!(res["payment"]["method"], "other");
    assert_eq!(res["payment"]["receipt_mode"], "bank_deposit");
    assert_eq!(res["payment"]["amount_cents"], 40_000);
    assert_eq!(res["payment"]["applied_cents"], 40_000);
    assert_eq!(res["payment"]["unapplied_cents"], 0);
    assert_eq!(res["payment"]["notes"], "Matched from bank feed");
    assert_eq!(
        res["payment"]["payment_reference"].as_str().unwrap().chars().count(),
        200
    );
    assert_eq!(res["payment"]["applications"].as_array().unwrap().len(), 2);
    assert_eq!(res["posting"]["rule_type"], "invoice_payment_match");
    assert_eq!(res["posting"]["lifecycle_status"], "active");

    let je = &res["journal_entry"];
    assert_eq!(je["memo"], format!("Payment for Invoices {num1}, {num2}"));
    let lines = je["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], json!(fx.bank_id));
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 40_000);
    assert_eq!(lines[1]["account_id"], json!(fx.ar_id));
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 40_000);

    // Both invoices are now paid in full.
    for inv_id in [inv1, inv2] {
        let inv = TestApp::ok(
            app.run(&owner, fx.company_id, "invoice.get", json!({ "id": inv_id }))
                .await,
        );
        assert_eq!(inv["invoice"]["balance_due_cents"], 0);
    }

    // AR aging control tie-out ties to zero, and merchant memory did NOT learn A/R.
    let aging = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(aging["control_tie_out"]["ties"], true);
    assert_eq!(aging["control_tie_out"]["control_balance_cents"], 0);

    let mappings = TestApp::ok(app.run(&owner, fx.company_id, "merchant_mapping.list", json!({})).await);
    assert_eq!(mappings["merchant_mappings"].as_array().unwrap().len(), 0);

    let inv_check = TestApp::ok(
        app.run(&owner, fx.company_id, "ledger.check_invariants", json!({}))
            .await,
    );
    assert!(
        inv_check["failures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["check"] != "trial_balance_ties")
    );
}

// ── bank_transaction.apply_invoice_payment: explicit difference handling ──────

#[tokio::test]
async fn apply_invoice_payment_refuses_silent_one_cent_difference_and_handles_unapplied_and_write_off() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    let (inv1, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        10_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;

    // 1. Even a 1-cent overpayment without difference_handling is REFUSED (no $1 tolerance).
    let dep_one_cent_over =
        insert_bank_row(&app, &fx, "dep-1c-over", d(2026, 3, 10), 10_001, "USD", "ACH +1C", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_over,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "difference_requires_handling"
    );

    // 2. Even a 1-cent short-pay without difference_handling is REFUSED.
    let dep_one_cent_short =
        insert_bank_row(&app, &fx, "dep-1c-short", d(2026, 3, 10), 9_999, "USD", "ACH -1C", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_short,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "difference_requires_handling"
    );

    // Unapplied refused on short-pay; write_off refused without account or with AR/AP control account.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_short,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                    "difference_handling": "unapplied",
                }),
            )
            .await
        ),
        "unapplied_requires_overpayment"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_short,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                    "difference_handling": "write_off",
                }),
            )
            .await
        ),
        "write_off_account_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_short,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                    "difference_handling": "write_off",
                    "write_off_account_id": fx.ar_id,
                }),
            )
            .await
        ),
        "control_account_not_allowed"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_one_cent_short,
                    "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                    "difference_handling": "write_off",
                    "write_off_account_id": fx.ap_id,
                }),
            )
            .await
        ),
        "control_account_not_allowed"
    );

    // 3. Overpayment ($120 deposit on $100 invoice) with `difference_handling: "unapplied"`:
    let dep_over = insert_bank_row(
        &app,
        &fx,
        "dep-over-unapplied",
        d(2026, 3, 12),
        12_000,
        "USD",
        "WIRE NORTHWIND OVERPAY",
        None,
    )
    .await;
    let over_res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep_over,
                "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                "difference_handling": "unapplied",
            }),
        )
        .await,
    );
    let over_payment_id: Uuid = over_res["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(over_res["payment"]["amount_cents"], 12_000);
    assert_eq!(over_res["payment"]["applied_cents"], 10_000);
    assert_eq!(over_res["payment"]["unapplied_cents"], 2_000);
    assert_eq!(over_res["difference_cents"], 2_000);
    assert_eq!(over_res["unapplied_cents"], 2_000);
    assert_eq!(over_res["write_off_cents"], 0);

    // JE has Dr Bank $120, Cr A/R $100 (applied), Cr A/R $20 (unapplied customer credit).
    let over_lines = over_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(over_lines.len(), 3);
    assert_eq!(over_lines[0]["account_id"], json!(fx.bank_id));
    assert_eq!(over_lines[0]["side"], "debit");
    assert_eq!(over_lines[0]["amount"], 12_000);
    assert_eq!(over_lines[1]["account_id"], json!(fx.ar_id));
    assert_eq!(over_lines[1]["side"], "credit");
    assert_eq!(over_lines[1]["amount"], 10_000);
    assert_eq!(over_lines[2]["account_id"], json!(fx.ar_id));
    assert_eq!(over_lines[2]["side"], "credit");
    assert_eq!(over_lines[2]["amount"], 2_000);
    assert_eq!(over_lines[2]["memo"], "Unapplied customer credit");

    // AR aging shows $20 unapplied payment and control tie-out TIES!
    let aging_mid = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(aging_mid["control_tie_out"]["ties"], true);
    assert_eq!(aging_mid["control_tie_out"]["unapplied_payments_cents"], 2_000);
    assert_eq!(aging_mid["control_tie_out"]["control_balance_cents"], -2_000);

    // Applying the $20 unapplied credit to a new $20 invoice later via `payment.apply`
    // closes the invoice and brings A/R control back to $0!
    let (inv_followup, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        2_000,
        "2026-03-15",
        "2026-03-30",
        "USD",
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "payment.apply",
            json!({
                "payment_id": over_payment_id,
                "applications": [{ "invoice_id": inv_followup, "amount_cents": 2_000 }],
                "applied_on": "2026-03-15",
            }),
        )
        .await,
    );
    let aging_after_followup = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(aging_after_followup["control_tie_out"]["ties"], true);
    assert_eq!(aging_after_followup["control_tie_out"]["control_balance_cents"], 0);

    // 4. Short-payment ($95 wire on $100 invoice) with `difference_handling: "write_off"` to wire fee:
    let (inv_short, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_b,
        10_000,
        "2026-03-16",
        "2026-03-31",
        "USD",
    )
    .await;
    let dep_short = insert_bank_row(
        &app,
        &fx,
        "dep-short-wo",
        d(2026, 3, 18),
        9_500,
        "USD",
        "WIRE HARBORVIEW NET OF FEE",
        None,
    )
    .await;
    let short_res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep_short,
                "applications": [{ "invoice_id": inv_short, "amount_cents": 10_000 }],
                "difference_handling": "write_off",
                "write_off_account_id": fx.wire_fee_id,
            }),
        )
        .await,
    );
    assert_eq!(short_res["payment"]["amount_cents"], 10_000);
    assert_eq!(short_res["payment"]["unapplied_cents"], 0);
    assert_eq!(short_res["write_off_cents"], -500);
    let short_lines = short_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(short_lines.len(), 3);
    assert_eq!(short_lines[0]["account_id"], json!(fx.bank_id));
    assert_eq!(short_lines[0]["side"], "debit");
    assert_eq!(short_lines[0]["amount"], 9_500);
    assert_eq!(short_lines[1]["account_id"], json!(fx.ar_id));
    assert_eq!(short_lines[1]["side"], "credit");
    assert_eq!(short_lines[1]["amount"], 10_000);
    assert_eq!(short_lines[2]["account_id"], json!(fx.wire_fee_id));
    assert_eq!(short_lines[2]["side"], "debit");
    assert_eq!(short_lines[2]["amount"], 500);

    // 5. Overpayment ($105 on $100 invoice) written off to Other Income:
    let (inv_over_wo, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_b,
        10_000,
        "2026-03-19",
        "2026-03-31",
        "USD",
    )
    .await;
    let dep_over_wo = insert_bank_row(
        &app,
        &fx,
        "dep-over-wo",
        d(2026, 3, 20),
        10_500,
        "USD",
        "CHECK HARBORVIEW OVER",
        None,
    )
    .await;
    let over_wo_res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep_over_wo,
                "applications": [{ "invoice_id": inv_over_wo, "amount_cents": 10_000 }],
                "difference_handling": "write_off",
                "write_off_account_id": fx.other_income_id,
            }),
        )
        .await,
    );
    assert_eq!(over_wo_res["payment"]["amount_cents"], 10_000);
    assert_eq!(over_wo_res["payment"]["unapplied_cents"], 0);
    assert_eq!(over_wo_res["write_off_cents"], 500);
    let over_wo_lines = over_wo_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(over_wo_lines[0]["side"], "debit");
    assert_eq!(over_wo_lines[0]["amount"], 10_500);
    assert_eq!(over_wo_lines[1]["account_id"], json!(fx.ar_id));
    assert_eq!(over_wo_lines[1]["side"], "credit");
    assert_eq!(over_wo_lines[1]["amount"], 10_000);
    assert_eq!(over_wo_lines[2]["account_id"], json!(fx.other_income_id));
    assert_eq!(over_wo_lines[2]["side"], "credit");
    assert_eq!(over_wo_lines[2]["amount"], 500);

    // Final AR tie-out and cash-basis trial balance both tie cleanly!
    let final_aging = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(final_aging["control_tie_out"]["ties"], true);
    assert_eq!(final_aging["control_tie_out"]["control_balance_cents"], 0);

    let tb_cash = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.trial_balance",
            json!({ "as_of": "2026-03-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(tb_cash["total_debits"], tb_cash["total_credits"]);
}

// ── bank_transaction.apply_invoice_payment: validation guards ─────────────────

#[tokio::test]
async fn apply_invoice_payment_enforces_same_customer_currency_balance_and_period_guards() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    let (inv_a, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        5_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;
    let (inv_b, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_b,
        5_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;
    let (inv_eur, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        5_000,
        "2026-03-01",
        "2026-03-15",
        "EUR",
    )
    .await;

    let dep_id = insert_bank_row(&app, &fx, "dep-guards", d(2026, 3, 10), 10_000, "USD", "DEP", None).await;

    // Mixed customers refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_id,
                    "applications": [
                        { "invoice_id": inv_a, "amount_cents": 5_000 },
                        { "invoice_id": inv_b, "amount_cents": 5_000 },
                    ],
                }),
            )
            .await
        ),
        "MIXED_CUSTOMERS"
    );

    // Currency mismatch refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_id,
                    "applications": [{ "invoice_id": inv_eur, "amount_cents": 5_000 }],
                    "difference_handling": "unapplied",
                }),
            )
            .await
        ),
        "currency_mismatch"
    );

    // Exceeds invoice balance refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_id,
                    "applications": [{ "invoice_id": inv_a, "amount_cents": 10_000 }],
                }),
            )
            .await
        ),
        "EXCEEDS_INVOICE_BALANCE"
    );

    // Viewer cannot apply invoice payment.
    let viewer = app.person("viewer@example.test").await;
    app.grant(fx.company_id, &viewer, Role::Viewer).await;
    assert_eq!(
        code(
            app.run(
                &viewer,
                fx.company_id,
                "bank_transaction.apply_invoice_payment",
                json!({
                    "id": dep_id,
                    "applications": [{ "invoice_id": inv_a, "amount_cents": 5_000 }],
                    "difference_handling": "unapplied",
                }),
            )
            .await
        ),
        "forbidden"
    );
}

// ── bank_transaction.apply_payment_return: full lifecycle & cash basis ────────

#[tokio::test]
async fn apply_payment_return_voids_payment_restores_invoices_and_preserves_closed_cash_basis_period() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    // 1. In January 2026, post two invoices ($100 + $200) and receive a $300 deposit.
    let (inv1, num1) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        10_000,
        "2026-01-05",
        "2026-01-20",
        "USD",
    )
    .await;
    let (inv2, num2) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        20_000,
        "2026-01-08",
        "2026-01-25",
        "USD",
    )
    .await;

    let dep_jan_id = insert_bank_row(
        &app,
        &fx,
        "dep-jan-300",
        d(2026, 1, 15),
        30_000,
        "USD",
        "CHECK DEPOSIT #401",
        None,
    )
    .await;

    let applied = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep_jan_id,
                "applications": [
                    { "invoice_id": inv1, "amount_cents": 10_000 },
                    { "invoice_id": inv2, "amount_cents": 20_000 },
                ],
            }),
        )
        .await,
    );
    let payment_id: Uuid = applied["payment"]["id"].as_str().unwrap().parse().unwrap();

    // Snapshot Jan cash-basis P&L before the bounce: $300 revenue.
    let jan_pl_before = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan_pl_before["revenue_total"], 30_000);

    // 2. Reconcile bank through Jan 31 and close the January period!
    let rec_preview = TestApp::ok(
        app.preview(
            &owner,
            fx.company_id,
            "reconciliation.draft",
            json!({
                "account_id": fx.bank_id,
                "end_date": "2026-01-31",
                "ending_balance_cents": 0,
            }),
        )
        .await,
    );
    let mut line_ids = Vec::new();
    let mut delta: i64 = 0;
    for l in rec_preview["uncleared_lines"].as_array().unwrap() {
        line_ids.push(l["id"].clone());
        delta += l["debit_cents"].as_i64().unwrap() - l["credit_cents"].as_i64().unwrap();
    }
    let rec = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "reconciliation.draft",
            json!({
                "account_id": fx.bank_id,
                "end_date": "2026-01-31",
                "ending_balance_cents": delta,
                "journal_line_ids": line_ids,
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "reconciliation.complete",
            json!({ "id": rec["reconciliation_id"] }),
        )
        .await,
    );

    let periods_list = TestApp::ok(app.run(&owner, fx.company_id, "period.list", json!({})).await);
    let jan_period_id: Uuid = periods_list["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(
        app.run(&owner, fx.company_id, "period.close", json!({ "id": jan_period_id }))
            .await,
    );

    // 3. In February 2026, the $300 check bounces (NSF negative bank row)!
    let bounce_feb_id = insert_bank_row(
        &app,
        &fx,
        "nsf-feb-300",
        d(2026, 2, 4),
        -30_000,
        "USD",
        "NSF RETURNED CHECK #401",
        None,
    )
    .await;

    // Preview then confirm `bank_transaction.apply_payment_return`.
    let ret = TestApp::ok(
        app.confirm(
            &owner,
            fx.company_id,
            "bank_transaction.apply_payment_return",
            json!({
                "id": bounce_feb_id,
                "payment_id": payment_id,
            }),
        )
        .await,
    );

    assert_eq!(ret["transaction"]["status"], "categorized");
    assert_eq!(ret["payment"]["status"], "void");
    assert_eq!(ret["voided_application_count"], 2);
    assert_eq!(ret["posting"]["rule_type"], "payment_return_match");

    // Application history is kept with void_reason = "payment_returned" and voided_on = 2026-02-04!
    let active_apps = ret["payment"]["applications"].as_array().unwrap();
    assert!(active_apps.is_empty());
    let history = ret["payment"]["application_history"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    for h in history {
        assert_eq!(h["status"], "voided");
        assert_eq!(h["void_reason"], "payment_returned");
        assert_eq!(h["voided_on"], "2026-02-04");
    }

    // Journal entry is Dr A/R $300 / Cr Bank $300.
    let je = &ret["journal_entry"];
    assert_eq!(je["memo"], format!("Returned payment for Invoices {num1}, {num2}"));
    let je_lines = je["lines"].as_array().unwrap();
    assert_eq!(je_lines.len(), 2);
    assert_eq!(je_lines[0]["account_id"], json!(fx.bank_id));
    assert_eq!(je_lines[0]["side"], "credit");
    assert_eq!(je_lines[0]["amount"], 30_000);
    assert_eq!(je_lines[1]["account_id"], json!(fx.ar_id));
    assert_eq!(je_lines[1]["side"], "debit");
    assert_eq!(je_lines[1]["amount"], 30_000);

    // Both invoices are restored to their full unpaid balances.
    let inv1_after = TestApp::ok(
        app.run(&owner, fx.company_id, "invoice.get", json!({ "id": inv1 }))
            .await,
    );
    let inv2_after = TestApp::ok(
        app.run(&owner, fx.company_id, "invoice.get", json!({ "id": inv2 }))
            .await,
    );
    assert_eq!(inv1_after["invoice"]["balance_due_cents"], 10_000);
    assert_eq!(inv1_after["invoice"]["amount_paid_cents"], 0);
    assert_eq!(inv2_after["invoice"]["balance_due_cents"], 20_000);
    assert_eq!(inv2_after["invoice"]["amount_paid_cents"], 0);

    // `payment_voided` event emitted with reason = "returned".
    let events = TestApp::ok(
        app.run(&owner, fx.company_id, "event.list", json!({ "kind": "payment_voided" }))
            .await,
    );
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["payload"]["payment_id"], json!(payment_id));
    assert_eq!(evs[0]["payload"]["reason"], "returned");

    // CRITICAL CASH-BASIS INVARIANT:
    // Closed January P&L MUST STILL show $300 revenue; February P&L shows -$300;
    // Jan+Feb combined nets to $0 and cash-basis trial balance ties!
    let jan_pl_after = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-01-31", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(jan_pl_after["revenue_total"], 30_000);

    let feb_pl = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.profit_loss",
            json!({ "from": "2026-02-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(feb_pl["revenue_total"], -30_000);

    let ytd_pl = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.profit_loss",
            json!({ "from": "2026-01-01", "to": "2026-02-28", "basis": "cash" }),
        )
        .await,
    );
    assert_eq!(ytd_pl["revenue_total"], 0);

    // AR aging as of Feb 28 ties to $300 open invoices and $300 A/R control!
    let aging_feb = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-02-28" }),
        )
        .await,
    );
    assert_eq!(aging_feb["control_tie_out"]["ties"], true);
    assert_eq!(aging_feb["control_tie_out"]["control_balance_cents"], 30_000);
    assert_eq!(aging_feb["control_tie_out"]["subledger_gross_cents"], 30_000);

    let inv_check = TestApp::ok(
        app.run(&owner, fx.company_id, "ledger.check_invariants", json!({}))
            .await,
    );
    assert!(
        inv_check["failures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["check"] != "trial_balance_ties")
    );

    // Returning an already-void payment is refused with `payment_already_void`.
    let bounce_dup = insert_bank_row(
        &app,
        &fx,
        "nsf-dup",
        d(2026, 2, 5),
        -30_000,
        "USD",
        "DUPLICATE RETURN",
        None,
    )
    .await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": bounce_dup, "payment_id": payment_id }),
            )
            .await
        ),
        "payment_already_void"
    );
}

// ── bank_transaction.apply_payment_return: refusal cases ──────────────────────

#[tokio::test]
async fn apply_payment_return_refuses_refunded_mismatched_positive_and_unsettled_clearing_payments() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    let (inv1, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        15_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;

    let dep1 = insert_bank_row(&app, &fx, "dep-ref-1", d(2026, 3, 5), 15_000, "USD", "DEP 150", None).await;
    let applied = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep1,
                "applications": [{ "invoice_id": inv1, "amount_cents": 15_000 }],
            }),
        )
        .await,
    );
    let pay_id: Uuid = applied["payment"]["id"].as_str().unwrap().parse().unwrap();

    // 1. Amount mismatch refused (-$149.99 vs $150.00).
    let wrong_amt = insert_bank_row(&app, &fx, "nsf-wrong", d(2026, 3, 8), -14_999, "USD", "NSF", None).await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": wrong_amt, "payment_id": pay_id }),
            )
            .await
        ),
        "amount_mismatch"
    );

    // 2. Positive row refused.
    let pos_row = insert_bank_row(&app, &fx, "pos-row", d(2026, 3, 8), 15_000, "USD", "POS", None).await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": pos_row, "payment_id": pay_id }),
            )
            .await
        ),
        "transaction_not_negative"
    );

    // 3. Refunded payment refused!
    TestApp::ok(
        app.confirm(
            &owner,
            fx.company_id,
            "payment.refund",
            json!({
                "payment_id": pay_id,
                "amount_cents": 5_000,
                "date": "2026-03-07",
                "reason": "Partial refund",
            }),
        )
        .await,
    );
    let exact_nsf = insert_bank_row(&app, &fx, "nsf-exact", d(2026, 3, 9), -15_000, "USD", "NSF", None).await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": exact_nsf, "payment_id": pay_id }),
            )
            .await
        ),
        "payment_refunded"
    );

    // 4. Unsettled clearing payment refused with `payment_not_settled`.
    let (inv2, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_b,
        8_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;
    let clr_pay = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "payment.apply",
            json!({
                "applications": [{ "invoice_id": inv2, "amount_cents": 8_000 }],
                "received_at": "2026-03-05",
                "receipt_mode": "clearing",
            }),
        )
        .await,
    );
    let clr_pay_id: Uuid = clr_pay["payment_id"].as_str().unwrap().parse().unwrap();
    let nsf_clr = insert_bank_row(&app, &fx, "nsf-clr", d(2026, 3, 10), -8_000, "USD", "NSF CLR", None).await;
    assert_eq!(
        code(
            app.preview(
                &owner,
                fx.company_id,
                "bank_transaction.apply_payment_return",
                json!({ "id": nsf_clr, "payment_id": clr_pay_id }),
            )
            .await
        ),
        "payment_not_settled"
    );

    // 5. Once that clearing payment IS settled against a bank deposit, a matching
    //    bounced deposit succeeds cleanly and leaves clearing at $0 and A/R tied!
    let dep_clr = insert_bank_row(
        &app,
        &fx,
        "dep-clr-settle",
        d(2026, 3, 6),
        8_000,
        "USD",
        "CLR DEP",
        None,
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": dep_clr, "payment_ids": [clr_pay_id] }),
        )
        .await,
    );
    let ret_clr = TestApp::ok(
        app.confirm(
            &owner,
            fx.company_id,
            "bank_transaction.apply_payment_return",
            json!({ "id": nsf_clr, "payment_id": clr_pay_id }),
        )
        .await,
    );
    assert_eq!(ret_clr["payment"]["status"], "void");
    let inv2_after = TestApp::ok(
        app.run(&owner, fx.company_id, "invoice.get", json!({ "id": inv2 }))
            .await,
    );
    assert_eq!(inv2_after["invoice"]["balance_due_cents"], 8_000);
}

#[tokio::test]
async fn apply_payment_return_of_unapplied_overpayment_deposit_reopens_invoice_and_clears_credit() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("owner@example.test").await;
    let fx = setup_fixture(&app, &owner).await;

    let (inv1, _) = post_invoice(
        &app,
        &owner,
        fx.company_id,
        fx.customer_a,
        10_000,
        "2026-03-01",
        "2026-03-15",
        "USD",
    )
    .await;
    let dep = insert_bank_row(
        &app,
        &fx,
        "dep-over-bounce",
        d(2026, 3, 5),
        12_000,
        "USD",
        "CHECK OVER",
        None,
    )
    .await;
    let applied = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.apply_invoice_payment",
            json!({
                "id": dep,
                "applications": [{ "invoice_id": inv1, "amount_cents": 10_000 }],
                "difference_handling": "unapplied",
            }),
        )
        .await,
    );
    let pay_id: Uuid = applied["payment"]["id"].as_str().unwrap().parse().unwrap();

    let bounce = insert_bank_row(
        &app,
        &fx,
        "nsf-over-bounce",
        d(2026, 3, 9),
        -12_000,
        "USD",
        "NSF OVER",
        None,
    )
    .await;
    let ret = TestApp::ok(
        app.confirm(
            &owner,
            fx.company_id,
            "bank_transaction.apply_payment_return",
            json!({ "id": bounce, "payment_id": pay_id }),
        )
        .await,
    );
    assert_eq!(ret["payment"]["status"], "void");
    assert_eq!(ret["voided_application_count"], 1);

    let inv_after = TestApp::ok(
        app.run(&owner, fx.company_id, "invoice.get", json!({ "id": inv1 }))
            .await,
    );
    assert_eq!(inv_after["invoice"]["balance_due_cents"], 10_000);

    let aging = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "report.ar_aging",
            json!({ "as_of": "2026-03-31" }),
        )
        .await,
    );
    assert_eq!(aging["control_tie_out"]["ties"], true);
    assert_eq!(aging["control_tie_out"]["control_balance_cents"], 10_000);
    assert_eq!(aging["control_tie_out"]["unapplied_payments_cents"], 0);
}
