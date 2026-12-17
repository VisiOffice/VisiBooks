//! Integration tests for CSV-to-live feed overlap review (Issue #49),
//! porting `spec/requests/api/books/feed_overlaps_spec.rb` and
//! `spec/services/books/feed_overlap_concurrency_spec.rb`, plus persisted
//! overlap-hold state and post-import automation hold verification.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration, NaiveDate};
use common::{TestApp, code};
use serde_json::{Value, json};
use sqlx::Row;
use tokio::sync::Barrier;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider, default_features};
use visibooks_domain::feed_overlap::{OverlapDecisionKind, OverlapHoldStatus, RESOLUTION_FEED_OVERLAP_DUPLICATE};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};
use visibooks_store::events::{self, ListEventsFilter};
use visibooks_store::feed_overlaps;

fn b64(s: &str) -> String {
    BASE64_STANDARD.encode(s.as_bytes())
}

struct OverlapFixture {
    owner: Actor,
    company: Uuid,
    account_id: Uuid,
    expense_id: Uuid,
    csv_conn_id: Uuid,
    csv_feed_id: Uuid,
    live_conn_id: Uuid,
    live_feed_id: Uuid,
}

async fn setup_fixture(app: &TestApp) -> OverlapFixture {
    let owner = app.person("Overlap Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let checking = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({ "name": "Operating Checking", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let account_id = Uuid::parse_str(checking["account"]["id"].as_str().unwrap()).unwrap();

    let expense = TestApp::ok(
        app.run(
            &owner,
            company,
            "account.create",
            json!({ "name": "Office Supplies", "account_type": "expense" }),
        )
        .await,
    );
    let expense_id = Uuid::parse_str(expense["account"]["id"].as_str().unwrap()).unwrap();

    let csv_conn = TestApp::ok(
        app.run(
            &owner,
            company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [account_id] }),
        )
        .await,
    );
    let csv_conn_id = Uuid::parse_str(csv_conn["connection"]["id"].as_str().unwrap()).unwrap();
    let csv_feed_id = Uuid::parse_str(csv_conn["connection"]["feed_accounts"][0]["id"].as_str().unwrap()).unwrap();

    let mut tx = app.store.begin(company).await.unwrap();
    let live_conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name: "Live Bank",
            provider: Provider::StripeFc,
            status: ConnectionStatus::Active,
            external_ref: Some(&format!("live_conn_{company}")),
            features: &default_features(),
        },
        app.now(),
    )
    .await
    .unwrap();
    let live_feed = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: live_conn.id,
            external_account_id: &format!("fa_live_{company}"),
            account_id: Some(account_id),
            name: "Live Checking",
            kind: FeedAccountKind::Bank,
            mask: Some("1234"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    OverlapFixture {
        owner,
        company,
        account_id,
        expense_id,
        csv_conn_id,
        csv_feed_id,
        live_conn_id: live_conn.id,
        live_feed_id: live_feed.id,
    }
}

async fn seed_txn(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    feed_id: Uuid,
    posted_on: &str,
    amount_cents: i64,
    description: &str,
) -> Uuid {
    let ext = format!("ext_{}", Uuid::now_v7());
    let mut tx = app.store.begin(company).await.unwrap();
    let out = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn_id,
            feed_account_id: feed_id,
            external_id: &ext,
            posted_on: NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap(),
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    out.into_transaction().id
}

async fn preview_overlaps(app: &TestApp, actor: &Actor, company: Uuid, feed_id: Uuid, after: Option<Uuid>) -> Value {
    let mut input = json!({ "feed_account_id": feed_id });
    if let Some(cursor) = after {
        input["after"] = json!(cursor);
    }
    TestApp::ok(app.run(actor, company, "feed_overlap.candidates", input).await)
}

async fn decide_overlap(
    app: &TestApp,
    actor: &Actor,
    company: Uuid,
    feed_id: Uuid,
    row: &Value,
    decision: &str,
    original_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let mut input = json!({
        "feed_account_id": feed_id,
        "transaction_id": row["incoming"]["id"],
        "token": row["token"],
        "decision": decision,
    });
    if let Some(oid) = original_id {
        input["original_transaction_id"] = json!(oid);
    }
    app.confirm(actor, company, "feed_overlap.decide", input).await
}

async fn count_decisions(app: &TestApp, company: Uuid) -> i64 {
    let mut tx = app.store.begin(company).await.unwrap();
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM feed_overlap_decisions")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    tx.rollback().await.unwrap();
    n
}

async fn get_txn(app: &TestApp, company: Uuid, id: Uuid) -> bank_transactions::ImportedTransaction {
    let mut tx = app.store.begin(company).await.unwrap();
    let t = bank_transactions::get(&mut tx, id).await.unwrap().unwrap();
    tx.rollback().await.unwrap();
    t
}

async fn list_events_by_kind(app: &TestApp, company: Uuid, kind: &str) -> Vec<events::Event> {
    let mut tx = app.store.begin(company).await.unwrap();
    let evs = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some(kind),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    evs.events
}

// ── Ported from spec/requests/api/books/feed_overlaps_spec.rb ─────────────────

