//! Integration tests for payment clearing (undeposited funds) settlement
//! (issue #58), porting:
//! - `spec/services/books/clearing/settle_spec.rb`
//! - `spec/requests/api/v1/books/agent_clearing_spec.rb`
//! - `spec/services/books/autopilot_spec.rb` (clearing settlement phase)

mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invariants::CHECK_CLEARING_COMES_BACK_TO_ZERO;
use visibooks_domain::ledger::Side;
use visibooks_domain::permissions::Permission;
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::{clearing as store_clearing, reports};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

struct ClearingFixture {
    company_id: Uuid,
    customer_id: Uuid,
    bank_id: Uuid,
    clearing_id: Uuid,
    fees_id: Uuid,
    connection_id: Uuid,
    feed_id: Uuid,
}

async fn setup_fixture(app: &TestApp, owner: &Actor) -> ClearingFixture {
    let company_id = app.company(owner).await;
    app.open_books(owner, company_id, "2026-01-01").await;

    let bank = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1005", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
        )
        .await,
    );
    let bank_id = Uuid::parse_str(bank["account"]["id"].as_str().unwrap()).unwrap();

    let clearing = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1150", "name": "Undeposited Funds", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let clearing_id = Uuid::parse_str(clearing["account"]["id"].as_str().unwrap()).unwrap();

    let ar = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();

    let rev = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "4000", "name": "Service Revenue", "account_type": "revenue", "sub_type": "income" }),
        )
        .await,
    );
    let rev_id = Uuid::parse_str(rev["account"]["id"].as_str().unwrap()).unwrap();

    let fees = TestApp::ok(
        app.run(
            owner,
            company_id,
            "account.create",
            json!({ "number": "6100", "name": "Payment Processing Fees", "account_type": "expense" }),
        )
        .await,
    );
    let fees_id = Uuid::parse_str(fees["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            company_id,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": rev_id,
                "payment_clearing_account_id": clearing_id,
            }),
        )
        .await,
    );

    let customer = TestApp::ok(
        app.run(
            owner,
            company_id,
            "contact.create",
            json!({ "name": "Acme Customer", "contact_type": "customer" }),
        )
        .await,
    );
    let customer_id = Uuid::parse_str(customer["contact"]["id"].as_str().unwrap()).unwrap();

    let conn = TestApp::ok(
        app.run(
            owner,
            company_id,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [bank_id] }),
        )
        .await,
    );
    let connection_id = Uuid::parse_str(conn["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    ClearingFixture {
        company_id,
        customer_id,
        bank_id,
        clearing_id,
        fees_id,
        connection_id,
        feed_id,
    }
}

async fn post_invoice(
    app: &TestApp,
    owner: &Actor,
    company_id: Uuid,
    contact_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company_id,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": issue_date,
                "due_date": "2026-04-30",
                "lines": [{
                    "description": "Consulting",
                    "quantity": "1",
                    "unit_price_cents": amount_cents,
                }]
            }),
        )
        .await,
    );
    let inv_id = Uuid::parse_str(created["invoice"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(owner, company_id, "invoice.post", json!({ "id": inv_id }))
            .await,
    );
    inv_id
}

async fn synced_receipt(
    app: &TestApp,
    owner: &Actor,
    fx: &ClearingFixture,
    contact_id: Uuid,
    amount_cents: i64,
    received_at: &str,
    fee_cents: i64,
) -> Uuid {
    let inv_id = post_invoice(app, owner, fx.company_id, contact_id, amount_cents, "2026-03-20").await;

    let mut rec_input = json!({
        "contact_id": contact_id,
        "received_at": received_at,
        "amount_cents": amount_cents,
        "status": "confirmed",
        "receipt_mode": "clearing",
    });
    if fee_cents > 0 {
        rec_input["fee_cents"] = json!(fee_cents);
        rec_input["fee_account_id"] = json!(fx.fees_id);
    }

    let rec = TestApp::ok(app.run(owner, fx.company_id, "payment.record", rec_input).await);
    let pay_id = Uuid::parse_str(rec["payment"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            fx.company_id,
            "payment.apply",
            json!({
                "payment_id": pay_id,
                "applications": [{ "invoice_id": inv_id, "amount_cents": amount_cents }],
            }),
        )
        .await,
    );
    pay_id
}

async fn insert_bank_row(
    app: &TestApp,
    fx: &ClearingFixture,
    external_id: &str,
    amount_cents: i64,
    posted_on: NaiveDate,
    description: &str,
    contact_id: Option<Uuid>,
) -> Uuid {
    let mut tx = app.store.begin(fx.company_id).await.unwrap();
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
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
}

async fn account_net_debit(app: &TestApp, company_id: Uuid, account_id: Uuid) -> i64 {
    let mut tx = app.store.begin(company_id).await.unwrap();
    let lines = reports::posted_lines_as_of(&mut tx, d(9999, 12, 31), None)
        .await
        .unwrap();
    let mut total = 0i64;
    for l in lines {
        if l.account_id == account_id {
            match l.side {
                Side::Debit => total += l.amount.0,
                Side::Credit => total -= l.amount.0,
            }
        }
    }
    total
}

