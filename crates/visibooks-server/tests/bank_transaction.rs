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
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction, OpenPostingLink};
use visibooks_store::events::ActorKind;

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
    at: chrono::DateTime<Utc>,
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
            raw_payload: &json!({ "source_id": external_id }),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        at,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome.into_transaction().id
}

#[allow(clippy::too_many_arguments)]
async fn create_je(
    app: &TestApp,
    owner: &Actor,
    company: Uuid,
    date: &str,
    memo: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
    post: bool,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let je_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    if post {
        TestApp::ok(app.run(owner, company, "journal.post", json!({ "id": je_id })).await);
    }
    je_id
}

async fn link_txn(
    app: &TestApp,
    company: Uuid,
    txn_id: Uuid,
    status: TransactionStatus,
    je_id: Uuid,
    actor_person_id: Uuid,
) {
    let mut tx = app.store.begin(company).await.unwrap();
    bank_transactions::link_to_journal_entry(
        &mut tx,
        company,
        txn_id,
        status,
        je_id,
        &OpenPostingLink {
            created_by_kind: Some(ActorKind::Person),
            created_by_id: Some(actor_person_id),
            mutation_decision_id: None,
            rule_type: None,
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: &json!({ "test": true }),
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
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

#[tokio::test]
async fn idempotent_insert_company_isolation_and_connection_delete_guard() {
    let Some(app) = TestApp::new().await else { return };
    let alice = app.person("Alice").await;
    let bob = app.person("Bob").await;
    let co_a = app.company(&alice).await;
    let co_b = app.company(&bob).await;

    let bank_a = create_account(
        &app,
        &alice,
        co_a,
        json!({ "number": "1010", "name": "Checking A", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let (conn_a, feed_a) = setup_csv_feed(&app, &alice, co_a, bank_a).await;

    // First insert succeeds; second insert with same (feed, external_id) is idempotent Duplicate.
    let mut tx = app.store.begin(co_a).await.unwrap();
    let new_row = NewImportedTransaction {
        connection_id: conn_a,
        feed_account_id: feed_a,
        external_id: "ext_dup_1",
        posted_on: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        description: Some("STAPLES #123"),
        amount: Cents(-4_200),
        currency: "USD",
        raw_payload: &json!({ "raw": "row1" }),
        memo: None,
        contact_id: None,
        batch_ref: Some("batch_1"),
    };
    let first = bank_transactions::insert_imported(&mut tx, co_a, &new_row, app.now())
        .await
        .unwrap();
    assert!(first.was_inserted());
    let first_id = first.transaction().id;

    let second = bank_transactions::insert_imported(&mut tx, co_a, &new_row, app.now())
        .await
        .unwrap();
    assert!(!second.was_inserted());
    assert_eq!(second.transaction().id, first_id);
    tx.commit().await.unwrap();

    // Connection with imported transactions cannot be deleted.
    assert_eq!(
        code(
            app.preview(&alice, co_a, "connection.delete", json!({ "id": conn_a }))
                .await
        ),
        "connection_has_transactions"
    );

    // Company B cannot see or mutate Company A's transaction.
    let list_b = TestApp::ok(app.run(&bob, co_b, "bank_transaction.list", empty()).await);
    assert_eq!(list_b["count"], 0);
    assert_eq!(
        code(
            app.run(&bob, co_b, "bank_transaction.get", json!({ "id": first_id }))
                .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(&bob, co_b, "bank_transaction.ignore", json!({ "id": first_id }))
                .await
        ),
        "not_found"
    );
    let sugg_b = TestApp::ok(
        app.run(&bob, co_b, "bank_transaction.suggestions", json!({ "ids": [first_id] }))
            .await,
    );
    assert_eq!(sugg_b["suggestions"].as_object().unwrap().len(), 0);
}

#[tokio::test]
async fn list_filters_cursor_pagination_and_no_suggestions_on_list() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;

    let bank1 = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking 1", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let bank2 = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1020", "name": "Checking 2", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let (conn_id, feed1) = setup_csv_feed(&app, &owner, co, bank1).await;
    let (_, feed2) = setup_csv_feed(&app, &owner, co, bank2).await;

    let t1 = Utc.with_ymd_and_hms(2026, 1, 10, 8, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 1, 15, 9, 0, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2026, 1, 20, 10, 0, 0).unwrap();

    let id1 = insert_txn(
        &app,
        co,
        conn_id,
        feed1,
        "e1",
        "2026-01-10",
        -4_200,
        Some("STAPLES 100%"),
        t1,
    )
    .await;
    let id2 = insert_txn(
        &app,
        co,
        conn_id,
        feed1,
        "e2",
        "2026-01-15",
        50_000,
        Some("STRIPE PAYOUT"),
        t2,
    )
    .await;
    let id3 = insert_txn(
        &app,
        co,
        conn_id,
        feed2,
        "e3",
        "2026-01-20",
        -9_900,
        Some("AMAZON WEB"),
        t3,
    )
    .await;

    // Ignore id2 so we can test status filter.
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": id2 }))
            .await,
    );

    // Filter by status.
    let pending = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "status": "pending" }))
            .await,
    );
    assert_eq!(pending["count"], 2);
    // No suggestions keys on list items.
    for row in pending["transactions"].as_array().unwrap() {
        assert!(row.get("possible_duplicate_import").is_none());
        assert!(row.get("check_match").is_none());
    }

    // Filter by explicit ids.
    let by_ids = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "ids": [id1] }))
            .await,
    );
    assert_eq!(by_ids["count"], 1);
    assert_eq!(by_ids["transactions"][0]["id"], id1.to_string());

    // Refuse >1000 ids.
    let too_many: Vec<Uuid> = (0..1001).map(|_| Uuid::now_v7()).collect();
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.list", json!({ "ids": too_many }))
                .await
        ),
        "too_many_ids"
    );

    // Filter by feed_account_id and by GL account_id.
    let by_feed = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "feed_account_id": feed2 }))
            .await,
    );
    assert_eq!(by_feed["count"], 1);
    assert_eq!(by_feed["transactions"][0]["id"], id3.to_string());

    let by_gl = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "account_id": bank1 }))
            .await,
    );
    assert_eq!(by_gl["count"], 2);

    // Filter by date range and invalid range refusal.
    let by_date = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.list",
            json!({ "from": "2026-01-12", "to": "2026-01-18" }),
        )
        .await,
    );
    assert_eq!(by_date["count"], 1);
    assert_eq!(by_date["transactions"][0]["id"], id2.to_string());

    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.list",
                json!({ "from": "2026-02-01", "to": "2026-01-01" })
            )
            .await
        ),
        "invalid_date_range"
    );

    // Filter by exact amount_cents and escaped case-insensitive query.
    let by_amt = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "amount_cents": -4_200 }))
            .await,
    );
    assert_eq!(by_amt["count"], 1);
    assert_eq!(by_amt["transactions"][0]["id"], id1.to_string());

    let by_q = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "query": "staples 100%" }))
            .await,
    );
    assert_eq!(by_q["count"], 1);
    assert_eq!(by_q["transactions"][0]["id"], id1.to_string());

    // Cursor pagination walks deterministically in posted_on DESC order.
    let page1 = TestApp::ok(
        app.run(&owner, co, "bank_transaction.list", json!({ "limit": 2 }))
            .await,
    );
    assert_eq!(page1["count"], 2);
    assert_eq!(page1["transactions"][0]["id"], id3.to_string());
    assert_eq!(page1["transactions"][1]["id"], id2.to_string());
    let cursor = page1["next_cursor"].as_str().expect("next_cursor present");

    let page2 = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.list",
            json!({ "limit": 2, "cursor": cursor }),
        )
        .await,
    );
    assert_eq!(page2["count"], 1);
    assert_eq!(page2["transactions"][0]["id"], id1.to_string());
    assert!(page2["next_cursor"].is_null());

    // Bad cursor rejected.
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.list", json!({ "cursor": "garbage" }))
                .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn suggestions_computes_possible_duplicate_import_and_check_match() {
    let Some(app) = TestApp::new().await else { return };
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
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "6100", "name": "Repairs", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    // Duplicate CSV imports (original at 08:00, duplicate at 09:00).
    let t_orig = Utc.with_ymd_and_hms(2026, 1, 10, 8, 0, 0).unwrap();
    let t_dup = Utc.with_ymd_and_hms(2026, 1, 10, 9, 0, 0).unwrap();
    let orig_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "csv_orig",
        "2026-01-10",
        53_851,
        Some("AUTOPAY PAYMENT - THANK YOU"),
        t_orig,
    )
    .await;
    let dup_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "csv_dup",
        "2026-01-10",
        53_851,
        Some("  autopay   payment - thank you "),
        t_dup,
    )
    .await;

    // Posted Check #104 crediting bank account for $125.00 on 2026-01-12.
    let check_je = create_je(
        &app,
        &owner,
        co,
        "2026-01-12",
        "Check #104 - Acme Plumbing",
        expense,
        bank,
        12_500,
        true,
    )
    .await;

    // Two pending outflows of $125.00: older one (Jan 14) claims Check #104, newer (Jan 16) does not.
    let chk_txn_old = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "chk_old",
        "2026-01-14",
        -12_500,
        Some("CHECK 104"),
        t_orig,
    )
    .await;
    let chk_txn_new = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "chk_new",
        "2026-01-16",
        -12_500,
        Some("CHECK 105"),
        t_dup,
    )
    .await;

    // Request suggestions for dup_id alone (proving pagination does not hide orig_id!).
    let dup_only = TestApp::ok(
        app.run(&owner, co, "bank_transaction.suggestions", json!({ "ids": [dup_id] }))
            .await,
    );
    let dup_sugg = &dup_only["suggestions"][dup_id.to_string()]["possible_duplicate_import"];
    assert_eq!(dup_sugg["transaction_id"], orig_id.to_string());
    assert!(dup_sugg["reason"].as_str().unwrap().contains("earlier import"));

    // Request suggestions for all four rows.
    let all = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.suggestions",
            json!({ "ids": [orig_id, dup_id, chk_txn_old, chk_txn_new] }),
        )
        .await,
    );
    assert!(all["suggestions"][orig_id.to_string()]["possible_duplicate_import"].is_null());
    assert_eq!(
        all["suggestions"][chk_txn_old.to_string()]["check_match"]["journal_entry_id"],
        check_je.to_string()
    );
    assert_eq!(
        all["suggestions"][chk_txn_old.to_string()]["check_match"]["amount_cents"],
        12_500
    );
    assert!(all["suggestions"][chk_txn_new.to_string()]["check_match"].is_null());
}