#[tokio::test]
async fn shows_both_descriptions_and_accounting_state_without_changing_transactions() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "CSV Coffee",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Live Coffee",
    )
    .await;

    // Mark original resolved with owner_allocation resolution_type.
    let mut tx = app.store.begin(fx.company).await.unwrap();
    sqlx::query(
        "UPDATE imported_transactions SET status = 'resolved', resolution_type = 'owner_allocation', updated_at = $2 WHERE id = $1",
    )
    .bind(original)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert_eq!(data["ledger"]["id"], json!(fx.account_id));
    assert_eq!(data["date_window"], 3);
    assert_eq!(data["rows"].as_array().unwrap().len(), 1);
    let cand = &data["rows"][0]["candidates"][0];
    assert_eq!(cand["id"], json!(original));
    assert_eq!(cand["status"], "resolved");
    assert_eq!(cand["resolution_type"], "owner_allocation");
    assert_eq!(cand["description"], "CSV Coffee");
    assert_eq!(data["rows"][0]["incoming"]["description"], "Live Coffee");

    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(count_decisions(&app, fx.company).await, 0);
}

#[tokio::test]
async fn excludes_only_selected_pending_live_row_and_audits_original_reference() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Test transaction",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Test transaction",
    )
    .await;

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    let row = &data["rows"][0];
    let res = TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            row,
            "exclude",
            Some(original),
        )
        .await,
    );
    assert_eq!(res["decision"], "exclude");
    assert_eq!(res["transaction_id"], json!(incoming));

    let inc = get_txn(&app, fx.company, incoming).await;
    let orig = get_txn(&app, fx.company, original).await;
    assert_eq!(inc.status, TransactionStatus::Ignored);
    assert_eq!(inc.resolution_type.as_deref(), Some(RESOLUTION_FEED_OVERLAP_DUPLICATE));
    assert_eq!(orig.status, TransactionStatus::Pending);

    let mut tx = app.store.begin(fx.company).await.unwrap();
    let dec = feed_overlaps::find_decision_for_incoming(&mut tx, incoming)
        .await
        .unwrap()
        .expect("saved decision");
    assert_eq!(dec.decision, OverlapDecisionKind::Exclude);
    assert_eq!(dec.original_transaction_id, Some(original));
    let holds = feed_overlaps::list_holds(&mut tx).await.unwrap();
    assert!(holds.is_empty(), "excluded incoming row should remove its hold");
    tx.rollback().await.unwrap();

    let evs = list_events_by_kind(&app, fx.company, "feed_overlap_reviewed").await;
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].payload["decision"], "exclude");
    assert_eq!(evs[0].payload["incoming_transaction_id"], json!(incoming));
    assert_eq!(evs[0].payload["original_transaction_id"], json!(original));
    let Actor::Person { person_id } = fx.owner else {
        unreachable!()
    };
    assert_eq!(evs[0].actor_id, Some(person_id));
}

#[tokio::test]
async fn remembers_keep_as_distinct_and_reshows_when_new_csv_evidence_arrives() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let _original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "First purchase",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "First purchase",
    )
    .await;

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &data["rows"][0],
            "keep",
            None,
        )
        .await,
    );

    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );

    // Persisted hold is marked `kept` and preview hides the row.
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let holds = feed_overlaps::list_holds(&mut tx).await.unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].hold_status, OverlapHoldStatus::Kept);
    tx.rollback().await.unwrap();

    let after_keep = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert!(after_keep["rows"].as_array().unwrap().is_empty());

    // New CSV evidence arrives -> persisted hold becomes dirty and row reappears!
    let _second_csv = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Another possible purchase",
    )
    .await;

    let mut tx = app.store.begin(fx.company).await.unwrap();
    let holds_after = feed_overlaps::list_holds(&mut tx).await.unwrap();
    assert_eq!(holds_after[0].hold_status, OverlapHoldStatus::Dirty);
    tx.rollback().await.unwrap();

    let refreshed = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert_eq!(refreshed["rows"].as_array().unwrap().len(), 1);
    assert_eq!(refreshed["rows"][0]["candidates"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn does_not_reuse_one_original_to_exclude_two_equal_repeat_purchases() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Repeat",
    )
    .await;
    let _first = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Repeat",
    )
    .await;
    let second = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Repeat",
    )
    .await;

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert_eq!(data["rows"].as_array().unwrap().len(), 2);
    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &data["rows"][0],
            "exclude",
            Some(original),
        )
        .await,
    );

    let after = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert!(after["rows"].as_array().unwrap().is_empty());
    assert_eq!(
        get_txn(&app, fx.company, second).await.status,
        TransactionStatus::Pending
    );
}