async fn mcp_call(app: &TestApp, bearer: &str, body: Value) -> Value {
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

// ── Ported from spec/services/books/clearing/settle_spec.rb ──────────────────

#[tokio::test]
async fn deposit_settles_single_and_multi_receipts_and_prevents_double_settle() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    // Single receipt: clearing goes 120_000 -> 0, bank goes 0 -> 120_000.
    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 120_000, "2026-04-01", 0).await;
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 120_000);

    let txn = insert_bank_row(&app, &fx, "dep-1", 120_000, d(2026, 4, 3), "ACH CREDIT", None).await;

    // Preview rolls back cleanly without changing DB state.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn, "payment_ids": [payment] }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["settled"], true);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 120_000);

    // Commit settles it.
    let settled = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn, "payment_ids": [payment] }),
        )
        .await,
    );
    assert_eq!(settled["settled"], true);
    assert!(settled["journal_entry_id"].is_string());
    assert_eq!(settled["transaction"]["status"], "categorized");
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.bank_id).await, 120_000);

    // Cannot settle the same payment a second time.
    let txn2 = insert_bank_row(&app, &fx, "dep-2", 120_000, d(2026, 4, 4), "ACH CREDIT", None).await;
    let second = app
        .run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn2, "payment_ids": [payment] }),
        )
        .await;
    assert_eq!(code(second), "payment_already_settled");
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);

    // Multiple receipts settled together by one deposit.
    let p1 = synced_receipt(&app, &owner, &fx, fx.customer_id, 50_000, "2026-04-05", 0).await;
    let p2 = synced_receipt(&app, &owner, &fx, fx.customer_id, 70_000, "2026-04-05", 0).await;
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 120_000);

    let batch_txn = insert_bank_row(&app, &fx, "dep-batch", 120_000, d(2026, 4, 6), "ACH BATCH", None).await;
    let res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": batch_txn, "payment_ids": [p1, p2] }),
        )
        .await,
    );
    assert_eq!(res["settlements"].as_array().unwrap().len(), 2);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.bank_id).await, 240_000);
}

#[tokio::test]
async fn settle_refusals_amount_mismatch_non_clearing_direction_and_cross_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    // 1. Amount mismatch refused.
    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 120_000, "2026-04-01", 0).await;
    let wrong_amt = insert_bank_row(&app, &fx, "wrong-amt", 100_000, d(2026, 4, 3), "ACH", None).await;
    let err = app
        .run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": wrong_amt, "payment_ids": [payment] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "amount_mismatch");
    assert!(err.to_string().contains("but the transaction is"));
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 120_000);

    // 2. Payment that never went through clearing (bank_deposit) is refused.
    let inv = post_invoice(&app, &owner, fx.company_id, fx.customer_id, 40_000, "2026-03-20").await;
    let bank_pay = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "payment.apply",
            json!({
                "contact_id": fx.customer_id,
                "received_at": "2026-04-01",
                "receipt_mode": "bank_deposit",
                "applications": [{ "invoice_id": inv, "amount_cents": 40_000 }],
            }),
        )
        .await,
    );
    let bank_pay_id = Uuid::parse_str(bank_pay["payment"]["id"].as_str().unwrap()).unwrap();
    let row_40 = insert_bank_row(&app, &fx, "row-40", 40_000, d(2026, 4, 3), "ACH", None).await;
    let err = app
        .run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": row_40, "payment_ids": [bank_pay_id] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "payment_not_in_clearing");
    assert!(err.to_string().contains("nothing to settle"));

    // 3. Wrong direction: customer payment against outflow, and explicit vendor kind against inflow.
    let outflow = insert_bank_row(&app, &fx, "out-120", -120_000, d(2026, 4, 3), "ACH DEBIT", None).await;
    let err_out = app
        .run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [payment] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_out.code(), "wrong_payment_direction");
    assert!(err_out.to_string().contains("money leaving settles vendor payments"));

    let err_in = app
        .run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({
                "imported_transaction_id": wrong_amt,
                "payment_ids": [payment],
                "payment_kind": "vendor",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_in.code(), "wrong_payment_direction");
    assert!(err_in.to_string().contains("money arriving settles customer payments"));

    // 4. Payment belonging to another company is hidden by RLS -> not_found.
    let stranger = app.person("Stranger").await;
    let other_fx = setup_fixture(&app, &stranger).await;
    let other_pay = synced_receipt(
        &app,
        &stranger,
        &other_fx,
        other_fx.customer_id,
        120_000,
        "2026-04-01",
        0,
    )
    .await;
    let row_120 = insert_bank_row(&app, &fx, "row-120", 120_000, d(2026, 4, 3), "ACH", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "clearing.settle",
                json!({ "imported_transaction_id": row_120, "payment_ids": [other_pay] }),
            )
            .await
        ),
        "not_found"
    );

    // 5. Empty and duplicate payment_ids refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "clearing.settle",
                json!({ "imported_transaction_id": row_120, "payment_ids": [] }),
            )
            .await
        ),
        "no_payments"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                fx.company_id,
                "clearing.settle",
                json!({ "imported_transaction_id": row_120, "payment_ids": [payment, payment] }),
            )
            .await
        ),
        "duplicate_payment"
    );
}