#[tokio::test]
async fn ignore_restore_update_invert_and_bulk_invert_lifecycle() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let co = app.company(&owner).await;
    app.grant(co, &viewer, Role::Viewer).await;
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
        json!({ "number": "6100", "name": "Office", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    let vendor_res = TestApp::ok(
        app.run(
            &owner,
            co,
            "contact.create",
            json!({ "name": "Staples", "contact_type": "vendor" }),
        )
        .await,
    );
    let vendor_id = Uuid::parse_str(vendor_res["contact"]["id"].as_str().unwrap()).unwrap();

    let txn1 = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "t1",
        "2026-01-10",
        -5_000,
        Some("STAPLES"),
        app.now(),
    )
    .await;
    let txn2 = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "t2",
        "2026-01-11",
        2_500,
        Some("REFUND"),
        app.now(),
    )
    .await;
    let txn_cat = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "t3",
        "2026-01-12",
        -1_000,
        Some("CAT"),
        app.now(),
    )
    .await;

    let je = create_je(&app, &owner, co, "2026-01-12", "Cat JE", expense, bank, 1_000, true).await;
    link_txn(&app, co, txn_cat, TransactionStatus::Categorized, je, person_id(&owner)).await;

    // Cannot ignore a categorized row ("Don't carry over").
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.ignore", json!({ "id": txn_cat }))
                .await
        ),
        "transaction_not_pending"
    );

    // Ignore pending row, then restore it.
    let ign = TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": txn1 }))
            .await,
    );
    assert_eq!(ign["transaction"]["status"], "ignored");
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.ignore", json!({ "id": txn1 }))
                .await
        ),
        "transaction_not_pending"
    );
    let rest = TestApp::ok(
        app.run(&owner, co, "bank_transaction.restore", json!({ "id": txn1 }))
            .await,
    );
    assert_eq!(rest["transaction"]["status"], "pending");
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.restore", json!({ "id": txn1 }))
                .await
        ),
        "transaction_not_ignored"
    );

    // bulk_ignore reports partial success & failure.
    let bulk_ign = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.bulk_ignore",
            json!({ "ids": [txn1, txn_cat] }),
        )
        .await,
    );
    assert_eq!(bulk_ign["successes"], json!([txn1]));
    assert_eq!(bulk_ign["failures"].as_array().unwrap().len(), 1);
    assert_eq!(bulk_ign["failures"][0]["code"], "transaction_not_pending");
    // Restore txn1 for invert tests.
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.restore", json!({ "id": txn1 }))
            .await,
    );

    // update memo and contact_id only; rejects unknown core fields.
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.update",
                json!({ "id": txn1, "amount_cents": -9_999 })
            )
            .await
        ),
        "invalid_input"
    );
    let upd = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.update",
            json!({ "id": txn1, "memo": "Paper order", "contact_id": vendor_id }),
        )
        .await,
    );
    assert_eq!(upd["transaction"]["memo"], "Paper order");
    assert_eq!(upd["transaction"]["contact_id"], vendor_id.to_string());
    assert_eq!(upd["transaction"]["contact_name"], "Staples");

    // invert single pending row (logged correction); refuses categorized and viewer.
    assert_eq!(
        code(
            app.run(&viewer, co, "bank_transaction.invert", json!({ "id": txn1 }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.invert", json!({ "id": txn_cat }))
                .await
        ),
        "transaction_not_pending"
    );
    let inv = TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.invert",
            json!({ "id": txn1, "reason": "CSV exported positive outflows" }),
        )
        .await,
    );
    assert_eq!(inv["transaction"]["amount_cents"], 5_000);

    // bulk_invert is Confirmed and flips all pending rows on the feed (leaves categorized untouched).
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.bulk_invert",
                json!({ "feed_account_id": feed_id })
            )
            .await
        ),
        "needs_confirmation"
    );
    let bulk_inv = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "bank_transaction.bulk_invert",
            json!({ "feed_account_id": feed_id, "reason": "Reversed bank CSV sign" }),
        )
        .await,
    );
    assert_eq!(bulk_inv["inverted_count"], 2);
    let after1 = TestApp::ok(app.run(&owner, co, "bank_transaction.get", json!({ "id": txn1 })).await);
    let after2 = TestApp::ok(app.run(&owner, co, "bank_transaction.get", json!({ "id": txn2 })).await);
    let after_cat = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": txn_cat }))
            .await,
    );
    assert_eq!(after1["transaction"]["amount_cents"], -5_000);
    assert_eq!(after2["transaction"]["amount_cents"], -2_500);
    assert_eq!(after_cat["transaction"]["amount_cents"], -1_000);
}