#[tokio::test]
async fn compares_signed_amounts_within_three_days_excluding_ignored_csv_rows() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Ignored orig",
    )
    .await;
    let _incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Incoming",
    )
    .await;

    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "bank_transaction.ignore",
            json!({ "id": original }),
        )
        .await,
    );
    // Opposite sign (+5000), outside window (+4 days), and inside boundary (+3 days).
    let _wrong_sign = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        5000,
        "Opposite sign",
    )
    .await;
    let _too_far = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-14",
        -5000,
        "Too far",
    )
    .await;
    let valid = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-13",
        -5000,
        "Valid boundary",
    )
    .await;

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    let cand_ids: Vec<Uuid> = data["rows"][0]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| Uuid::parse_str(c["id"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(cand_ids, vec![valid]);
}

#[tokio::test]
async fn never_compares_another_ledger_another_company_or_another_live_feed() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let _incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Live 1",
    )
    .await;
    // Another row on the same live feed must never match as a CSV candidate.
    let _live_peer = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Live 2",
    )
    .await;

    // A CSV feed mapped to a different GL account in the same company.
    let other_acct = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "account.create",
            json!({ "name": "Savings", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let other_acct_id = Uuid::parse_str(other_acct["account"]["id"].as_str().unwrap()).unwrap();
    let other_csv_conn = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "connection.create",
            json!({ "provider": "csv", "account_ids": [other_acct_id] }),
        )
        .await,
    );
    let other_csv_feed = other_csv_conn["connection"]["feed_accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["account_id"] == json!(other_acct_id))
        .unwrap();
    let other_csv_feed_id = Uuid::parse_str(other_csv_feed["id"].as_str().unwrap()).unwrap();
    let _other_ledger_csv = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        other_csv_feed_id,
        "2026-02-10",
        -5000,
        "Other GL CSV",
    )
    .await;

    // Another company's CSV row (isolated by RLS).
    let fx2 = setup_fixture(&app).await;
    let _foreign_csv = seed_txn(
        &app,
        fx2.company,
        fx2.csv_conn_id,
        fx2.csv_feed_id,
        "2026-02-10",
        -5000,
        "Foreign Co CSV",
    )
    .await;

    let data = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert!(data["rows"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_stale_incoming_status_and_consumed_original_with_409() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc 1",
    )
    .await;

    // 1. Stale incoming status -> 409 stale_evidence.
    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    let mut tx = app.store.begin(fx.company).await.unwrap();
    sqlx::query("UPDATE imported_transactions SET status = 'resolved', updated_at = $2 WHERE id = $1")
        .bind(incoming)
        .bind(app.now() + Duration::seconds(1))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let err = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status(), StatusCode::CONFLICT);
    assert_eq!(err.code(), "stale_evidence");
    assert_eq!(count_decisions(&app, fx.company).await, 0);

    // Restore incoming back to pending, add a second live row, and test consumed original -> 409.
    let mut tx = app.store.begin(fx.company).await.unwrap();
    sqlx::query("UPDATE imported_transactions SET status = 'pending', updated_at = $2 WHERE id = $1")
        .bind(incoming)
        .bind(app.now() + Duration::seconds(2))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let second = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc 2",
    )
    .await;
    let rows = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"]
        .as_array()
        .unwrap()
        .clone();
    let row1 = rows.iter().find(|r| r["incoming"]["id"] == json!(incoming)).unwrap();
    let row2 = rows.iter().find(|r| r["incoming"]["id"] == json!(second)).unwrap();

    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            row1,
            "exclude",
            Some(original),
        )
        .await,
    );
    let err2 = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        row2,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err2.status(), StatusCode::CONFLICT);
    assert_eq!(err2.code(), "stale_evidence");
    assert_eq!(
        get_txn(&app, fx.company, second).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(count_decisions(&app, fx.company).await, 1);
}

#[tokio::test]
async fn does_not_mutate_twice_on_repeated_save_and_supports_review_after_restore() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc",
    )
    .await;

    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(original),
        )
        .await,
    );

    // Repeating save fails with 409 and emits no second event.
    let err = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status(), StatusCode::CONFLICT);
    assert_eq!(
        list_events_by_kind(&app, fx.company, "feed_overlap_reviewed")
            .await
            .len(),
        1
    );

    // Agents cannot restore an overlap-excluded row.
    let (agent, _) = app
        .agent(
            fx.company,
            &fx.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    assert_eq!(
        code(
            app.run(
                &agent,
                fx.company,
                "bank_transaction.restore",
                json!({ "id": incoming })
            )
            .await
        ),
        "person_only"
    );

    // Person restores the excluded row -> decision deleted, marker cleared, restore event emitted.
    app.set_now(app.now() + Duration::seconds(5));
    let restored = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "bank_transaction.restore",
            json!({ "id": incoming }),
        )
        .await,
    );
    assert_eq!(restored["transaction"]["status"], "pending");
    assert!(restored["transaction"]["resolution_type"].is_null());
    assert_eq!(count_decisions(&app, fx.company).await, 0);

    let evs = list_events_by_kind(&app, fx.company, "feed_overlap_reviewed").await;
    assert_eq!(evs.len(), 2);
    let restore_ev = evs
        .iter()
        .find(|e| e.payload["decision"] == "restore")
        .expect("restore event");
    assert_eq!(restore_ev.payload["incoming_transaction_id"], json!(incoming));
    assert_eq!(restore_ev.payload["original_transaction_id"], json!(original));
    assert_eq!(restore_ev.payload["previous_decision"], "exclude");

    // Original reservation was released: a new live row can see it too.
    let later = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Later",
    )
    .await;
    let rows_after = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    let shown_ids: Vec<Uuid> = rows_after["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Uuid::parse_str(r["incoming"]["id"].as_str().unwrap()).unwrap())
        .collect();
    assert!(shown_ids.contains(&incoming));
    assert!(shown_ids.contains(&later));

    // Re-review incoming as `keep`.
    let inc_row = rows_after["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["incoming"]["id"] == json!(incoming))
        .unwrap();
    TestApp::ok(decide_overlap(&app, &fx.owner, fx.company, fx.live_feed_id, inc_row, "keep", None).await);
    assert_eq!(get_txn(&app, fx.company, incoming).await.resolution_type, None);

    let final_ids: Vec<Uuid> = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Uuid::parse_str(r["incoming"]["id"].as_str().unwrap()).unwrap())
        .collect();
    assert!(!final_ids.contains(&incoming));
    assert!(final_ids.contains(&later));
}