#[tokio::test]
async fn invariant_warns_then_escalates_after_30_days_and_clears_after_settlement() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 120_000, "2026-04-01", 0).await;

    // 10 days later -> warning.
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 11, 12, 0, 0).unwrap());
    let inv_warn = TestApp::ok(app.run(&owner, fx.company_id, "ledger.check_invariants", empty()).await);
    let f = inv_warn["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_CLEARING_COMES_BACK_TO_ZERO)
        .expect("clearing invariant should report unsettled clearing");
    assert_eq!(f["severity"], "warning");
    assert_eq!(f["evidence"]["balance_minor"], 120_000);
    assert_eq!(f["evidence"]["awaiting_settlement"]["customer payments"], 1);
    assert_eq!(f["evidence"]["oldest_age_days"], 10);

    // 35 days later -> critical.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 6, 12, 0, 0).unwrap());
    let inv_crit = TestApp::ok(app.run(&owner, fx.company_id, "ledger.check_invariants", empty()).await);
    let fc = inv_crit["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_CLEARING_COMES_BACK_TO_ZERO)
        .expect("clearing invariant should escalate to critical after 30 days");
    assert_eq!(fc["severity"], "critical");
    assert_eq!(fc["evidence"]["oldest_age_days"], 35);
    assert_eq!(inv_crit["ok"], false);

    // Once the deposit settles, the invariant passes cleanly.
    let txn = insert_bank_row(&app, &fx, "dep-settle", 120_000, d(2026, 4, 3), "ACH", None).await;
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn, "payment_ids": [payment] }),
        )
        .await,
    );
    let inv_clean = TestApp::ok(app.run(&owner, fx.company_id, "ledger.check_invariants", empty()).await);
    assert!(
        inv_clean["failures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["check"] != CHECK_CLEARING_COMES_BACK_TO_ZERO)
    );
    assert!(
        inv_clean["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_CLEARING_COMES_BACK_TO_ZERO))
    );
}

#[tokio::test]
async fn candidates_scoring_inbox_clearing_match_and_empty_after_settlement() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    let wanted = synced_receipt(&app, &owner, &fx, fx.customer_id, 120_000, "2026-04-01", 0).await;
    let _other = synced_receipt(&app, &owner, &fx, fx.customer_id, 33_000, "2026-04-01", 0).await;

    let txn = insert_bank_row(
        &app,
        &fx,
        "cand-1",
        120_000,
        d(2026, 4, 3),
        "ACH CREDIT",
        Some(fx.customer_id),
    )
    .await;

    let res = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.candidates",
            json!({ "imported_transaction_id": txn }),
        )
        .await,
    );
    let candidates = res["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["payment_id"], wanted.to_string());
    assert_eq!(candidates[0]["clearing_amount_cents"], 120_000);
    assert_eq!(candidates[0]["clearing_amount_minor"], 120_000);
    assert_eq!(candidates[0]["payment_type"], "payment");

    // Inbox `bank_transaction.suggestions` includes `clearing_match`.
    let sugg = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "bank_transaction.suggestions",
            json!({ "ids": [txn] }),
        )
        .await,
    );
    assert_eq!(
        sugg["suggestions"][txn.to_string()]["clearing_match"]["payment_id"],
        wanted.to_string()
    );
    assert_eq!(
        sugg["suggestions"][txn.to_string()]["clearing_match"]["amount_cents"],
        120_000
    );

    // After settling `wanted`, a new 120_000 row no longer sees `wanted` as a candidate.
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn, "payment_ids": [wanted] }),
        )
        .await,
    );
    let txn_next = insert_bank_row(&app, &fx, "cand-2", 120_000, d(2026, 4, 4), "ACH CREDIT", None).await;
    let after = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.candidates",
            json!({ "imported_transaction_id": txn_next }),
        )
        .await,
    );
    assert!(
        after["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["payment_id"] != wanted.to_string())
    );
}

// ── Ported from spec/requests/api/v1/books/agent_clearing_spec.rb ────────────

#[tokio::test]
async fn mcp_agent_clearing_candidates_groups_and_settle() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;
    let (_agent, key) = app
        .agent(fx.company_id, &owner, &[Permission::Read, Permission::Post])
        .await;
    let (_ro_agent, ro_key) = app.agent(fx.company_id, &owner, &[Permission::Read]).await;

    // tools/list advertises both verbs for Read+Post, and only get_clearing_candidates for Read-only.
    let tools = mcp_call(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"get_clearing_candidates"));
    assert!(names.contains(&"settle_clearing"));

    let ro_tools = mcp_call(
        &app,
        &ro_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let ro_names: Vec<&str> = ro_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(ro_names.contains(&"get_clearing_candidates"));
    assert!(!ro_names.contains(&"settle_clearing"));

    // 1. Single candidate + settle via Rails MCP verb names (`transaction_id`, `payment_ids`).
    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 120_000, "2026-04-01", 0).await;
    let txn = insert_bank_row(&app, &fx, "mcp-1", 120_000, d(2026, 4, 3), "ACH", None).await;

    let cand_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_clearing_candidates",
                "arguments": { "transaction_id": txn }
            }
        }),
    )
    .await;
    let cand = &cand_res["result"]["structuredContent"]["candidates"][0];
    assert_eq!(cand["payment_id"], payment.to_string());
    assert_eq!(cand["payment_type"], "payment");
    assert_eq!(cand["clearing_amount_minor"], 120_000);

    // Amount mismatch error message over MCP.
    let mismatch_txn = insert_bank_row(&app, &fx, "mcp-bad", 99_000, d(2026, 4, 3), "ACH", None).await;
    let bad_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "settle_clearing",
                "arguments": { "transaction_id": mismatch_txn, "payment_ids": [payment] }
            }
        }),
    )
    .await;
    assert_eq!(bad_res["result"]["isError"], true);
    assert!(
        bad_res["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("but the transaction is")
    );

    // Unknown payment id -> not_found.
    let not_found_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "settle_clearing",
                "arguments": { "transaction_id": txn, "payment_ids": [Uuid::now_v7()] }
            }
        }),
    )
    .await;
    assert_eq!(not_found_res["result"]["isError"], true);
    assert!(
        not_found_res["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not_found")
    );

    // Settle via MCP.
    let settle_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "settle_clearing",
                "arguments": { "transaction_id": txn, "payment_ids": [payment] }
            }
        }),
    )
    .await;
    let body = &settle_res["result"]["structuredContent"];
    assert_eq!(body["settled"], true);
    assert!(body["journal_entry_id"].is_string());
    assert_eq!(body["transaction"]["status"], "categorized");

    // 2. One check paying four work orders on 2026-05-21, deposited 2026-08-21 (92 days later).
    let other_customer = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "contact.create",
            json!({ "name": "Other Customer", "contact_type": "customer" }),
        )
        .await,
    );
    let other_customer_id = Uuid::parse_str(other_customer["contact"]["id"].as_str().unwrap()).unwrap();

    let mut check_ids = Vec::new();
    for amt in [81_972, 44_649, 38_907, 29_007] {
        check_ids.push(synced_receipt(&app, &owner, &fx, fx.customer_id, amt, "2026-05-21", 0).await);
    }
    let _other_cust_pay = synced_receipt(&app, &owner, &fx, other_customer_id, 10_000, "2026-05-21", 0).await;

    let dep_check = insert_bank_row(&app, &fx, "chk-dep", 194_535, d(2026, 8, 21), "CHECK DEPOSIT", None).await;
    let grp_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "get_clearing_candidates",
                "arguments": { "transaction_id": dep_check }
            }
        }),
    )
    .await;
    let group = &grp_res["result"]["structuredContent"]["groups"][0];
    let mut returned_ids: Vec<String> = group["payment_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    returned_ids.sort();
    let mut expected_ids: Vec<String> = check_ids.iter().map(ToString::to_string).collect();
    expected_ids.sort();
    assert_eq!(returned_ids, expected_ids);
    assert_eq!(group["total_minor"], 194_535);
    assert_eq!(group["dated_on"], "2026-05-21");
    assert_eq!(group["days_apart"], 92);

    // Settle the group together via MCP.
    let settle_grp = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "settle_clearing",
                "arguments": { "transaction_id": dep_check, "payment_ids": group["payment_ids"] }
            }
        }),
    )
    .await;
    assert_eq!(settle_grp["result"]["structuredContent"]["settled"], true);

    // Does not reach back past 180 days (2026-01-05 vs 2026-08-21 = 228 days).
    let _old1 = synced_receipt(&app, &owner, &fx, fx.customer_id, 100_000, "2026-01-05", 0).await;
    let _old2 = synced_receipt(&app, &owner, &fx, fx.customer_id, 50_000, "2026-01-05", 0).await;
    let dep_old = insert_bank_row(&app, &fx, "old-dep", 150_000, d(2026, 8, 21), "OLD DEPOSIT", None).await;
    let old_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "get_clearing_candidates",
                "arguments": { "transaction_id": dep_old }
            }
        }),
    )
    .await;
    assert_eq!(old_res["result"]["structuredContent"]["groups"], json!([]));
}

