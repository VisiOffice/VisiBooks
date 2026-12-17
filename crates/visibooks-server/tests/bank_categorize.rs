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
use visibooks_domain::connection::FeedAccountKind;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewFeedAccount};
use visibooks_store::mutation_decisions;

async fn create_account(app: &TestApp, actor: &Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn setup_csv_feed(app: &TestApp, owner: &Actor, company: Uuid, gl_account: Uuid) -> (Uuid, Uuid) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": "CSV Import",
                "account_ids": [gl_account]
            }),
        )
        .await,
    );
    let conn_id = Uuid::parse_str(created["connection"]["id"].as_str().unwrap()).unwrap();
    let feed_id = Uuid::parse_str(
        created["connection"]["feed_accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fa| fa["account_id"] == gl_account.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    (conn_id, feed_id)
}

async fn setup_unmapped_feed(app: &TestApp, company: Uuid, connection_id: Uuid) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let feed = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id,
            external_account_id: "unmapped_ext_1",
            account_id: None,
            name: "Unmapped Checking",
            kind: FeedAccountKind::Bank,
            mask: Some("0000"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    feed.id
}

#[allow(clippy::too_many_arguments)]
async fn insert_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_id: Uuid,
    external_id: &str,
    posted_on: &str,
    amount_cents: i64,
    description: Option<&str>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description,
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({ "ext": external_id }),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
}

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected person actor"),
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

fn parse_tool_error(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "expected MCP tool error, got {res}");
    serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn single_categorize_outflow_inflow_credit_card_memo_contact_segments_and_preview() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());

    let owner = app.person("Alice Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let cc = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "2010", "name": "Amex Payable", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5010", "name": "Office Supplies", "account_type": "expense" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "4010", "name": "Consulting Revenue", "account_type": "revenue" }),
    )
    .await;

    let (bank_conn, bank_feed) = setup_csv_feed(&app, &owner, co, bank).await;
    let (cc_conn, cc_feed) = setup_csv_feed(&app, &owner, co, cc).await;

    let vendor_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "contact.create",
            json!({ "name": "Staples", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id: Uuid = vendor_res["contact"]["id"].as_str().unwrap().parse().unwrap();

    let archived_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "contact.create",
            json!({ "name": "Old Vendor", "contact_type": "vendor" }),
        )
        .await,
    );
    let archived_id: Uuid = archived_res["contact"]["id"].as_str().unwrap().parse().unwrap();
    TestApp::ok(
        app.run(&owner, co, "contact.archive", json!({ "id": archived_id }))
            .await,
    );

    // Enable segmentation and create a segment type & open segment for line tagging.
    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let seg_type = TestApp::ok(
        app.run(
            &owner,
            co,
            "segment_type.create",
            json!({ "name": "Job", "code": "job" }),
        )
        .await,
    );
    let seg_type_id: Uuid = seg_type["segment_type"]["id"].as_str().unwrap().parse().unwrap();
    let seg = TestApp::ok(
        app.run(
            &owner,
            co,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "HQ Remodel", "code": "hq" }),
        )
        .await,
    );
    let seg_id: Uuid = seg["segment"]["id"].as_str().unwrap().parse().unwrap();

    // 1. Outflow (-5000): preview first, verify nothing persisted, then commit.
    let outflow_id = insert_txn(
        &app,
        co,
        bank_conn,
        bank_feed,
        "out_1",
        "2026-01-15",
        -5_000,
        Some("Office supplies"),
    )
    .await;

    let preview = TestApp::ok(
        app.preview(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({
                "id": outflow_id,
                "account_id": expense,
                "contact_id": vendor_id,
                "segment_id": seg_id,
            }),
        )
        .await,
    );
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["transaction"]["status"], "categorized");
    assert_eq!(preview["journal_entry"]["status"], "posted");

    // Verify preview rolled back completely.
    let still_pending = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": outflow_id }))
            .await,
    );
    assert_eq!(still_pending["transaction"]["status"], "pending");
    assert!(still_pending["postings"].as_array().unwrap().is_empty());

    // Archived / unknown contact refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({ "id": outflow_id, "account_id": expense, "contact_id": archived_id }),
            )
            .await
        ),
        "contact_archived"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({ "id": outflow_id, "account_id": expense, "contact_id": Uuid::now_v7() }),
            )
            .await
        ),
        "contact_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({ "id": outflow_id, "account_id": expense, "segment_id": Uuid::now_v7() }),
            )
            .await
        ),
        "unknown_segment"
    );

    // Commit outflow categorization.
    let out_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({
                "id": outflow_id,
                "account_id": expense,
                "contact_id": vendor_id,
                "segment_id": seg_id,
            }),
        )
        .await,
    );
    assert_eq!(out_res["transaction"]["status"], "categorized");
    assert_eq!(out_res["transaction"]["contact_id"], vendor_id.to_string());
    let je = &out_res["journal_entry"];
    assert_eq!(je["status"], "posted");
    assert_eq!(je["source"], "import");
    assert_eq!(je["entry_type"], "standard");
    assert_eq!(je["entry_date"], "2026-01-15");
    assert_eq!(je["memo"], "Office supplies");
    assert_eq!(je["contact_id"], vendor_id.to_string());

    let lines = je["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    // Position 1: credit bank (outflow), no segments.
    assert_eq!(lines[0]["position"], 1);
    assert_eq!(lines[0]["account_id"], bank.to_string());
    assert_eq!(lines[0]["side"], "credit");
    assert_eq!(lines[0]["amount"], 5_000);
    assert!(lines[0]["segments"].as_array().unwrap().is_empty());
    // Position 2: debit expense, tagged with segment.
    assert_eq!(lines[1]["position"], 2);
    assert_eq!(lines[1]["account_id"], expense.to_string());
    assert_eq!(lines[1]["side"], "debit");
    assert_eq!(lines[1]["amount"], 5_000);
    assert_eq!(lines[1]["segments"][0]["segment_id"], seg_id.to_string());

    // Durable posting link opened with person actor.
    assert_eq!(out_res["posting"]["lifecycle_status"], "active");
    assert_eq!(out_res["posting"]["created_by_kind"], "person");
    assert_eq!(out_res["posting"]["created_by_id"], person_id(&owner).to_string());
    assert_eq!(out_res["posting"]["journal_entry_id"], je["id"]);

    // 2. Inflow (+10000) with custom memo overriding raw description.
    let inflow_id = insert_txn(
        &app,
        co,
        bank_conn,
        bank_feed,
        "in_1",
        "2026-01-16",
        10_000,
        Some("RAW WIRE DESC"),
    )
    .await;
    let in_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({
                "id": inflow_id,
                "account_id": revenue,
                "memo": "Client retainer payment",
            }),
        )
        .await,
    );
    assert_eq!(in_res["journal_entry"]["memo"], "Client retainer payment");
    let in_lines = in_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(in_lines[0]["account_id"], bank.to_string());
    assert_eq!(in_lines[0]["side"], "debit");
    assert_eq!(in_lines[0]["amount"], 10_000);
    assert_eq!(in_lines[1]["account_id"], revenue.to_string());
    assert_eq!(in_lines[1]["side"], "credit");
    assert_eq!(in_lines[1]["amount"], 10_000);

    // 3. Credit card outflow (-3500): credits CC liability, debits expense.
    let cc_txn_id = insert_txn(
        &app,
        co,
        cc_conn,
        cc_feed,
        "cc_1",
        "2026-01-17",
        -3_500,
        Some("Printer toner"),
    )
    .await;
    let cc_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": cc_txn_id, "account_id": expense }),
        )
        .await,
    );
    let cc_lines = cc_res["journal_entry"]["lines"].as_array().unwrap();
    assert_eq!(cc_lines[0]["account_id"], cc.to_string());
    assert_eq!(cc_lines[0]["side"], "credit");
    assert_eq!(cc_lines[0]["amount"], 3_500);
    assert_eq!(cc_lines[1]["account_id"], expense.to_string());
    assert_eq!(cc_lines[1]["side"], "debit");
    assert_eq!(cc_lines[1]["amount"], 3_500);

    // 4. Required segment enforcement when segmentation is enabled.
    TestApp::ok(
        app.run(
            &owner,
            co,
            "segment_requirement.set",
            json!({ "account_id": expense, "segment_type_ids": [seg_type_id] }),
        )
        .await,
    );
    let req_txn = insert_txn(&app, co, bank_conn, bank_feed, "seg_req", "2026-01-18", -2_000, None).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({ "id": req_txn, "account_id": expense }),
            )
            .await
        ),
        "missing_required_segment"
    );
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({
                "id": req_txn,
                "account_id": expense,
                "segments": [{ "segment_type_id": seg_type_id, "segment_id": seg_id }],
            }),
        )
        .await,
    );

    // Invariants stay green.
    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true, "invariants failed: {inv}");
}