#[tokio::test]
async fn bulk_delete_cascades_decisions_and_nullifies_deleted_originals_and_actors() {
    let Some(app) = TestApp::new().await else { return };

    // 1. Bulk delete of incoming row after keep and after exclude cascades decision.
    for choice in ["keep", "exclude"] {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;
        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
        let orig_arg = (choice == "exclude").then_some(orig);
        TestApp::ok(decide_overlap(&app, &fx.owner, fx.company, fx.live_feed_id, &row, choice, orig_arg).await);

        let del = TestApp::ok(
            app.confirm(
                &fx.owner,
                fx.company,
                "bank_transaction.bulk_delete",
                json!({ "ids": [inc] }),
            )
            .await,
        );
        assert!(del["failures"].as_array().unwrap().is_empty());
        assert_eq!(del["successes"], json!([inc]));
        assert_eq!(count_decisions(&app, fx.company).await, 0);
    }

    // 2. Deleting original nullifies original_transaction_id without hiding fresh candidates.
    let fx = setup_fixture(&app).await;
    let orig = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let inc = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc",
    )
    .await;
    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await,
    );

    let del = TestApp::ok(
        app.confirm(
            &fx.owner,
            fx.company,
            "bank_transaction.bulk_delete",
            json!({ "ids": [orig] }),
        )
        .await,
    );
    assert!(del["failures"].as_array().unwrap().is_empty());
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let dec = feed_overlaps::find_decision_for_incoming(&mut tx, inc)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dec.original_transaction_id, None);
    tx.rollback().await.unwrap();

    let fresh = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Fresh CSV",
    )
    .await;
    let _fresh_live = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Fresh Live",
    )
    .await;
    let after = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    let cand_ids: Vec<Uuid> = after["rows"][0]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| Uuid::parse_str(c["id"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(cand_ids, vec![fresh]);

    // 3. Deleting actor person nullifies actor_id on retained decision.
    let temp_acct = app.person("Temp Accountant").await;
    app.grant(fx.company, &temp_acct, Role::Accountant).await;
    let row_keep = after["rows"][0].clone();
    let live_id = Uuid::parse_str(row_keep["incoming"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(decide_overlap(&app, &temp_acct, fx.company, fx.live_feed_id, &row_keep, "keep", None).await);

    let Actor::Person { person_id } = temp_acct else {
        unreachable!()
    };
    let mut tx = app.store.begin_unscoped().await.unwrap();
    sqlx::query("DELETE FROM grants WHERE person_id = $1")
        .bind(person_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM people WHERE id = $1")
        .bind(person_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = app.store.begin(fx.company).await.unwrap();
    let kept_dec = feed_overlaps::find_decision_for_incoming(&mut tx, live_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept_dec.actor_id, None);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn includes_pre_ledger_csv_history_and_holds_only_incoming_from_automation() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Pre-ledger",
    )
    .await;
    let ordinary_ignored = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Ordinary ignored",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Live row",
    )
    .await;

    let mut tx = app.store.begin(fx.company).await.unwrap();
    sqlx::query(
        "UPDATE imported_transactions SET status = 'ignored', resolution_type = 'pre_ledger', updated_at = $2 WHERE id = $1",
    )
    .bind(original)
    .bind(app.now())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE imported_transactions SET status = 'ignored', updated_at = $2 WHERE id = $1")
        .bind(ordinary_ignored)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Deferred IDs include only the incoming row (original is ignored pre_ledger, not pending).
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let deferred = feed_overlaps::list_held_deferred_transaction_ids(&mut tx)
        .await
        .unwrap();
    assert_eq!(deferred, vec![incoming]);
    tx.rollback().await.unwrap();

    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    assert_eq!(row["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(row["candidates"][0]["id"], json!(original));
    assert_eq!(row["candidates"][0]["resolution_type"], "pre_ledger");

    TestApp::ok(
        decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(original),
        )
        .await,
    );
    assert_eq!(
        get_txn(&app, fx.company, original).await.resolution_type.as_deref(),
        Some("pre_ledger")
    );
}

#[tokio::test]
async fn holds_unresolved_rows_in_csv_confirm_and_automation_run_then_releases_on_keep_and_reholds_on_change() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Test transaction",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Test transaction",
    )
    .await;

    // Auto-apply rule matching "Test transaction".
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "rule.create",
            json!({
                "name": "Auto Office Rule",
                "description_pattern": "Test transaction",
                "rule_action": "categorize",
                "category_account_id": fx.expense_id,
                "active": true,
                "auto_apply": true,
            }),
        )
        .await,
    );

    // 1. Confirming an unrelated CSV upload triggers post-import automation;
    //    both overlapping rows stay pending and import_completed reports overlap_review_deferred: 2.
    let csv_body = "Date,Description,Amount\n2026-02-01,Unrelated upload,-12.00\n";
    let prev = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "feed_csv_upload.preview",
            json!({
                "feed_account_id": fx.csv_feed_id,
                "filename": "fixture.csv",
                "content_base64": b64(csv_body),
            }),
        )
        .await,
    );
    let upload_id = Uuid::parse_str(prev["feed_csv_upload"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "feed_csv_upload.confirm",
            json!({ "id": upload_id, "row_indices": [0] }),
        )
        .await,
    );
    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(
        get_txn(&app, fx.company, original).await.status,
        TransactionStatus::Pending
    );
    let import_evs = list_events_by_kind(&app, fx.company, "import_completed").await;
    assert_eq!(import_evs.last().unwrap().payload["overlap_review_deferred"], 2);

    // 2. Direct `automation.run` also holds both sides (even with transfer counterpart and AI enabled).
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "settings.update",
            json!({ "ai_enabled": true, "ai_categorization_enabled": true }),
        )
        .await,
    );
    let counterpart_acct = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "account.create",
            json!({ "name": "Savings Transfer", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let counterpart_acct_id = Uuid::parse_str(counterpart_acct["account"]["id"].as_str().unwrap()).unwrap();
    let mut tx = app.store.begin(fx.company).await.unwrap();
    let counterpart_feed = connections::create_feed_account(
        &mut tx,
        fx.company,
        &NewFeedAccount {
            connection_id: fx.live_conn_id,
            external_account_id: &format!("fa_cp_{}", fx.company),
            account_id: Some(counterpart_acct_id),
            name: "Live Savings",
            kind: FeedAccountKind::Bank,
            mask: Some("9999"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Opposite-amount row on counterpart feed would match as a transfer if incoming/original weren't held.
    let _other = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        counterpart_feed.id,
        "2026-02-10",
        5000,
        "Transfer in",
    )
    .await;

    let report = TestApp::ok(app.run(&fx.owner, fx.company, "automation.run", json!({})).await);
    assert_eq!(report["overlap_review_deferred"], 2);
    assert_eq!(report["transfer_matches"], 0);
    assert_eq!(report["auto_applied"], 0);
    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(
        get_txn(&app, fx.company, original).await.status,
        TransactionStatus::Pending
    );

    // 3. Keep decision releases the hold -> automation.run now sees 0 deferred and processes the rows!
    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    TestApp::ok(decide_overlap(&app, &fx.owner, fx.company, fx.live_feed_id, &row, "keep", None).await);

    // Before running automation, add a second matching CSV row to prove changed evidence RE-HOLDS!
    let extra_csv = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Unrelated desc so rule does not match",
    )
    .await;
    let reheld_report = TestApp::ok(app.run(&fx.owner, fx.company, "automation.run", json!({})).await);
    assert_eq!(reheld_report["overlap_review_deferred"], 3);
    assert_eq!(reheld_report["auto_applied"], 0);
    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(
        get_txn(&app, fx.company, original).await.status,
        TransactionStatus::Pending
    );

    // Delete the extra CSV row -> evidence returns to exact kept digest -> dirty hold re-evaluates to kept!
    TestApp::ok(
        app.confirm(
            &fx.owner,
            fx.company,
            "bank_transaction.delete",
            json!({ "id": extra_csv }),
        )
        .await,
    );
    let released_report = TestApp::ok(app.run(&fx.owner, fx.company, "automation.run", json!({})).await);
    assert_eq!(released_report["overlap_review_deferred"], 0);
    assert!(
        released_report["transfer_matches"].as_u64().unwrap() >= 1
            || released_report["auto_applied"].as_u64().unwrap() >= 1
    );
}

#[tokio::test]
async fn refuses_exclusion_with_every_existing_linked_record_blocker_including_added_after_preview() {
    let Some(app) = TestApp::new().await else { return };

    // 1. Active transfer match added after preview.
    {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;
        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();

        let other_acct = TestApp::ok(
            app.run(
                &fx.owner,
                fx.company,
                "account.create",
                json!({ "name": "Other Bank", "account_type": "asset", "sub_type": "cash" }),
            )
            .await,
        );
        let other_acct_id = Uuid::parse_str(other_acct["account"]["id"].as_str().unwrap()).unwrap();
        let mut tx = app.store.begin(fx.company).await.unwrap();
        let other_feed = connections::create_feed_account(
            &mut tx,
            fx.company,
            &NewFeedAccount {
                connection_id: fx.live_conn_id,
                external_account_id: &format!("fa_tr_{}", fx.company),
                account_id: Some(other_acct_id),
                name: "Other Live",
                kind: FeedAccountKind::Bank,
                mask: None,
                currency: "USD",
            },
            app.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let peer = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            other_feed.id,
            "2026-02-10",
            5000,
            "Peer",
        )
        .await;
        TestApp::ok(
            app.run(
                &fx.owner,
                fx.company,
                "transfer.create",
                json!({ "left_transaction_id": inc, "right_transaction_id": peer }),
            )
            .await,
        );

        let err = decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "exclusion_blocked");
        assert!(err.to_string().contains("linked records"));
        assert_eq!(get_txn(&app, fx.company, inc).await.status, TransactionStatus::Pending);
        assert_eq!(count_decisions(&app, fx.company).await, 0);
        let blockers =
            preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0]["exclusion_blockers"]
                .clone();
        assert_eq!(blockers, json!(["transfer match"]));
    }

    // 2. Attachment added after preview.
    {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;
        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();

        let att_id = visibooks_store::new_id();
        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query(
            "INSERT INTO attachments (
                 id, company_id, record_type, record_id, filename,
                 content_type, file_size_bytes, sha256, blob_key, created_at
             )
             VALUES ($1, $2, 'imported_transaction', $3, 'receipt.png', 'image/png', 16, $4, $5, $6)",
        )
        .bind(att_id)
        .bind(fx.company)
        .bind(inc)
        .bind("a".repeat(64))
        .bind(format!("test-blob-{att_id}"))
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let err = decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "exclusion_blocked");
        assert!(err.to_string().contains("linked records"));
        let blockers =
            preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0]["exclusion_blockers"]
                .clone();
        assert_eq!(blockers, json!(["attachment"]));
    }

    // 3. Pending agent proposal added after preview.
    {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;
        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();

        let (agent, _) = app
            .agent(fx.company, &fx.owner, &[Permission::Read, Permission::Prepare])
            .await;
        TestApp::ok(
            app.run(
                &agent,
                fx.company,
                "proposal.create",
                json!({
                    "kind": "categorization",
                    "rationale": "Propose categorizing office supplies expense",
                    "payload": {
                        "items": [{ "transaction_id": inc, "account_id": fx.expense_id }]
                    }
                }),
            )
            .await,
        );

        let err = decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "exclusion_blocked");
        let blockers =
            preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0]["exclusion_blockers"]
                .clone();
        assert_eq!(blockers, json!(["agent proposal"]));
    }

    // 4. Posting history (categorize -> unlink leaves durable transaction_postings row).
    {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;

        TestApp::ok(
            app.run(
                &fx.owner,
                fx.company,
                "bank_transaction.categorize",
                json!({ "id": inc, "account_id": fx.expense_id }),
            )
            .await,
        );
        TestApp::ok(
            app.confirm(&fx.owner, fx.company, "bank_transaction.unlink", json!({ "id": inc }))
                .await,
        );

        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
        assert_eq!(row["exclusion_blockers"], json!(["posting history"]));
        let err = decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "exclusion_blocked");
    }

    // 5. Loan payment linked to incoming row (added after preview).
    {
        let fx = setup_fixture(&app).await;
        let orig = seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            "Orig",
        )
        .await;
        let inc = seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -5000,
            "Inc",
        )
        .await;
        let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();

        let loan_liab = TestApp::ok(
            app.run(
                &fx.owner,
                fx.company,
                "account.create",
                json!({ "name": "Loan Payable", "account_type": "liability", "sub_type": "long_term_loan" }),
            )
            .await,
        );
        let loan_liab_id = Uuid::parse_str(loan_liab["account"]["id"].as_str().unwrap()).unwrap();
        let loan = TestApp::ok(
            app.run(
                &fx.owner,
                fx.company,
                "loan.create",
                json!({
                    "name": "Equipment Loan",
                    "principal_minor": 100_000,
                    "annual_rate_millipercent": 5000,
                    "term_months": 24,
                    "origination_date": "2026-01-10",
                    "first_payment_date": "2026-02-10",
                    "liability_account_id": loan_liab_id,
                    "interest_account_id": fx.expense_id,
                    "cash_account_id": fx.account_id,
                }),
            )
            .await,
        );
        let loan_id = Uuid::parse_str(loan["loan"]["id"].as_str().unwrap()).unwrap();
        let mut tx = app.store.begin(fx.company).await.unwrap();
        sqlx::query(
            "INSERT INTO loan_payments (
                 id, company_id, loan_id, period_number, payment_date,
                 interest_cents, principal_cents, extra_principal_cents, escrow_cents, total_cents,
                 imported_transaction_id, lifecycle_status, created_at, updated_at
             )
             VALUES ($1, $2, $3, 1, '2026-02-10', 1000, 4000, 0, 0, 5000, $4, 'active', $5, $5)",
        )
        .bind(visibooks_store::new_id())
        .bind(fx.company)
        .bind(loan_id)
        .bind(inc)
        .bind(app.now())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let err = decide_overlap(
            &app,
            &fx.owner,
            fx.company,
            fx.live_feed_id,
            &row,
            "exclude",
            Some(orig),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "exclusion_blocked");
        let blockers =
            preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0]["exclusion_blockers"]
                .clone();
        assert_eq!(blockers, json!(["loan payment"]));
    }
}