// ── Ported from spec/services/books/autopilot_spec.rb ────────────────────────

#[tokio::test]
async fn autopilot_settles_unique_net_of_fee_clearing_match_and_skips_ambiguous() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    // 1. Unique match: $4,956.00 rent paid through Stripe with $5.00 fee ->
    // $4,951.00 sitting in clearing; single $4,951.00 payout lands in checking.
    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 495_600, "2026-10-08", 500).await;
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 495_100);

    let payout = insert_bank_row(
        &app,
        &fx,
        "stripe-1",
        495_100,
        d(2026, 10, 8),
        "ORIG CO NAME:STRIPE",
        None,
    )
    .await;

    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "settings.update",
            json!({ "autopilot_enabled": true }),
        )
        .await,
    );
    let run = TestApp::ok(app.run(&owner, fx.company_id, "automation.autopilot", empty()).await);
    assert_eq!(run["clearing_settled"], 1);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);
    assert_eq!(account_net_debit(&app, fx.company_id, fx.bank_id).await, 495_100);

    let mut tx = app.store.begin(fx.company_id).await.unwrap();
    let settlement = store_clearing::find_by_customer_payment(&mut tx, payment)
        .await
        .unwrap()
        .expect("clearing settlement created by autopilot");
    assert_eq!(settlement.imported_transaction_id, payout);
    assert_eq!(settlement.amount_cents, Cents(495_100));
    tx.commit().await.unwrap();

    // 2. Ambiguous: one payment waiting in clearing, two payouts of the same amount -> neither settled.
    let payment2 = synced_receipt(&app, &owner, &fx, fx.customer_id, 200_500, "2026-10-12", 500).await;
    let _p_a = insert_bank_row(&app, &fx, "stripe-a", 200_000, d(2026, 10, 12), "STRIPE A", None).await;
    let _p_b = insert_bank_row(&app, &fx, "stripe-b", 200_000, d(2026, 10, 13), "STRIPE B", None).await;

    let run2 = TestApp::ok(app.run(&owner, fx.company_id, "automation.autopilot", empty()).await);
    assert_eq!(run2["clearing_settled"], 0);
    let mut tx = app.store.begin(fx.company_id).await.unwrap();
    assert!(
        store_clearing::find_by_customer_payment(&mut tx, payment2)
            .await
            .unwrap()
            .is_none()
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn settled_payment_refuses_void_and_unlinking_the_deposit_releases_it() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_fixture(&app, &owner).await;

    let payment = synced_receipt(&app, &owner, &fx, fx.customer_id, 80_000, "2026-04-01", 0).await;
    let txn = insert_bank_row(&app, &fx, "dep-release", 80_000, d(2026, 4, 2), "ACH CREDIT", None).await;
    TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.settle",
            json!({ "imported_transaction_id": txn, "payment_ids": [payment] }),
        )
        .await,
    );
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);

    // Voiding the payment alone would leave the deposit's clearing credit unmatched.
    let void = app
        .confirm(&owner, fx.company_id, "payment.void", json!({ "id": payment }))
        .await;
    assert_eq!(code(void), "payment_settled");
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);

    // Unlinking the deposit puts the money back in clearing and releases the settlement.
    TestApp::ok(
        app.confirm(&owner, fx.company_id, "bank_transaction.unlink", json!({ "id": txn }))
            .await,
    );
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 80_000);
    let cands = TestApp::ok(
        app.run(
            &owner,
            fx.company_id,
            "clearing.candidates",
            json!({ "imported_transaction_id": txn }),
        )
        .await,
    );
    let ids: Vec<&str> = cands["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["payment_id"].as_str())
        .collect();
    assert!(ids.contains(&payment.to_string().as_str()), "{cands}");

    // Released, the payment can be voided and clearing comes back to zero.
    TestApp::ok(
        app.confirm(&owner, fx.company_id, "payment.void", json!({ "id": payment }))
            .await,
    );
    assert_eq!(account_net_debit(&app, fx.company_id, fx.clearing_id).await, 0);
}