#[tokio::test]
async fn unlink_reverses_owned_posted_deletes_owned_draft_and_detaches_matched_while_keeping_lineage() {
    let Some(app) = TestApp::new().await else { return };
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
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "6100", "name": "Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    // 1. Categorized + posted JE -> unlink reverses JE and closes posting as reversed.
    let txn_posted = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "u_posted",
        "2026-01-15",
        -5_000,
        Some("A"),
        app.now(),
    )
    .await;
    let je_posted = create_je(
        &app,
        &owner,
        co,
        "2026-01-15",
        "Owned posted",
        expense,
        bank,
        5_000,
        true,
    )
    .await;
    link_txn(
        &app,
        co,
        txn_posted,
        TransactionStatus::Categorized,
        je_posted,
        person_id(&owner),
    )
    .await;

    // Must confirm.
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.unlink", json!({ "id": txn_posted }))
                .await
        ),
        "needs_confirmation"
    );

    let unlinked_posted = TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.unlink", json!({ "id": txn_posted }))
            .await,
    );
    assert_eq!(unlinked_posted["transaction"]["status"], "pending");
    assert!(unlinked_posted["transaction"]["journal_entry_id"].is_null());
    assert_eq!(unlinked_posted["journal_entry_action"], "reversed");
    assert!(unlinked_posted["reversal_entry_id"].is_string());
    assert_eq!(unlinked_posted["closed_posting"]["lifecycle_status"], "reversed");
    assert_eq!(unlinked_posted["closed_posting"]["end_reason"], "transaction_unlinked");

    let je_after = TestApp::ok(app.run(&owner, co, "journal.get", json!({ "id": je_posted })).await);
    assert_eq!(je_after["journal_entry"]["status"], "reversed");

    // Durable posting history is preserved on get and blocks deletion!
    let detail = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": txn_posted }))
            .await,
    );
    assert_eq!(detail["postings"].as_array().unwrap().len(), 1);
    assert_eq!(
        code(
            app.preview(&owner, co, "bank_transaction.delete", json!({ "id": txn_posted }))
                .await
        ),
        "transaction_has_posting_history"
    );

    // 2. Categorized + draft JE -> unlink deletes draft JE and closes posting as voided.
    let txn_draft = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "u_draft",
        "2026-01-16",
        -3_000,
        Some("B"),
        app.now(),
    )
    .await;
    let je_draft = create_je(
        &app,
        &owner,
        co,
        "2026-01-16",
        "Owned draft",
        expense,
        bank,
        3_000,
        false,
    )
    .await;
    link_txn(
        &app,
        co,
        txn_draft,
        TransactionStatus::Categorized,
        je_draft,
        person_id(&owner),
    )
    .await;

    let unlinked_draft = TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.unlink", json!({ "id": txn_draft }))
            .await,
    );
    assert_eq!(unlinked_draft["transaction"]["status"], "pending");
    assert_eq!(unlinked_draft["journal_entry_action"], "deleted");
    assert_eq!(unlinked_draft["closed_posting"]["lifecycle_status"], "voided");
    assert_eq!(unlinked_draft["closed_posting"]["end_reason"], "transaction_unlinked");
    assert_eq!(
        code(app.run(&owner, co, "journal.get", json!({ "id": je_draft })).await),
        "not_found"
    );
    let draft_detail = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": txn_draft }))
            .await,
    );
    assert_eq!(draft_detail["postings"].as_array().unwrap().len(), 1);
    assert_eq!(draft_detail["postings"][0]["journal_entry_id"], je_draft.to_string());

    // 3. Matched + posted JE -> unlink only detaches (JE remains posted, posting voided).
    let txn_matched = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "u_matched",
        "2026-01-17",
        -5_790,
        Some("C"),
        app.now(),
    )
    .await;
    let je_matched = create_je(
        &app,
        &owner,
        co,
        "2026-01-17",
        "Existing JE",
        expense,
        bank,
        5_790,
        true,
    )
    .await;
    link_txn(
        &app,
        co,
        txn_matched,
        TransactionStatus::Matched,
        je_matched,
        person_id(&owner),
    )
    .await;

    let unlinked_matched = TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.unlink", json!({ "id": txn_matched }))
            .await,
    );
    assert_eq!(unlinked_matched["transaction"]["status"], "pending");
    assert_eq!(unlinked_matched["journal_entry_action"], "detached");
    assert_eq!(unlinked_matched["closed_posting"]["lifecycle_status"], "voided");
    assert_eq!(unlinked_matched["closed_posting"]["end_reason"], "transaction_unlinked");

    let je_matched_after = TestApp::ok(app.run(&owner, co, "journal.get", json!({ "id": je_matched })).await);
    assert_eq!(je_matched_after["journal_entry"]["status"], "posted");

    // 4. Direct journal.reverse also detaches linked bank transaction with reason journal_entry_reversed.
    let txn_rev = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "u_rev",
        "2026-01-18",
        -2_000,
        Some("D"),
        app.now(),
    )
    .await;
    let je_rev = create_je(&app, &owner, co, "2026-01-18", "Direct rev", expense, bank, 2_000, true).await;
    link_txn(
        &app,
        co,
        txn_rev,
        TransactionStatus::Categorized,
        je_rev,
        person_id(&owner),
    )
    .await;

    TestApp::ok(
        app.confirm(&owner, co, "journal.reverse", json!({ "id": je_rev }))
            .await,
    );
    let rev_detail = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": txn_rev }))
            .await,
    );
    assert_eq!(rev_detail["transaction"]["status"], "pending");
    assert!(rev_detail["transaction"]["journal_entry_id"].is_null());
    assert_eq!(rev_detail["postings"][0]["lifecycle_status"], "reversed");
    assert_eq!(rev_detail["postings"][0]["end_reason"], "journal_entry_reversed");
}