#[tokio::test]
async fn rejects_changed_originals_and_changed_mappings_with_409() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc",
    )
    .await;

    // 1. Original changes status -> 409 stale_evidence.
    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    app.set_now(app.now() + Duration::seconds(1));
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "bank_transaction.ignore",
            json!({ "id": original }),
        )
        .await,
    );
    let err = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status(), StatusCode::CONFLICT);
    assert_eq!(err.code(), "stale_evidence");

    // 2. Restore original, re-preview, then remap live feed to another GL account -> 409 stale_evidence.
    app.set_now(app.now() + Duration::seconds(1));
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "bank_transaction.restore",
            json!({ "id": original }),
        )
        .await,
    );
    let row2 = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();
    let other_acct = TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "account.create",
            json!({ "name": "Other Checking", "account_type": "asset", "sub_type": "cash" }),
        )
        .await,
    );
    let other_acct_id = Uuid::parse_str(other_acct["account"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &fx.owner,
            fx.company,
            "feed_account.map",
            json!({ "id": fx.live_feed_id, "account_id": other_acct_id }),
        )
        .await,
    );
    let err2 = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row2,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err2.status(), StatusCode::CONFLICT);
    assert_eq!(err2.code(), "stale_evidence");
    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
}

#[tokio::test]
async fn rejects_expired_or_tampered_token_and_forged_original_id() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc",
    )
    .await;

    let row = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"][0].clone();

    // Tampered token -> 409 stale_evidence.
    let mut bad_row = row.clone();
    bad_row["token"] = json!("fake.token");
    let err_tampered = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &bad_row,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err_tampered.status(), StatusCode::CONFLICT);
    assert_eq!(err_tampered.code(), "stale_evidence");

    // Forged original_transaction_id (incoming.id) -> 422 invalid_original_transaction.
    let err_forged = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row,
        "exclude",
        Some(incoming),
    )
    .await
    .unwrap_err();
    assert_eq!(err_forged.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err_forged.code(), "invalid_original_transaction");

    // Expired token (> 30 minutes later) -> 409 stale_evidence.
    app.set_now(app.now() + Duration::minutes(31));
    let err_expired = decide_overlap(
        &app,
        &fx.owner,
        fx.company,
        fx.live_feed_id,
        &row,
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err_expired.status(), StatusCode::CONFLICT);
    assert_eq!(err_expired.code(), "stale_evidence");
    assert_eq!(
        get_txn(&app, fx.company, incoming).await.status,
        TransactionStatus::Pending
    );
}