// ── Vendor payment clearing settlement (Part of #88) ─────────────────────────

struct VendorClearingFixture {
    base: ClearingFixture,
    vendor_id: Uuid,
    ap_id: Uuid,
    expense_id: Uuid,
}

async fn setup_vendor_fixture(app: &TestApp, owner: &Actor) -> VendorClearingFixture {
    let base = setup_fixture(app, owner).await;

    let ap = TestApp::ok(
        app.run(
            owner,
            base.company_id,
            "account.create",
            json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
        )
        .await,
    );
    let ap_id = Uuid::parse_str(ap["account"]["id"].as_str().unwrap()).unwrap();

    let expense = TestApp::ok(
        app.run(
            owner,
            base.company_id,
            "account.create",
            json!({ "number": "5100", "name": "Contractor Expense", "account_type": "expense", "sub_type": "other_expense" }),
        )
        .await,
    );
    let expense_id = Uuid::parse_str(expense["account"]["id"].as_str().unwrap()).unwrap();

    TestApp::ok(
        app.run(
            owner,
            base.company_id,
            "settings.update",
            json!({ "ap_account_id": ap_id }),
        )
        .await,
    );

    let vendor = TestApp::ok(
        app.run(
            owner,
            base.company_id,
            "contact.create",
            json!({ "name": "Acme Vendor", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor["contact"]["id"].as_str().unwrap()).unwrap();

    VendorClearingFixture {
        base,
        vendor_id,
        ap_id,
        expense_id,
    }
}

async fn post_bill(
    app: &TestApp,
    owner: &Actor,
    company_id: Uuid,
    vendor_id: Uuid,
    expense_id: Uuid,
    amount_cents: i64,
    issue_date: &str,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company_id,
            "bill.create",
            json!({
                "contact_id": vendor_id,
                "issue_date": issue_date,
                "due_date": "2026-04-30",
                "lines": [{
                    "account_id": expense_id,
                    "description": "Vendor services",
                    "unit_price_cents": amount_cents,
                }]
            }),
        )
        .await,
    );
    let bill_id = Uuid::parse_str(created["bill"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.confirm(owner, company_id, "bill.post", json!({ "id": bill_id }))
            .await,
    );
    bill_id
}

#[allow(clippy::too_many_arguments)]
async fn synced_vendor_payment(
    app: &TestApp,
    owner: &Actor,
    fx: &VendorClearingFixture,
    vendor_id: Uuid,
    payment_amount_cents: i64,
    applied_amount_cents: i64,
    paid_at: &str,
    post_gl: bool,
) -> Uuid {
    let bill_id = post_bill(
        app,
        owner,
        fx.base.company_id,
        vendor_id,
        fx.expense_id,
        applied_amount_cents,
        "2026-03-20",
    )
    .await;

    let rec = TestApp::ok(
        app.run(
            owner,
            fx.base.company_id,
            "vendor_payment.record",
            json!({
                "contact_id": vendor_id,
                "paid_at": paid_at,
                "amount_cents": payment_amount_cents,
                "status": "confirmed",
            }),
        )
        .await,
    );
    let vp_id = Uuid::parse_str(rec["vendor_payment"]["id"].as_str().unwrap()).unwrap();

    let applied = TestApp::ok(
        app.run(
            owner,
            fx.base.company_id,
            "vendor_payment.apply",
            json!({
                "vendor_payment_id": vp_id,
                "post_gl": post_gl,
                "applications": [{ "bill_id": bill_id, "amount_cents": applied_amount_cents }],
            }),
        )
        .await,
    );
    if post_gl {
        assert_eq!(applied["gl_status"], "posted", "{applied}");
    }
    vp_id
}

async fn assert_trial_balance_ties(app: &TestApp, owner: &Actor, company_id: Uuid) {
    let tb = TestApp::ok(
        app.run(
            owner,
            company_id,
            "report.trial_balance",
            json!({ "as_of": "2026-12-31" }),
        )
        .await,
    );
    assert_eq!(tb["in_balance"], true, "trial balance should tie: {tb}");
    assert_eq!(tb["total_debits"], tb["total_credits"], "{tb}");
    assert_eq!(tb["difference"], 0, "{tb}");
}

#[tokio::test]
async fn vendor_outflow_settles_single_multi_and_partial_payments_and_balances_books() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_vendor_fixture(&app, &owner).await;
    let cid = fx.base.company_id;

    // 1. Single vendor payment through clearing: Dr AP 50_000 / Cr clearing 50_000.
    let vp = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 50_000, 50_000, "2026-04-01", true).await;
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -50_000);
    assert_eq!(account_net_debit(&app, cid, fx.ap_id).await, 0);

    let outflow = insert_bank_row(
        &app,
        &fx.base,
        "ach-out-1",
        -50_000,
        d(2026, 4, 3),
        "ACH DEBIT ACME VENDOR",
        Some(fx.vendor_id),
    )
    .await;

    // Listed as awaiting in clearing.candidates and inbox clearing_match.
    let cands = TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.candidates",
            json!({ "imported_transaction_id": outflow }),
        )
        .await,
    );
    assert_eq!(cands["expected_payment_kind"], "vendor");
    let list = cands["candidates"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["payment_id"], vp.to_string());
    assert_eq!(list[0]["payment_kind"], "vendor");
    assert_eq!(list[0]["payment_type"], "vendor_payment");
    assert_eq!(list[0]["clearing_amount_cents"], 50_000);

    let sugg = TestApp::ok(
        app.run(&owner, cid, "bank_transaction.suggestions", json!({ "ids": [outflow] }))
            .await,
    );
    let cm = &sugg["suggestions"][outflow.to_string()]["clearing_match"];
    assert_eq!(cm["payment_id"], vp.to_string());
    assert_eq!(cm["payment_kind"], "vendor");
    assert_eq!(cm["payment_type"], "vendor_payment");
    assert_eq!(cm["amount_cents"], 50_000);

    // Preview rolls back cleanly without changing clearing balance.
    let preview = TestApp::ok(
        app.preview(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [vp] }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["settled"], true);
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -50_000);

    // Commit settles it: Cr bank 50_000 / Dr clearing 50_000.
    let settled = TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [vp] }),
        )
        .await,
    );
    assert_eq!(settled["settled"], true);
    assert_eq!(settled["transaction"]["status"], "categorized");
    assert_eq!(settled["journal_entry"]["memo"], "Payment settling Acme Vendor");
    assert_eq!(settled["payments"][0]["payment_kind"], "vendor");
    assert_eq!(settled["payments"][0]["payment_type"], "vendor_payment");

    let je_lines = settled["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(je_lines.len(), 2);
    let bank_line = je_lines
        .iter()
        .find(|l| l["account_id"] == fx.base.bank_id.to_string())
        .expect("bank line present");
    let clearing_line = je_lines
        .iter()
        .find(|l| l["account_id"] == fx.base.clearing_id.to_string())
        .expect("clearing line present");
    assert_eq!(bank_line["side"], "credit");
    assert_eq!(bank_line["amount"], 50_000);
    assert_eq!(clearing_line["side"], "debit");
    assert_eq!(clearing_line["amount"], 50_000);

    // Clearing nets to zero, bank reflects the outflow, trial balance balances.
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);
    assert_eq!(account_net_debit(&app, cid, fx.base.bank_id).await, -50_000);
    assert_trial_balance_ties(&app, &owner, cid).await;

    // Settlement row stored with payment_kind = vendor and vendor_payment_id populated.
    let mut tx = app.store.begin(cid).await.unwrap();
    let row = store_clearing::find_by_vendor_payment(&mut tx, vp)
        .await
        .unwrap()
        .expect("vendor settlement row present");
    assert_eq!(row.payment_id, None);
    assert_eq!(row.vendor_payment_id, Some(vp));
    assert_eq!(row.amount_cents, Cents(50_000));
    tx.commit().await.unwrap();

    // Double-settle refused.
    let dup_outflow = insert_bank_row(&app, &fx.base, "ach-out-dup", -50_000, d(2026, 4, 4), "ACH", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                cid,
                "clearing.settle",
                json!({ "imported_transaction_id": dup_outflow, "payment_ids": [vp] }),
            )
            .await
        ),
        "payment_already_settled"
    );

    // 2. Multiple vendor payments settled together by one bank outflow.
    let vp1 = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 30_000, 30_000, "2026-04-05", true).await;
    let vp2 = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 45_000, 45_000, "2026-04-05", true).await;
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -75_000);

    let batch_outflow = insert_bank_row(
        &app,
        &fx.base,
        "ach-out-batch",
        -75_000,
        d(2026, 4, 6),
        "BATCH ACH",
        None,
    )
    .await;
    let batch_res = TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": batch_outflow, "payment_ids": [vp1, vp2] }),
        )
        .await,
    );
    assert_eq!(batch_res["settlements"].as_array().unwrap().len(), 2);
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);
    assert_eq!(account_net_debit(&app, cid, fx.base.bank_id).await, -125_000);

    // 3. Clearing amount comes from the journal entry lines (applied portion), not total payment amount.
    let vp_partial = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 100_000, 60_000, "2026-04-07", true).await;
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -60_000);
    let partial_outflow = insert_bank_row(&app, &fx.base, "ach-out-partial", -60_000, d(2026, 4, 8), "ACH", None).await;
    TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": partial_outflow, "payment_ids": [vp_partial] }),
        )
        .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);
    assert_trial_balance_ties(&app, &owner, cid).await;
}