#[tokio::test]
async fn split_categorize_negative_splits_segments_validations_and_unlink_recategorize() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue" }),
    )
    .await;
    let fees = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5020", "name": "Merchant Fees", "account_type": "expense" }),
    )
    .await;
    let supplies = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    let (conn, feed) = setup_csv_feed(&app, &owner, co, bank).await;

    TestApp::ok(
        app.run(&owner, co, "settings.update", json!({ "segmentation_enabled": true }))
            .await,
    );
    let seg_type = TestApp::ok(
        app.run(
            &owner,
            co,
            "segment_type.create",
            json!({ "name": "Class", "code": "class" }),
        )
        .await,
    );
    let seg_type_id: Uuid = seg_type["segment_type"]["id"].as_str().unwrap().parse().unwrap();
    let seg_default: Uuid = TestApp::ok(
        app.run(
            &owner,
            co,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "General", "code": "gen" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let seg_override: Uuid = TestApp::ok(
        app.run(
            &owner,
            co,
            "segment.create",
            json!({ "segment_type_id": seg_type_id, "name": "Online", "code": "web" }),
        )
        .await,
    )["segment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Deposit batch (+10000): +12000 revenue, -2000 fee (negative split flips to debit).
    let batch_id = insert_txn(
        &app,
        co,
        conn,
        feed,
        "dep_1",
        "2026-01-15",
        10_000,
        Some("Stripe payout batch"),
    )
    .await;

    // Validation refusals before valid split.
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({
                    "id": batch_id,
                    "account_id": revenue,
                    "splits": [
                        { "account_id": revenue, "amount_cents": 12_000 },
                        { "account_id": fees, "amount_cents": -2_000 },
                    ]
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
                co,
                "bank_transaction.categorize",
                json!({
                    "id": batch_id,
                    "splits": [{ "account_id": revenue, "amount_cents": 10_000 }]
                }),
            )
            .await
        ),
        "insufficient_splits"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({
                    "id": batch_id,
                    "splits": [
                        { "account_id": revenue, "amount_cents": 10_000 },
                        { "account_id": fees, "amount_cents": 0 },
                    ]
                }),
            )
            .await
        ),
        "zero_split_amount"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({
                    "id": batch_id,
                    "splits": [
                        { "account_id": revenue, "amount_cents": 9_000 },
                        { "account_id": fees, "amount_cents": 500 },
                    ]
                }),
            )
            .await
        ),
        "split_total_mismatch"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.categorize",
                json!({
                    "id": batch_id,
                    "splits": [
                        { "account_id": revenue, "amount_cents": 12_000 },
                        { "account_id": bank, "amount_cents": -2_000 },
                    ]
                }),
            )
            .await
        ),
        "same_as_feed_account"
    );
    for control in [ar, ap] {
        assert_eq!(
            code(
                app.run(
                    &owner,
                    co,
                    "bank_transaction.categorize",
                    json!({
                        "id": batch_id,
                        "splits": [
                            { "account_id": control, "amount_cents": 12_000 },
                            { "account_id": fees, "amount_cents": -2_000 },
                        ]
                    }),
                )
                .await
            ),
            "control_account_not_allowed"
        );
    }

    // Valid split categorization with negative line + segment override & fallback.
    let split_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({
                "id": batch_id,
                "segment_id": seg_default,
                "splits": [
                    { "account_id": revenue, "amount_cents": 12_000, "memo": "Gross sales", "segment_id": seg_override },
                    { "account_id": fees, "amount_cents": -2_000, "memo": "Returned item / fee" },
                ]
            }),
        )
        .await,
    );
    let je = &split_res["journal_entry"];
    assert_eq!(je["total_debits"], 12_000);
    assert_eq!(je["total_credits"], 12_000);
    let lines = je["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["account_id"], bank.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 10_000);
    assert_eq!(lines[1]["account_id"], revenue.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 12_000);
    assert_eq!(lines[1]["memo"], "Gross sales");
    assert_eq!(lines[1]["segments"][0]["segment_id"], seg_override.to_string());
    assert_eq!(lines[2]["account_id"], fees.to_string());
    assert_eq!(lines[2]["side"], "debit");
    assert_eq!(lines[2]["amount"], 2_000);
    assert_eq!(lines[2]["memo"], "Returned item / fee");
    assert_eq!(lines[2]["segments"][0]["segment_id"], seg_default.to_string());

    // Unlink reverses the posted entry and returns row to pending; re-categorize opens second link.
    let unlinked = TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.unlink", json!({ "id": batch_id }))
            .await,
    );
    assert_eq!(unlinked["transaction"]["status"], "pending");
    assert_eq!(unlinked["journal_entry_action"], "reversed");

    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": batch_id, "account_id": supplies }),
        )
        .await,
    );
    let detail = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": batch_id }))
            .await,
    );
    let postings = detail["postings"].as_array().unwrap();
    assert_eq!(postings.len(), 2);
    assert_eq!(postings[0]["lifecycle_status"], "reversed");
    assert_eq!(postings[0]["end_reason"], "transaction_unlinked");
    assert_eq!(postings[1]["lifecycle_status"], "active");

    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true, "invariants failed: {inv}");
}