#[tokio::test]
async fn bounds_incoming_pages_and_candidate_lists_and_refuses_truncated_keep() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let _incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Overlap",
    )
    .await;
    for i in 0..50 {
        seed_txn(
            &app,
            fx.company,
            fx.live_conn_id,
            fx.live_feed_id,
            "2026-02-10",
            -100,
            &format!("Non-overlapping {i}"),
        )
        .await;
    }
    for i in 0..21 {
        seed_txn(
            &app,
            fx.company,
            fx.csv_conn_id,
            fx.csv_feed_id,
            "2026-02-10",
            -5000,
            &format!("CSV match {i}"),
        )
        .await;
    }

    let page1 = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await;
    assert_eq!(page1["scanned"], 50);
    let next_after = Uuid::parse_str(page1["next_after"].as_str().expect("next_after present")).unwrap();
    let row = &page1["rows"][0];
    assert_eq!(row["more_candidates"], true);
    assert_eq!(row["candidates"].as_array().unwrap().len(), 20);

    // Keep refused when truncated -> 422 candidates_truncated.
    let err = decide_overlap(&app, &fx.owner, fx.company, fx.live_feed_id, row, "keep", None)
        .await
        .unwrap_err();
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err.code(), "candidates_truncated");

    // Page 2 scans the remaining 1 row (no overlaps on page 2, next_after is null).
    let page2 = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, Some(next_after)).await;
    assert_eq!(page2["scanned"], 1);
    assert!(page2["rows"].as_array().unwrap().is_empty());
    assert!(page2["next_after"].is_null());
}