#[tokio::test]
async fn delete_and_bulk_delete_enforce_editor_person_only_and_no_posting_history() {
    let Some(app) = TestApp::new().await else { return };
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
        json!({ "number": "6100", "name": "Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    let pending_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "d1",
        "2026-01-10",
        -1_000,
        Some("P"),
        app.now(),
    )
    .await;
    let ignored_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "d2",
        "2026-01-11",
        -2_000,
        Some("I"),
        app.now(),
    )
    .await;
    let cat_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "d3",
        "2026-01-12",
        -3_000,
        Some("C"),
        app.now(),
    )
    .await;
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": ignored_id }))
            .await,
    );
    let je = create_je(&app, &owner, co, "2026-01-12", "Cat", expense, bank, 3_000, true).await;
    link_txn(&app, co, cat_id, TransactionStatus::Categorized, je, person_id(&owner)).await;

    // Viewer refused, agent refused (person_only), unconfirmed refused.
    assert_eq!(
        code(
            app.preview(&viewer, co, "bank_transaction.delete", json!({ "id": pending_id }))
                .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.preview(&agent, co, "bank_transaction.delete", json!({ "id": pending_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.delete", json!({ "id": pending_id }))
                .await
        ),
        "needs_confirmation"
    );
    assert_eq!(
        code(
            app.preview(&owner, co, "bank_transaction.delete", json!({ "id": cat_id }))
                .await
        ),
        "cannot_delete_transaction"
    );

    // Confirm single delete on pending row.
    let del = TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.delete", json!({ "id": pending_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(
        code(
            app.run(&owner, co, "bank_transaction.get", json!({ "id": pending_id }))
                .await
        ),
        "not_found"
    );

    // Bulk delete deletes ignored row while refusing categorized row.
    let bdel = TestApp::ok(
        app.confirm(
            &owner,
            co,
            "bank_transaction.bulk_delete",
            json!({ "ids": [ignored_id, cat_id] }),
        )
        .await,
    );
    assert_eq!(bdel["successes"], json!([ignored_id]));
    assert_eq!(bdel["failures"].as_array().unwrap().len(), 1);
    assert_eq!(bdel["failures"][0]["code"], "cannot_delete_transaction");
}

#[tokio::test]
async fn db_triggers_enforce_immutability_transitions_and_one_active_posting() {
    let Some(app) = TestApp::new().await else { return };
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
    let expense = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "6100", "name": "Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    let txn_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "imm_1",
        "2026-01-15",
        -5_000,
        Some("ORIG"),
        app.now(),
    )
    .await;
    let je1 = create_je(&app, &owner, co, "2026-01-15", "JE 1", expense, bank, 5_000, true).await;
    let je2 = create_je(&app, &owner, co, "2026-01-15", "JE 2", expense, bank, 5_000, true).await;

    // Raw SQL cannot mutate amount_cents, posted_on, or external_id.
    let mut tx = app.store.begin(co).await.unwrap();
    assert!(
        sqlx::query("UPDATE imported_transactions SET amount_cents = -9999 WHERE id = $1")
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(co).await.unwrap();
    assert!(
        sqlx::query("UPDATE imported_transactions SET posted_on = '2026-02-01' WHERE id = $1")
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(co).await.unwrap();
    assert!(
        sqlx::query("UPDATE imported_transactions SET external_id = 'tampered' WHERE id = $1")
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();

    // Link txn to je1; then DB forbids categorized -> ignored and second active posting.
    link_txn(&app, co, txn_id, TransactionStatus::Categorized, je1, person_id(&owner)).await;

    let mut tx = app.store.begin(co).await.unwrap();
    assert!(
        sqlx::query("UPDATE imported_transactions SET status = 'ignored', journal_entry_id = NULL WHERE id = $1")
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();

    let mut tx = app.store.begin(co).await.unwrap();
    let second_active = sqlx::query(
        "INSERT INTO transaction_postings (id, company_id, imported_transaction_id, journal_entry_id, lifecycle_status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'active', $5, $5)",
    )
    .bind(visibooks_store::new_id())
    .bind(co)
    .bind(txn_id)
    .bind(je2)
    .bind(app.now())
    .execute(&mut *tx)
    .await;
    assert!(
        second_active.is_err(),
        "partial unique index must block two active postings"
    );
    tx.rollback().await.unwrap();

    // DB forbids deleting a transaction_postings row.
    let mut tx = app.store.begin(co).await.unwrap();
    assert!(
        sqlx::query("DELETE FROM transaction_postings WHERE imported_transaction_id = $1")
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn mcp_list_pending_transactions_filters_pending_inbox_with_rails_aliases() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    let (_, key) = app.agent(co, &owner, &[Permission::Read]).await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    let pending_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "m1",
        "2026-01-12",
        -4_200,
        Some("STAPLES #42"),
        app.now(),
    )
    .await;
    let ignored_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "m2",
        "2026-01-12",
        -4_200,
        Some("STAPLES IGNORED"),
        app.now(),
    )
    .await;
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": ignored_id }))
            .await,
    );

    // Filter with Rails aliases `q`, `since`, `until`, `amount_minor`, `entity`.
    let res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "list_pending_transactions",
                "arguments": {
                    "entity": "Legacy Name",
                    "q": "staples",
                    "since": "2026-01-01",
                    "until": "2026-01-31",
                    "amount_minor": -4_200
                }
            }
        }),
    )
    .await;
    let sc = &res["result"]["structuredContent"];
    assert_eq!(sc["count"], 1);
    assert_eq!(sc["transactions"][0]["id"], pending_id.to_string());
    assert_eq!(sc["transactions"][0]["amount_cents"], -4_200);

    // Non-matching query returns 0.
    let miss = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "list_pending_transactions",
                "arguments": { "q": "zzz" }
            }
        }),
    )
    .await;
    assert_eq!(miss["result"]["structuredContent"]["count"], 0);
}