#[tokio::test]
async fn categorize_enforces_books_open_period_lifecycle_ar_ap_and_company_isolation() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap());

    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let co_a = app.company(&alice).await;
    let co_b = app.company(&bob).await;

    let bank_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let inactive_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "5099", "name": "Old Expense", "account_type": "expense" }),
    )
    .await;
    TestApp::ok(
        app.run(&alice, co_a, "account.deactivate", json!({ "id": inactive_a }))
            .await,
    );
    let ar_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let ap_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "2000", "name": "Accounts Payable", "account_type": "liability", "sub_type": "accounts_payable" }),
    )
    .await;
    let expense_b = create_account(
        &app,
        &bob,
        co_b,
        json!({ "number": "5010", "name": "Bob Expense", "account_type": "expense" }),
    )
    .await;

    let (conn_a, feed_a) = setup_csv_feed(&app, &alice, co_a, bank_a).await;
    let unmapped_feed = setup_unmapped_feed(&app, co_a, conn_a).await;

    let txn_mar = insert_txn(&app, co_a, conn_a, feed_a, "mar_1", "2026-03-10", -4_200, Some("Paper")).await;

    // 1. Before books are opened -> ledger_start_date_missing.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": expense_a }),
            )
            .await
        ),
        "ledger_start_date_missing"
    );

    // Open books at 2026-02-01.
    app.open_books(&alice, co_a, "2026-02-01").await;

    // 2. Date before ledger_start_date -> before_ledger_start_date.
    let pre_start = insert_txn(&app, co_a, conn_a, feed_a, "pre_1", "2026-01-15", -1_000, None).await;
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": pre_start, "account_id": expense_a }),
            )
            .await
        ),
        "date_before_ledger_start"
    );

    // 3. Unmapped feed -> feed_account_unmapped.
    let unmapped_txn = insert_txn(&app, co_a, conn_a, unmapped_feed, "unm_1", "2026-03-10", -1_000, None).await;
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": unmapped_txn, "account_id": expense_a }),
            )
            .await
        ),
        "feed_account_unmapped"
    );

    // 4. Same as feed GL account, inactive account, AR/AP control accounts.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": bank_a }),
            )
            .await
        ),
        "same_as_feed_account"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": inactive_a }),
            )
            .await
        ),
        "account_inactive"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": ar_a }),
            )
            .await
        ),
        "control_account_not_allowed"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": ap_a }),
            )
            .await
        ),
        "control_account_not_allowed"
    );

    // 5. Cross-company isolation.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": expense_b }),
            )
            .await
        ),
        "account_not_found"
    );
    assert_eq!(
        code(
            app.run(
                &bob,
                co_b,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": expense_b }),
            )
            .await
        ),
        "not_found"
    );

    // 6. Auto-create March 2026 period on categorize; reuse it for a second March row.
    let mar_res = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "bank_transaction.categorize",
            json!({ "id": txn_mar, "account_id": expense_a }),
        )
        .await,
    );
    let mar_period_id: Uuid = mar_res["journal_entry"]["period_id"].as_str().unwrap().parse().unwrap();
    let mar_period = TestApp::ok(
        app.run(&alice, co_a, "period.get", json!({ "id": mar_period_id }))
            .await,
    );
    assert_eq!(mar_period["period"]["name"], "March 2026");
    assert_eq!(mar_period["period"]["start_date"], "2026-03-01");
    assert_eq!(mar_period["period"]["end_date"], "2026-03-31");

    // Non-pending (already categorized or ignored) refused with transaction_not_pending.
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": txn_mar, "account_id": expense_a }),
            )
            .await
        ),
        "transaction_not_pending"
    );
    let ignored_txn = insert_txn(&app, co_a, conn_a, feed_a, "ign_1", "2026-03-11", -500, None).await;
    TestApp::ok(
        app.run(&alice, co_a, "bank_transaction.ignore", json!({ "id": ignored_txn }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": ignored_txn, "account_id": expense_a }),
            )
            .await
        ),
        "transaction_not_pending"
    );

    // 7. Close March 2026 -> categorizing a March row fails with period_locked (auto and explicit).
    // The close gates (#13/#60) refuse while March has pending rows or unreconciled feed-backed lines,
    // so ignore the remaining pending rows and complete the March bank reconciliation first.
    TestApp::ok(
        app.run(&alice, co_a, "bank_transaction.ignore", json!({ "id": pre_start }))
            .await,
    );
    TestApp::ok(
        app.run(&alice, co_a, "bank_transaction.ignore", json!({ "id": unmapped_txn }))
            .await,
    );
    let mar_rec_preview = TestApp::ok(
        app.preview(
            &alice,
            co_a,
            "reconciliation.draft",
            json!({ "account_id": bank_a, "end_date": "2026-03-31", "ending_balance_cents": 0 }),
        )
        .await,
    );
    let mut mar_line_ids = Vec::new();
    let mut mar_delta: i64 = 0;
    for l in mar_rec_preview["uncleared_lines"].as_array().unwrap() {
        mar_line_ids.push(l["id"].clone());
        mar_delta += l["debit_cents"].as_i64().unwrap() - l["credit_cents"].as_i64().unwrap();
    }
    let mar_rec = TestApp::ok(
        app.run(
            &alice,
            co_a,
            "reconciliation.draft",
            json!({
                "account_id": bank_a,
                "end_date": "2026-03-31",
                "ending_balance_cents": mar_delta,
                "journal_line_ids": mar_line_ids
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &alice,
            co_a,
            "reconciliation.complete",
            json!({ "id": mar_rec["reconciliation_id"] }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&alice, co_a, "period.close", json!({ "id": mar_period_id }))
            .await,
    );
    let mar_txn_2 = insert_txn(&app, co_a, conn_a, feed_a, "mar_2", "2026-03-20", -2_000, None).await;
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": mar_txn_2, "account_id": expense_a }),
            )
            .await
        ),
        "period_locked"
    );
    assert_eq!(
        code(
            app.run(
                &alice,
                co_a,
                "bank_transaction.categorize",
                json!({ "id": mar_txn_2, "account_id": expense_a, "period_id": mar_period_id }),
            )
            .await
        ),
        "period_locked"
    );

    // Reopen March 2026 -> succeeds.
    TestApp::ok(
        app.confirm(&alice, co_a, "period.reopen", json!({ "id": mar_period_id }))
            .await,
    );
    TestApp::ok(
        app.run(
            &alice,
            co_a,
            "bank_transaction.categorize",
            json!({ "id": mar_txn_2, "account_id": expense_a }),
        )
        .await,
    );
}