#[tokio::test]
async fn enforces_company_isolation_roles_person_only_and_csv_feed_refusal() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let _incoming = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc",
    )
    .await;

    // CSV feed itself is rejected for candidates (422 invalid_feed_account).
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "feed_overlap.candidates",
                json!({ "feed_account_id": fx.csv_feed_id }),
            )
            .await
        ),
        "invalid_feed_account"
    );

    // Stranger gets not_found.
    let stranger = app.person("Stranger").await;
    assert_eq!(
        code(
            app.run(
                &stranger,
                fx.company,
                "feed_overlap.candidates",
                json!({ "feed_account_id": fx.live_feed_id }),
            )
            .await
        ),
        "not_found"
    );

    // Another company cannot see this feed_account_id (not_found).
    let fx2 = setup_fixture(&app).await;
    assert_eq!(
        code(
            app.run(
                &fx2.owner,
                fx2.company,
                "feed_overlap.candidates",
                json!({ "feed_account_id": fx.live_feed_id }),
            )
            .await
        ),
        "not_found"
    );

    // Viewer can read candidates, cannot decide (403 forbidden).
    let viewer = app.person("Viewer").await;
    app.grant(fx.company, &viewer, Role::Viewer).await;
    let viewer_data = preview_overlaps(&app, &viewer, fx.company, fx.live_feed_id, None).await;
    assert_eq!(viewer_data["rows"].as_array().unwrap().len(), 1);
    let err_viewer = decide_overlap(
        &app,
        &viewer,
        fx.company,
        fx.live_feed_id,
        &viewer_data["rows"][0],
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err_viewer.status(), StatusCode::FORBIDDEN);
    assert_eq!(err_viewer.code(), "forbidden");

    // Agent can read candidates, cannot decide (403 person_only).
    let (agent, _) = app
        .agent(
            fx.company,
            &fx.owner,
            &[Permission::Read, Permission::Prepare, Permission::Post],
        )
        .await;
    let agent_data = preview_overlaps(&app, &agent, fx.company, fx.live_feed_id, None).await;
    assert_eq!(agent_data["rows"].as_array().unwrap().len(), 1);
    let err_agent = decide_overlap(
        &app,
        &agent,
        fx.company,
        fx.live_feed_id,
        &agent_data["rows"][0],
        "exclude",
        Some(original),
    )
    .await
    .unwrap_err();
    assert_eq!(err_agent.status(), StatusCode::FORBIDDEN);
    assert_eq!(err_agent.code(), "person_only");

    // Direct commit without confirm_token is refused as needs_confirmation.
    let row = &viewer_data["rows"][0];
    assert_eq!(
        code(
            app.run(
                &fx.owner,
                fx.company,
                "feed_overlap.decide",
                json!({
                    "feed_account_id": fx.live_feed_id,
                    "transaction_id": row["incoming"]["id"],
                    "token": row["token"],
                    "decision": "exclude",
                    "original_transaction_id": original,
                }),
            )
            .await
        ),
        "needs_confirmation"
    );
}