#[tokio::test]
async fn vendor_settle_refusals_direction_amount_non_clearing_and_cross_company() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_vendor_fixture(&app, &owner).await;
    let cid = fx.base.company_id;

    let vp = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 50_000, 50_000, "2026-04-01", true).await;
    let cust_pay = synced_receipt(&app, &owner, &fx.base, fx.base.customer_id, 50_000, "2026-04-01", 0).await;

    // 1. Amount mismatch refused.
    let wrong_amt = insert_bank_row(&app, &fx.base, "v-wrong-amt", -40_000, d(2026, 4, 2), "ACH", None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                cid,
                "clearing.settle",
                json!({ "imported_transaction_id": wrong_amt, "payment_ids": [vp] }),
            )
            .await
        ),
        "amount_mismatch"
    );

    // 2. Vendor payment that never posted through clearing is refused.
    let no_gl_vp = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 40_000, 40_000, "2026-04-01", false).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                cid,
                "clearing.settle",
                json!({ "imported_transaction_id": wrong_amt, "payment_ids": [no_gl_vp] }),
            )
            .await
        ),
        "payment_not_in_clearing"
    );

    // 3. Wrong direction: vendor payment against inflow -> wrong_payment_direction.
    let inflow = insert_bank_row(&app, &fx.base, "v-inflow", 50_000, d(2026, 4, 2), "ACH IN", None).await;
    let err_in = app
        .run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": inflow, "payment_ids": [vp] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_in.code(), "wrong_payment_direction");
    assert!(err_in.to_string().contains("money arriving settles customer payments"));

    // 4. Wrong direction: customer payment against outflow, and explicit customer kind against outflow.
    let outflow = insert_bank_row(&app, &fx.base, "v-outflow", -50_000, d(2026, 4, 2), "ACH OUT", None).await;
    let err_out = app
        .run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [cust_pay] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_out.code(), "wrong_payment_direction");
    assert!(err_out.to_string().contains("money leaving settles vendor payments"));

    let err_explicit = app
        .run(
            &owner,
            cid,
            "clearing.settle",
            json!({
                "imported_transaction_id": outflow,
                "payment_ids": [vp],
                "payment_kind": "customer",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_explicit.code(), "wrong_payment_direction");

    // 5. Cross-company vendor payment hidden by RLS -> not_found.
    let stranger = app.person("Stranger").await;
    let other_fx = setup_vendor_fixture(&app, &stranger).await;
    let other_vp = synced_vendor_payment(
        &app,
        &stranger,
        &other_fx,
        other_fx.vendor_id,
        50_000,
        50_000,
        "2026-04-01",
        true,
    )
    .await;
    assert_eq!(
        code(
            app.run(
                &owner,
                cid,
                "clearing.settle",
                json!({ "imported_transaction_id": outflow, "payment_ids": [other_vp] }),
            )
            .await
        ),
        "not_found"
    );
}

#[tokio::test]
async fn vendor_clearing_groups_mcp_and_autopilot() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_vendor_fixture(&app, &owner).await;
    let cid = fx.base.company_id;
    let (_agent, key) = app.agent(cid, &owner, &[Permission::Read, Permission::Post]).await;

    // 1. Same-vendor same-day group settled via MCP (92 days later, within 180-day lookback).
    let vp1 = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 22_000, 22_000, "2026-05-21", true).await;
    let vp2 = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 33_000, 33_000, "2026-05-21", true).await;
    let chk_out = insert_bank_row(&app, &fx.base, "v-chk-out", -55_000, d(2026, 8, 21), "CHECK #201", None).await;

    let grp_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_clearing_candidates",
                "arguments": { "transaction_id": chk_out }
            }
        }),
    )
    .await;
    let group = &grp_res["result"]["structuredContent"]["groups"][0];
    assert_eq!(group["payment_kind"], "vendor");
    assert_eq!(group["payment_type"], "vendor_payment");
    assert_eq!(group["total_minor"], 55_000);
    assert_eq!(group["days_apart"], 92);
    let mut got: Vec<String> = group["payment_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    got.sort();
    let mut expected = vec![vp1.to_string(), vp2.to_string()];
    expected.sort();
    assert_eq!(got, expected);

    let settle_res = mcp_call(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "settle_clearing",
                "arguments": { "transaction_id": chk_out, "payment_ids": group["payment_ids"] }
            }
        }),
    )
    .await;
    assert_eq!(settle_res["result"]["structuredContent"]["settled"], true);
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    // 2. Autopilot settles unique vendor outflow match and skips ambiguous.
    let vp_auto = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 64_000, 64_000, "2026-10-08", true).await;
    let auto_out = insert_bank_row(&app, &fx.base, "v-auto-1", -64_000, d(2026, 10, 9), "ACH VENDOR", None).await;

    TestApp::ok(
        app.run(&owner, cid, "settings.update", json!({ "autopilot_enabled": true }))
            .await,
    );
    let run = TestApp::ok(app.run(&owner, cid, "automation.autopilot", empty()).await);
    assert_eq!(run["clearing_settled"], 1);
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    let mut tx = app.store.begin(cid).await.unwrap();
    let s = store_clearing::find_by_vendor_payment(&mut tx, vp_auto)
        .await
        .unwrap()
        .expect("autopilot settled vendor payment");
    assert_eq!(s.imported_transaction_id, auto_out);
    assert_eq!(s.amount_cents, Cents(64_000));
    tx.commit().await.unwrap();

    // Ambiguous vendor outflow (two matching outflows for one vendor payment) -> skipped.
    let vp_ambig = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 91_000, 91_000, "2026-10-12", true).await;
    let _o1 = insert_bank_row(&app, &fx.base, "v-ambig-a", -91_000, d(2026, 10, 12), "ACH A", None).await;
    let _o2 = insert_bank_row(&app, &fx.base, "v-ambig-b", -91_000, d(2026, 10, 13), "ACH B", None).await;

    let run2 = TestApp::ok(app.run(&owner, cid, "automation.autopilot", empty()).await);
    assert_eq!(run2["clearing_settled"], 0);
    let mut tx = app.store.begin(cid).await.unwrap();
    assert!(
        store_clearing::find_by_vendor_payment(&mut tx, vp_ambig)
            .await
            .unwrap()
            .is_none()
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn settled_vendor_payment_refuses_void_and_unlinking_or_reversing_restores_it() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_vendor_fixture(&app, &owner).await;
    let cid = fx.base.company_id;

    let vp = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 80_000, 80_000, "2026-04-01", true).await;
    let outflow = insert_bank_row(&app, &fx.base, "v-rel-out", -80_000, d(2026, 4, 2), "ACH DEBIT", None).await;

    TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [vp] }),
        )
        .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    // Settled vendor payment cannot be voided until the bank row is unlinked.
    let void_refused = app
        .confirm(&owner, cid, "vendor_payment.void", json!({ "id": vp }))
        .await;
    assert_eq!(code(void_refused), "vendor_payment_settled");
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    // Unlinking the bank outflow releases the settlement and restores the clearing credit balance.
    TestApp::ok(
        app.confirm(&owner, cid, "bank_transaction.unlink", json!({ "id": outflow }))
            .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -80_000);
    let cands = TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.candidates",
            json!({ "imported_transaction_id": outflow }),
        )
        .await,
    );
    let ids: Vec<&str> = cands["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["payment_id"].as_str())
        .collect();
    assert!(ids.contains(&vp.to_string().as_str()), "{cands}");

    // Re-settle, then reverse the settlement journal entry directly -> also releases the settlement.
    let resettled = TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": outflow, "payment_ids": [vp] }),
        )
        .await,
    );
    let settle_je_id = Uuid::parse_str(resettled["journal_entry_id"].as_str().unwrap()).unwrap();
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    TestApp::ok(
        app.confirm(&owner, cid, "journal.reverse", json!({ "id": settle_je_id }))
            .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, -80_000);

    // Once released, voiding the vendor payment reverses its clearing entry and brings clearing back to zero.
    TestApp::ok(
        app.confirm(&owner, cid, "vendor_payment.void", json!({ "id": vp }))
            .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);
    assert_trial_balance_ties(&app, &owner, cid).await;
}