#[tokio::test]
async fn permissions_person_only_and_bulk_categorize_per_row_results() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let co = app.company(&owner).await;
    app.grant(co, &viewer, Role::Viewer).await;
    app.open_books(&owner, co, "2026-01-01").await;
    let (agent, _) = app
        .agent(co, &owner, &[Permission::Read, Permission::Prepare, Permission::Post])
        .await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1200", "name": "AR", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;

    let (conn, feed) = setup_csv_feed(&app, &owner, co, bank).await;

    // Close January 2026 so a January row fails with period_locked.
    let jan = TestApp::ok(app.run(&owner, co, "period.list", json!({ "status": "open" })).await);
    let jan_id: Uuid = jan["periods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["start_date"] == "2026-01-01")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, co, "period.close", json!({ "id": jan_id })).await);

    let ok_1 = insert_txn(&app, co, conn, feed, "b1", "2026-02-10", -3_000, Some("Row 1")).await;
    let ok_2 = insert_txn(&app, co, conn, feed, "b2", "2026-02-12", -7_000, Some("Row 2")).await;
    let locked_row = insert_txn(&app, co, conn, feed, "b_jan", "2026-01-15", -1_000, Some("Closed")).await;
    let ignored_row = insert_txn(&app, co, conn, feed, "b_ign", "2026-02-14", -500, Some("Ignored")).await;
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": ignored_row }))
            .await,
    );
    let missing_id = Uuid::now_v7();

    // Viewer lacks Permission::Post -> forbidden.
    assert_eq!(
        code(
            app.run(
                &viewer,
                co,
                "bank_transaction.categorize",
                json!({ "id": ok_1, "account_id": expense }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                co,
                "bank_transaction.bulk_categorize",
                json!({ "ids": [ok_1], "account_id": expense }),
            )
            .await
        ),
        "forbidden"
    );

    // Agent is refused by person_only even with Post scope.
    assert_eq!(
        code(
            app.run(
                &agent,
                co,
                "bank_transaction.categorize",
                json!({ "id": ok_1, "account_id": expense }),
            )
            .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &agent,
                co,
                "bank_transaction.bulk_categorize",
                json!({ "ids": [ok_1], "account_id": expense }),
            )
            .await
        ),
        "person_only"
    );

    // Shared invalid target (AR control account) fails fast.
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.bulk_categorize",
                json!({ "ids": [ok_1], "account_id": ar }),
            )
            .await
        ),
        "control_account_not_allowed"
    );

    // All-failed batch -> no_change (with failures detail).
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.bulk_categorize",
                json!({ "ids": [missing_id, locked_row], "account_id": expense }),
            )
            .await
        ),
        "no_change"
    );

    // Mixed batch reports successes + per-row failure codes.
    let bulk = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.bulk_categorize",
            json!({
                "ids": [ok_1, missing_id, locked_row, ignored_row, ok_2],
                "account_id": expense,
                "memo": "Bulk supplies",
            }),
        )
        .await,
    );
    assert_eq!(bulk["successes"], json!([ok_1, ok_2]));
    assert_eq!(bulk["journal_entry_ids"].as_array().unwrap().len(), 2);
    let failures = bulk["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 3);
    assert_eq!(failures[0]["id"], missing_id.to_string());
    assert_eq!(failures[0]["code"], "not_found");
    assert_eq!(failures[1]["id"], locked_row.to_string());
    assert_eq!(failures[1]["code"], "period_locked");
    assert_eq!(failures[2]["id"], ignored_row.to_string());
    assert_eq!(failures[2]["code"], "transaction_not_pending");

    // Verify succeeded rows are categorized with the bulk memo.
    let detail_1 = TestApp::ok(app.run(&owner, co, "bank_transaction.get", json!({ "id": ok_1 })).await);
    assert_eq!(detail_1["transaction"]["status"], "categorized");
    let je_1_id = detail_1["transaction"]["journal_entry_id"].as_str().unwrap();
    let je_1 = TestApp::ok(app.run(&owner, co, "journal.get", json!({ "id": je_1_id })).await);
    assert_eq!(je_1["journal_entry"]["memo"], "Bulk supplies");
}