#[tokio::test]
async fn bank_transaction_and_journal_entry_lineage_tracks_posting_links() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Lineage Owner").await;
    let co = app.company(&owner).await;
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
        json!({ "number": "6100", "name": "Supplies", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;
    let (conn_id, feed_id) = setup_csv_feed(&app, &owner, co, bank).await;

    let txn_id = insert_txn(
        &app,
        co,
        conn_id,
        feed_id,
        "lin_1",
        "2026-01-15",
        -7_500,
        Some("OFFICE DEPOT"),
        app.now(),
    )
    .await;
    let je_id = create_je(
        &app,
        &owner,
        co,
        "2026-01-15",
        "Office Depot",
        expense,
        bank,
        7_500,
        true,
    )
    .await;
    link_txn(
        &app,
        co,
        txn_id,
        TransactionStatus::Categorized,
        je_id,
        person_id(&owner),
    )
    .await;

    // Resolve lineage by bank_transaction_id while linked.
    let txn_lin = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "bank_transaction_id": txn_id }))
            .await,
    );
    assert_eq!(txn_lin["subject"], json!({ "type": "bank_transaction", "id": txn_id }));
    assert_eq!(txn_lin["lifecycle"]["status"], "active");
    assert_eq!(txn_lin["lifecycle"]["transaction_status"], "categorized");
    assert_eq!(txn_lin["evidence"]["posting_links"].as_array().unwrap().len(), 1);
    assert_eq!(txn_lin["evidence"]["posting_links"][0]["lifecycle_status"], "active");
    assert_eq!(
        txn_lin["evidence"]["posting_links"][0]["journal_entry_id"],
        je_id.to_string()
    );

    // Resolve lineage by journal_entry_id and confirm posting_links + bank origin appear.
    let je_lin = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "journal_entry_id": je_id }))
            .await,
    );
    assert_eq!(je_lin["evidence"]["posting_links"].as_array().unwrap().len(), 1);
    assert_eq!(
        je_lin["evidence"]["posting_links"][0]["imported_transaction_id"],
        txn_id.to_string()
    );
    assert!(
        je_lin["origin"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["relationship"] == "bank_transaction_posting" && o["record"]["id"] == txn_id.to_string())
    );

    // Unlink -> lineage still keeps the historical reversed posting link.
    TestApp::ok(
        app.confirm(&owner, co, "bank_transaction.unlink", json!({ "id": txn_id }))
            .await,
    );
    let after_lin = TestApp::ok(
        app.run(&owner, co, "ledger.lineage", json!({ "bank_transaction_id": txn_id }))
            .await,
    );
    assert_eq!(after_lin["lifecycle"]["status"], "pending");
    assert_eq!(after_lin["lifecycle"]["transaction_status"], "pending");
    assert_eq!(after_lin["evidence"]["posting_links"].as_array().unwrap().len(), 1);
    assert_eq!(
        after_lin["evidence"]["posting_links"][0]["lifecycle_status"],
        "reversed"
    );
    assert_eq!(
        after_lin["evidence"]["posting_links"][0]["end_reason"],
        "transaction_unlinked"
    );
}