#[tokio::test]
async fn invariant_and_close_readiness_count_awaiting_vendor_payments_and_oldest() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let fx = setup_vendor_fixture(&app, &owner).await;
    let cid = fx.base.company_id;

    let vp = synced_vendor_payment(&app, &owner, &fx, fx.vendor_id, 50_000, 50_000, "2026-04-01", true).await;

    // 10 days after vendor payment -> warning with vendor count = 1, negative balance_minor.
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 11, 12, 0, 0).unwrap());
    let inv_warn = TestApp::ok(app.run(&owner, cid, "ledger.check_invariants", empty()).await);
    let f = inv_warn["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_CLEARING_COMES_BACK_TO_ZERO)
        .expect("clearing invariant should report unsettled vendor clearing");
    assert_eq!(f["severity"], "warning");
    assert_eq!(f["evidence"]["balance_minor"], -50_000);
    assert_eq!(f["evidence"]["awaiting_settlement"]["customer payments"], 0);
    assert_eq!(f["evidence"]["awaiting_settlement"]["vendor payments"], 1);
    assert_eq!(f["evidence"]["oldest_age_days"], 10);

    // Add a newer customer payment (April 6 -> 5 days old): oldest_age_days still comes from the April 1 vendor payment.
    let cp = synced_receipt(&app, &owner, &fx.base, fx.base.customer_id, 20_000, "2026-04-06", 0).await;
    let inv_both = TestApp::ok(app.run(&owner, cid, "ledger.check_invariants", empty()).await);
    let fb = inv_both["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_CLEARING_COMES_BACK_TO_ZERO)
        .expect("clearing invariant should report combined awaiting counts");
    assert_eq!(fb["severity"], "warning");
    assert_eq!(fb["evidence"]["balance_minor"], -30_000);
    assert_eq!(fb["evidence"]["awaiting_settlement"]["customer payments"], 1);
    assert_eq!(fb["evidence"]["awaiting_settlement"]["vendor payments"], 1);
    assert_eq!(fb["evidence"]["oldest_age_days"], 10);

    // 35 days after vendor payment (May 6) -> escalates to critical and blocks close readiness.
    app.set_now(Utc.with_ymd_and_hms(2026, 5, 6, 12, 0, 0).unwrap());
    let inv_crit = TestApp::ok(app.run(&owner, cid, "ledger.check_invariants", empty()).await);
    let fc = inv_crit["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == CHECK_CLEARING_COMES_BACK_TO_ZERO)
        .expect("clearing invariant should escalate to critical after 30 days");
    assert_eq!(fc["severity"], "critical");
    assert_eq!(fc["evidence"]["oldest_age_days"], 35);
    assert_eq!(inv_crit["ok"], false);

    // Close readiness surfaces the critical clearing_comes_back_to_zero blocker.
    let periods = TestApp::ok(app.run(&owner, cid, "period.list", empty()).await);
    let april_period_id = periods["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-04-01")
        .expect("April 2026 period exists")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let readiness = TestApp::ok(
        app.run(
            &owner,
            cid,
            "report.close_readiness",
            json!({ "period_id": april_period_id }),
        )
        .await,
    );
    assert_eq!(readiness["ready"], false);
    let clearing_blocker = readiness["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["category"] == format!("invariant_{CHECK_CLEARING_COMES_BACK_TO_ZERO}"))
        .unwrap_or_else(|| panic!("close readiness should block on critical vendor clearing: {readiness}"));
    assert_eq!(
        clearing_blocker["evidence"]["awaiting_settlement"]["vendor payments"],
        1
    );
    assert_eq!(
        clearing_blocker["evidence"]["awaiting_settlement"]["customer payments"],
        1
    );
    assert_eq!(clearing_blocker["evidence"]["oldest_age_days"], 35);

    // Settling both payments clears the invariant back to passing.
    let out_row = insert_bank_row(&app, &fx.base, "inv-out", -50_000, d(2026, 4, 3), "ACH OUT", None).await;
    let in_row = insert_bank_row(&app, &fx.base, "inv-in", 20_000, d(2026, 4, 7), "ACH IN", None).await;
    TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": out_row, "payment_ids": [vp] }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            cid,
            "clearing.settle",
            json!({ "imported_transaction_id": in_row, "payment_ids": [cp] }),
        )
        .await,
    );
    assert_eq!(account_net_debit(&app, cid, fx.base.clearing_id).await, 0);

    let inv_clean = TestApp::ok(app.run(&owner, cid, "ledger.check_invariants", empty()).await);
    assert!(
        inv_clean["passed"]
            .as_array()
            .unwrap()
            .contains(&json!(CHECK_CLEARING_COMES_BACK_TO_ZERO)),
        "{inv_clean}"
    );
    assert_trial_balance_ties(&app, &owner, cid).await;
}