#[tokio::test]
async fn agent_categorization_proposal_mcp_dry_run_approval_and_atomic_rollback() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap());

    let owner = app.person("Alice Owner").await;
    let outsider = app.person("Bob Outsider").await;
    let co = app.company(&owner).await;
    let co_other = app.company(&outsider).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5010", "name": "Office Supplies", "account_type": "expense" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1200", "name": "AR", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let outside_acct = create_account(
        &app,
        &outsider,
        co_other,
        json!({ "number": "5010", "name": "Outside Expense", "account_type": "expense" }),
    )
    .await;

    let vendor_id: Uuid = TestApp::ok(
        app.run(
            &owner,
            co,
            "contact.create",
            json!({ "name": "Staples", "contact_type": "vendor" }),
        )
        .await,
    )["contact"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let (conn, feed) = setup_csv_feed(&app, &owner, co, bank).await;
    let (agent, raw_key) = app.agent(co, &owner, &[Permission::Read, Permission::Prepare]).await;

    // 1. MCP tools/list advertises categorize_transactions (dry_run default true) and hides person_only categorize.
    let tools_res = mcp(
        &app,
        &raw_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = tools_res["result"]["tools"].as_array().unwrap();
    let cat_tool = tools
        .iter()
        .find(|t| t["name"] == "categorize_transactions")
        .expect("categorize_transactions must be exposed on MCP");
    assert_eq!(cat_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    assert!(
        !tools
            .iter()
            .any(|t| t["name"] == "bank_transaction_categorize" || t["name"] == "bank_transaction_bulk_categorize"),
        "person_only categorize commands must not appear in MCP tools/list"
    );

    let txn1 = insert_txn(&app, co, conn, feed, "ag_1", "2026-02-10", -4_200, Some("STAPLES")).await;

    // 2. MCP categorize_transactions defaults to dry_run (preview) even without rationale; posts nothing and leaks no period.
    let dry_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "entity": "ignored-legacy-entity",
                    "items": [{ "transaction_id": txn1, "account_number": "5010" }]
                }
            }
        }),
    )
    .await;
    let dry = &dry_res["result"]["structuredContent"];
    assert_eq!(dry["preview"], true, "got {dry_res}");
    assert_eq!(dry["results"][0]["ok"], true);
    let would_lines = dry["results"][0]["would_post"]["lines"].as_array().unwrap();
    assert_eq!(would_lines.len(), 2);
    assert_eq!(would_lines[0]["account_number"], "1010");
    assert_eq!(would_lines[0]["side"], "credit");
    assert_eq!(would_lines[0]["amount"], 4_200);
    assert_eq!(would_lines[1]["account_number"], "5010");
    assert_eq!(would_lines[1]["side"], "debit");
    assert_eq!(would_lines[1]["amount"], 4_200);

    // Verify nothing was written on dry run (no proposal, no JE, no February period leaked).
    assert!(
        TestApp::ok(app.run(&owner, co, "proposal.list", empty()).await)["proposals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        TestApp::ok(app.run(&owner, co, "journal.list", empty()).await)["journal_entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let periods_after_dry = TestApp::ok(app.run(&owner, co, "period.list", empty()).await);
    assert!(
        !periods_after_dry["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "February 2026"),
        "dry run must not leak auto-created February 2026 period"
    );

    // 3. MCP dry_run=false requires a rationale.
    let no_rationale = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "items": [{ "transaction_id": txn1, "account_number": "5010" }]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&no_rationale)["code"], "invalid_rationale");

    // 4. Rejects oversized batch (>200), cross-book account, AR control account, duplicate txn id.
    let oversized: Vec<Value> = (0..201)
        .map(|_| json!({ "transaction_id": txn1, "account_number": "5010" }))
        .collect();
    let over_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Oversized batch test for 201 items.",
                    "items": oversized
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&over_res)["code"], "bad_batch");

    let cross_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Testing cross-company account rejection.",
                    "items": [{ "transaction_id": txn1, "account_id": outside_acct }]
                }
            }
        }),
    )
    .await;
    let cross_err = parse_tool_error(&cross_res);
    assert_eq!(cross_err["code"], "invalid_categorization_proposal");
    assert!(cross_err["message"].as_str().unwrap().contains("account_not_found"));

    let ar_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Testing AR control account refusal in agent categorization.",
                    "items": [{ "transaction_id": txn1, "account_id": ar }]
                }
            }
        }),
    )
    .await;
    let ar_err = parse_tool_error(&ar_res);
    assert_eq!(ar_err["code"], "invalid_categorization_proposal");
    assert!(
        ar_err["message"]
            .as_str()
            .unwrap()
            .contains("control_account_not_allowed")
    );

    let dup_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Testing duplicate transaction ID in one batch.",
                    "items": [
                        { "transaction_id": txn1, "account_number": "5010" },
                        { "transaction_id": txn1, "account_number": "5010" }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&dup_res)["code"], "invalid_categorization_proposal");

    // 5. Commit proposal via MCP (dry_run: false) -> queued, nothing posted yet.
    let queued_res = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "title": "Categorize Staples receipt",
                    "rationale": "Confirmed office-supplies treatment from the source receipt.",
                    "items": [{
                        "transaction_id": txn1,
                        "account_number": "5010",
                        "memo": "Staples copy paper",
                        "contact_id": vendor_id
                    }]
                }
            }
        }),
    )
    .await;
    let queued = &queued_res["result"]["structuredContent"];
    let prop_id: Uuid = queued["proposal"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(queued["proposal"]["kind"], "categorization");
    assert_eq!(queued["proposal"]["status"], "pending");
    assert_eq!(
        queued["proposal"]["payload"]["items"][0]["account_id"],
        expense.to_string()
    );
    assert_eq!(queued["proposal"]["preview"]["transaction_count"], 1);
    assert_eq!(
        queued["proposal"]["preview"]["transactions"][0]["would_post"]["lines"][1]["account_number"],
        "5010"
    );

    // Still pending before approval; agent cannot approve its own proposal.
    assert_eq!(
        TestApp::ok(app.run(&owner, co, "bank_transaction.get", json!({ "id": txn1 })).await)["transaction"]["status"],
        "pending"
    );
    assert_eq!(
        code(app.run(&agent, co, "proposal.approve", json!({ "id": prop_id })).await),
        "person_only"
    );

    // 6. Person approves -> posts entry, categorizes txn, records AGENT_CAT decision & proposal lineage.
    let approved = TestApp::ok(app.run(&owner, co, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["result"]["transaction_ids"], json!([txn1]));
    let je_id: Uuid = approved["proposal"]["result"]["journal_entry_ids"][0]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let decision_id: Uuid = approved["proposal"]["result"]["mutation_decision_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Verify AGENT_CAT mutation decision recorded on approval.
    let mut tx = app.store.begin(co).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, Some(prop_id), 20).await.unwrap();
    tx.rollback().await.unwrap();
    let approval_dec = decisions
        .iter()
        .find(|d| d.id == decision_id)
        .expect("AGENT_CAT approval decision must exist");
    assert_eq!(approval_dec.policy_name, "AGENT_CAT");
    assert_eq!(approval_dec.policy_version, 1);
    assert_eq!(approval_dec.outcome.as_str(), "auto_execute");
    assert_eq!(approval_dec.reason, "human_approval");
    assert_eq!(approval_dec.subject_id, Some(prop_id));

    // Verify transaction, journal entry, and durable posting lineage pointing at the proposal.
    let txn_detail = TestApp::ok(app.run(&owner, co, "bank_transaction.get", json!({ "id": txn1 })).await);
    assert_eq!(txn_detail["transaction"]["status"], "categorized");
    assert_eq!(txn_detail["transaction"]["journal_entry_id"], je_id.to_string());
    assert_eq!(txn_detail["transaction"]["contact_id"], vendor_id.to_string());
    let posting = &txn_detail["postings"][0];
    assert_eq!(posting["lifecycle_status"], "active");
    assert_eq!(posting["created_by_kind"], "person");
    assert_eq!(posting["created_by_id"], person_id(&owner).to_string());
    assert_eq!(posting["mutation_decision_id"], decision_id.to_string());
    assert_eq!(posting["evidence"]["source"], "agent_proposal");
    assert_eq!(posting["evidence"]["proposal_id"], prop_id.to_string());

    // Account activity reflects the posted line.
    let activity = TestApp::ok(
        app.run(&agent, co, "report.account_activity", json!({ "account_id": expense }))
            .await,
    );
    assert_eq!(activity["lines"].as_array().unwrap().len(), 1);
    assert_eq!(activity["lines"][0]["debit"], 4_200);

    // 7. Stale state on approval -> entire batch rolls back atomically and proposal becomes failed.
    let stale_a = insert_txn(&app, co, conn, feed, "stale_a", "2026-02-11", -1_800, Some("PAPER A")).await;
    let stale_b = insert_txn(&app, co, conn, feed, "stale_b", "2026-02-12", -2_200, Some("PAPER B")).await;
    let stale_prop = TestApp::ok(
        app.run(
            &agent,
            co,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Both paper purchases belong in Office Supplies.",
                "payload": {
                    "items": [
                        { "transaction_id": stale_a, "account_number": "5010" },
                        { "transaction_id": stale_b, "account_id": expense }
                    ]
                }
            }),
        )
        .await,
    );
    let stale_prop_id: Uuid = stale_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();

    // Mutate stale_b before human approves -> stale_b is no longer pending.
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": stale_b }))
            .await,
    );

    let failed = TestApp::ok(
        app.run(&owner, co, "proposal.approve", json!({ "id": stale_prop_id }))
            .await,
    );
    assert_eq!(failed["proposal"]["status"], "failed");
    assert_eq!(failed["proposal"]["result"]["error"]["code"], "transaction_not_pending");

    // stale_a MUST have rolled back cleanly (still pending, no journal entry, no posting link).
    let after_a = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": stale_a }))
            .await,
    );
    assert_eq!(after_a["transaction"]["status"], "pending");
    assert!(after_a["transaction"]["journal_entry_id"].is_null());
    assert!(after_a["postings"].as_array().unwrap().is_empty());

    // Only the 1st approved JE exists in the ledger.
    let entries = TestApp::ok(app.run(&owner, co, "journal.list", empty()).await);
    assert_eq!(entries["journal_entries"].as_array().unwrap().len(), 1);

    // 8. Rejecting a categorization proposal posts nothing.
    let rej_prop = TestApp::ok(
        app.run(
            &agent,
            co,
            "proposal.create",
            json!({
                "kind": "categorization",
                "rationale": "Proposing office supplies for rejection test.",
                "payload": {
                    "items": [{ "transaction_id": stale_a, "account_number": "5010" }]
                }
            }),
        )
        .await,
    );
    let rej_id: Uuid = rej_prop["proposal"]["id"].as_str().unwrap().parse().unwrap();
    let rejected = TestApp::ok(
        app.run(
            &owner,
            co,
            "proposal.reject",
            json!({ "id": rej_id, "reason": "Wrong category" }),
        )
        .await,
    );
    assert_eq!(rejected["proposal"]["status"], "rejected");
    assert_eq!(
        TestApp::ok(
            app.run(&owner, co, "bank_transaction.get", json!({ "id": stale_a }))
                .await
        )["transaction"]["status"],
        "pending"
    );

    // Invariants stay green.
    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], true, "invariants failed: {inv}");
}