// ── Ported from spec/services/books/feed_overlap_concurrency_spec.rb ──────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allows_only_one_of_two_concurrent_exclusions_claiming_the_same_original() {
    let Some(app) = TestApp::new().await else { return };
    let fx = setup_fixture(&app).await;

    let original = seed_txn(
        &app,
        fx.company,
        fx.csv_conn_id,
        fx.csv_feed_id,
        "2026-02-10",
        -5000,
        "Orig",
    )
    .await;
    let inc1 = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc 1",
    )
    .await;
    let inc2 = seed_txn(
        &app,
        fx.company,
        fx.live_conn_id,
        fx.live_feed_id,
        "2026-02-10",
        -5000,
        "Inc 2",
    )
    .await;

    let rows = preview_overlaps(&app, &fx.owner, fx.company, fx.live_feed_id, None).await["rows"]
        .as_array()
        .unwrap()
        .clone();
    let row1 = rows
        .iter()
        .find(|r| r["incoming"]["id"] == json!(inc1))
        .unwrap()
        .clone();
    let row2 = rows
        .iter()
        .find(|r| r["incoming"]["id"] == json!(inc2))
        .unwrap()
        .clone();

    let input1 = json!({
        "feed_account_id": fx.live_feed_id,
        "transaction_id": inc1,
        "token": row1["token"],
        "decision": "exclude",
        "original_transaction_id": original,
    });
    let input2 = json!({
        "feed_account_id": fx.live_feed_id,
        "transaction_id": inc2,
        "token": row2["token"],
        "decision": "exclude",
        "original_transaction_id": original,
    });

    // Both previews succeed independently (rolled back) and yield valid single-use confirm tokens.
    let p1 = TestApp::ok(
        app.preview(&fx.owner, fx.company, "feed_overlap.decide", input1.clone())
            .await,
    );
    let p2 = TestApp::ok(
        app.preview(&fx.owner, fx.company, "feed_overlap.decide", input2.clone())
            .await,
    );
    let ct1 = p1["confirm_token"].as_str().unwrap().to_owned();
    let ct2 = p2["confirm_token"].as_str().unwrap().to_owned();

    // Race both commits simultaneously across distinct DB connections.
    let barrier = Arc::new(Barrier::new(2));
    let state1 = app.state.clone();
    let state2 = app.state.clone();
    let actor1 = fx.owner.clone();
    let actor2 = fx.owner.clone();
    let company = fx.company;
    let b1 = barrier.clone();
    let b2 = barrier.clone();

    let h1 = tokio::spawn(async move {
        b1.wait().await;
        commands::run(
            &state1,
            &actor1,
            company,
            "feed_overlap.decide",
            input1,
            Mode::Commit {
                confirm_token: Some(ct1),
            },
        )
        .await
    });
    let h2 = tokio::spawn(async move {
        b2.wait().await;
        commands::run(
            &state2,
            &actor2,
            company,
            "feed_overlap.decide",
            input2,
            Mode::Commit {
                confirm_token: Some(ct2),
            },
        )
        .await
    });

    let (r1, r2) = tokio::join!(h1, h2);
    let outcomes = [r1.unwrap(), r2.unwrap()];
    let mut succeeded = 0usize;
    let mut conflicts = 0usize;
    for res in outcomes {
        match res {
            Ok(_) => succeeded += 1,
            Err(e) => {
                assert_eq!(e.status(), StatusCode::CONFLICT, "unexpected error: {e:?}");
                assert_eq!(e.code(), "stale_evidence");
                conflicts += 1;
            }
        }
    }
    assert_eq!(succeeded, 1);
    assert_eq!(conflicts, 1);

    let mut statuses = vec![
        get_txn(&app, fx.company, inc1).await.status,
        get_txn(&app, fx.company, inc2).await.status,
    ];
    statuses.sort_by_key(|s| s.as_str());
    assert_eq!(statuses, vec![TransactionStatus::Ignored, TransactionStatus::Pending]);
    assert_eq!(
        get_txn(&app, fx.company, original).await.status,
        TransactionStatus::Pending
    );
    assert_eq!(count_decisions(&app, fx.company).await, 1);
}