#[tokio::test]
async fn categorization_proposal_dry_run_returns_per_item_results_while_commit_stays_strict() {
    use axum::http::StatusCode;

    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 20, 12, 0, 0).unwrap());

    let owner = app.person("Alice Owner").await;
    let outsider = app.person("Bob Outsider").await;
    let co = app.company(&owner).await;
    let co_other = app.company(&outsider).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5010", "name": "Office Supplies", "account_type": "expense" }),
    )
    .await;
    let ar = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1200", "name": "Accounts Receivable", "account_type": "asset", "sub_type": "accounts_receivable" }),
    )
    .await;
    let outside_acct = create_account(
        &app,
        &outsider,
        co_other,
        json!({ "number": "5010", "name": "Outside Expense", "account_type": "expense" }),
    )
    .await;

    let (conn, feed) = setup_csv_feed(&app, &owner, co, bank).await;
    let (_agent, raw_key) = app.agent(co, &owner, &[Permission::Read, Permission::Prepare]).await;

    let ok_1 = insert_txn(&app, co, conn, feed, "dr_1", "2026-02-10", -4_200, Some("STAPLES")).await;
    let ok_2 = insert_txn(&app, co, conn, feed, "dr_2", "2026-02-11", -1_800, Some("OFFICE DEPOT")).await;
    let ignored = insert_txn(&app, co, conn, feed, "dr_ign", "2026-02-12", -900, Some("IGNORED")).await;
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": ignored }))
            .await,
    );
    let for_cross_acct = insert_txn(&app, co, conn, feed, "dr_x", "2026-02-13", -500, Some("CROSS")).await;
    let for_ar = insert_txn(&app, co, conn, feed, "dr_ar", "2026-02-14", -700, Some("AR ROW")).await;
    let for_bad_sel = insert_txn(&app, co, conn, feed, "dr_sel", "2026-02-15", -600, Some("NO ACCT")).await;
    let missing_id = Uuid::now_v7();

    let mixed_items = json!([
        { "transaction_id": ok_1, "account_number": "5010", "memo": "Staples order" },
        { "transaction_id": missing_id, "account_number": "5010" },
        { "transaction_id": ignored, "account_number": "5010" },
        { "transaction_id": for_cross_acct, "account_id": outside_acct },
        { "transaction_id": for_ar, "account_id": ar },
        { "transaction_id": ok_1, "account_number": "5010" },
        { "transaction_id": for_bad_sel },
        { "transaction_id": ok_2, "account_id": expense }
    ]);

    // 1. REST `proposal.create` with preview: true returns HTTP 200 with per-item results in input order.
    let rest_req = Request::post(format!("/api/companies/{co}/commands/proposal.create"))
        .header("authorization", format!("Bearer {raw_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "preview": true,
                "input": {
                    "kind": "categorization",
                    "rationale": "Dry-run batch check across mixed valid and invalid rows.",
                    "payload": { "items": mixed_items }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let rest_res = visibooks_server::router(app.state.clone())
        .oneshot(rest_req)
        .await
        .unwrap();
    assert_eq!(rest_res.status(), StatusCode::OK);
    let rest_body: Value = serde_json::from_slice(&rest_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rest_body["preview"], true);
    assert_eq!(rest_body["ok"], false);
    assert_eq!(rest_body["transaction_count"], 8);
    assert_eq!(rest_body["ok_count"], 2);
    assert_eq!(rest_body["failed_count"], 6);
    assert!(rest_body.get("proposal").is_none());

    let results = rest_body["results"].as_array().unwrap();
    assert_eq!(results.len(), 8);
    assert_eq!(results[0]["transaction_id"], ok_1.to_string());
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[0]["would_post"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(results[0]["would_post"]["lines"][1]["account_number"], "5010");
    assert_eq!(results[1]["transaction_id"], missing_id.to_string());
    assert_eq!(results[1]["ok"], false);
    assert_eq!(results[1]["code"], "not_found");
    assert!(results[1]["error"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(results[2]["transaction_id"], ignored.to_string());
    assert_eq!(results[2]["ok"], false);
    assert_eq!(results[2]["code"], "transaction_not_pending");
    assert_eq!(results[3]["transaction_id"], for_cross_acct.to_string());
    assert_eq!(results[3]["ok"], false);
    assert_eq!(results[3]["code"], "account_not_found");
    assert_eq!(results[4]["transaction_id"], for_ar.to_string());
    assert_eq!(results[4]["ok"], false);
    assert_eq!(results[4]["code"], "control_account_not_allowed");
    assert_eq!(results[5]["transaction_id"], ok_1.to_string());
    assert_eq!(results[5]["ok"], false);
    assert_eq!(results[5]["code"], "duplicate_transaction_id");
    assert_eq!(results[6]["transaction_id"], for_bad_sel.to_string());
    assert_eq!(results[6]["ok"], false);
    assert_eq!(results[6]["code"], "invalid_input");
    assert_eq!(results[7]["transaction_id"], ok_2.to_string());
    assert_eq!(results[7]["ok"], true);
    assert_eq!(results[7]["would_post"]["lines"][1]["amount"], 1_800);

    // 2. MCP `categorize_transactions` defaults to dry_run (even with blank rationale) and returns the same per-item results.
    let mcp_dry = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "rationale": "",
                    "items": mixed_items
                }
            }
        }),
    )
    .await;
    assert_ne!(
        mcp_dry["result"]["isError"], true,
        "MCP dry run must succeed: {mcp_dry}"
    );
    let sc = &mcp_dry["result"]["structuredContent"];
    assert_eq!(sc["preview"], true);
    assert_eq!(sc["ok"], false);
    assert_eq!(sc["ok_count"], 2);
    assert_eq!(sc["failed_count"], 6);
    assert_eq!(sc["results"].as_array().unwrap().len(), 8);
    assert_eq!(sc["results"][0]["ok"], true);
    assert_eq!(sc["results"][1]["ok"], false);
    assert_eq!(sc["results"][1]["code"], "not_found");
    assert_eq!(sc["results"][7]["ok"], true);

    // Dry run must leave zero proposals, zero journal entries, zero events, and no leaked February period.
    assert!(
        TestApp::ok(app.run(&owner, co, "proposal.list", empty()).await)["proposals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        TestApp::ok(app.run(&owner, co, "journal.list", empty()).await)["journal_entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let periods = TestApp::ok(app.run(&owner, co, "period.list", empty()).await);
    assert!(
        !periods["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "February 2026")
    );
    let events = TestApp::ok(
        app.run(&owner, co, "event.list", json!({ "kind": "proposal.previewed" }))
            .await,
    );
    assert!(events["events"].as_array().unwrap().is_empty());

    // 3. Commit stays strict on both REST and MCP when any item fails.
    let strict_items = json!([
        { "transaction_id": ok_1, "account_number": "5010" },
        { "transaction_id": missing_id, "account_number": "5010" }
    ]);
    let rest_commit_req = Request::post(format!("/api/companies/{co}/commands/proposal.create"))
        .header("authorization", format!("Bearer {raw_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "preview": false,
                "input": {
                    "kind": "categorization",
                    "rationale": "Commit attempt with one failing item must be refused strictly.",
                    "payload": { "items": strict_items }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let rest_commit_res = visibooks_server::router(app.state.clone())
        .oneshot(rest_commit_req)
        .await
        .unwrap();
    assert_eq!(rest_commit_res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let rest_commit_body: Value =
        serde_json::from_slice(&rest_commit_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rest_commit_body["error"]["code"], "invalid_categorization_proposal");

    let mcp_commit = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Commit attempt with one failing item must be refused strictly.",
                    "items": strict_items
                }
            }
        }),
    )
    .await;
    assert_eq!(parse_tool_error(&mcp_commit)["code"], "invalid_categorization_proposal");

    // 4. All-failing dry run also returns 200 with ok: false and ok_count: 0.
    let all_bad = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "items": [{ "transaction_id": missing_id, "account_number": "5010" }]
                }
            }
        }),
    )
    .await;
    assert_ne!(all_bad["result"]["isError"], true);
    assert_eq!(all_bad["result"]["structuredContent"]["ok"], false);
    assert_eq!(all_bad["result"]["structuredContent"]["ok_count"], 0);
    assert_eq!(all_bad["result"]["structuredContent"]["failed_count"], 1);
    assert_eq!(
        all_bad["result"]["structuredContent"]["results"][0]["code"],
        "not_found"
    );

    // 5. After fixing to only valid items, dry run succeeds with ok: true and commit queues + approves cleanly.
    let fixed_items = json!([
        { "transaction_id": ok_1, "account_number": "5010" },
        { "transaction_id": ok_2, "account_id": expense }
    ]);
    let clean_dry = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": { "items": fixed_items }
            }
        }),
    )
    .await;
    assert_eq!(clean_dry["result"]["structuredContent"]["ok"], true);
    assert_eq!(clean_dry["result"]["structuredContent"]["ok_count"], 2);
    assert_eq!(clean_dry["result"]["structuredContent"]["failed_count"], 0);

    let committed = mcp(
        &app,
        &raw_key,
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "categorize_transactions",
                "arguments": {
                    "dry_run": false,
                    "rationale": "Both office supply transactions verified after dry run.",
                    "items": fixed_items
                }
            }
        }),
    )
    .await;
    assert_ne!(committed["result"]["isError"], true);
    let prop_id: Uuid = committed["result"]["structuredContent"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let approved = TestApp::ok(app.run(&owner, co, "proposal.approve", json!({ "id": prop_id })).await);
    assert_eq!(approved["proposal"]["status"], "approved");

    // Verify `proposal.approved` event records transaction_ids and journal_entry_ids (#64).
    let approved_events = TestApp::ok(
        app.run(
            &owner,
            co,
            "event.list",
            json!({ "kind": "proposal.approved", "entity_id": prop_id }),
        )
        .await,
    );
    let ev = &approved_events["events"][0];
    assert_eq!(ev["payload"]["kind"], "categorization");
    assert_eq!(ev["payload"]["transaction_ids"].as_array().unwrap().len(), 2);
    assert_eq!(ev["payload"]["journal_entry_ids"].as_array().unwrap().len(), 2);
}
