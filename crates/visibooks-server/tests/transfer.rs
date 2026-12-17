mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::{FeedAccountKind, Provider};
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryType, Side};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::Actor;
use visibooks_server::commands::transfer::{SuggestOptions, suggest_transfers_in_tx};
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_store::bank_transactions::{self, NewImportedTransaction, OpenPostingLink};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::{self, NewJournalEntry, NewJournalLine};
use visibooks_store::{periods, transfers};

struct Fixture {
    owner: Actor,
    company: Uuid,
    checking_gl: Uuid,
    savings_gl: Uuid,
    card_gl: Uuid,
    expense_gl: Uuid,
    connection_id: Uuid,
    feed_checking: Uuid,
    feed_savings: Uuid,
    feed_card: Uuid,
    feed_unmapped: Uuid,
}

/// Completes a reconciliation of `account_id` through `end_date` that clears every
/// uncleared line, at the balance those lines imply.
async fn reconcile_all_through(app: &TestApp, f: &Fixture, account_id: Uuid, end_date: &str) {
    let preview = TestApp::ok(
        app.preview(
            &f.owner,
            f.company,
            "reconciliation.draft",
            json!({ "account_id": account_id, "end_date": end_date, "ending_balance_cents": 0 }),
        )
        .await,
    );
    let mut line_ids = Vec::new();
    let mut delta: i64 = 0;
    for l in preview["uncleared_lines"].as_array().unwrap() {
        line_ids.push(l["id"].clone());
        delta += l["debit_cents"].as_i64().unwrap() - l["credit_cents"].as_i64().unwrap();
    }
    let rec = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "reconciliation.draft",
            json!({
                "account_id": account_id,
                "end_date": end_date,
                "ending_balance_cents": delta,
                "journal_line_ids": line_ids
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "reconciliation.complete",
            json!({ "id": rec["reconciliation_id"] }),
        )
        .await,
    );
}

async fn setup_fixture(app: &TestApp) -> Fixture {
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    app.open_books(&owner, company, "2026-01-01").await;

    let checking_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let savings_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "1020", "name": "Savings", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let card_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "2100", "name": "Company Card", "account_type": "liability", "sub_type": "credit_card" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let expense_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "6100", "name": "Office Supplies", "account_type": "expense" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let mut tx = app.store.begin(company).await.unwrap();
    let conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name: "Bank Feeds",
            provider: Provider::StripeFc,
            status: visibooks_domain::connection::ConnectionStatus::Active,
            external_ref: Some("conn_transfers"),
            features: &visibooks_domain::connection::default_features(),
        },
        app.now(),
    )
    .await
    .unwrap();

    let feed_checking = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: &format!("fa_checking_{company}"),
            account_id: Some(checking_gl),
            name: "Checking Feed",
            kind: FeedAccountKind::Bank,
            mask: Some("1010"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();

    let feed_savings = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: &format!("fa_savings_{company}"),
            account_id: Some(savings_gl),
            name: "Savings Feed",
            kind: FeedAccountKind::Bank,
            mask: Some("1020"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();

    let feed_card = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: &format!("fa_card_{company}"),
            account_id: Some(card_gl),
            name: "Card Feed",
            kind: FeedAccountKind::CreditCard,
            mask: Some("4242"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();

    let feed_unmapped = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: &format!("fa_unmapped_{company}"),
            account_id: None,
            name: "Unmapped Bank Feed",
            kind: FeedAccountKind::Bank,
            mask: Some("9999"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();

    tx.commit().await.unwrap();

    Fixture {
        owner,
        company,
        checking_gl,
        savings_gl,
        card_gl,
        expense_gl,
        connection_id: conn.id,
        feed_checking: feed_checking.id,
        feed_savings: feed_savings.id,
        feed_card: feed_card.id,
        feed_unmapped: feed_unmapped.id,
    }
}

async fn insert_txn(
    app: &TestApp,
    f: &Fixture,
    feed_account_id: Uuid,
    ext_id: &str,
    posted_on: &str,
    amount_cents: i64,
    description: &str,
) -> Uuid {
    let mut tx = app.store.begin(f.company).await.unwrap();
    let date = NaiveDate::parse_from_str(posted_on, "%Y-%m-%d").unwrap();
    let res = bank_transactions::insert_imported(
        &mut tx,
        f.company,
        &NewImportedTransaction {
            connection_id: f.connection_id,
            feed_account_id,
            external_id: ext_id,
            posted_on: date,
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
    res.into_transaction().id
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

// ── Matcher tests (ported from transfer_matcher_spec.rb & direction_spec.rb) ─

#[tokio::test]
async fn suggest_matches_pairs_honors_window_setting_reversals_and_idempotency() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // 1. Same-day opposite-sign transfer across different feeds.
    let out_1 = insert_txn(
        &app,
        &f,
        f.feed_checking,
        "t1",
        "2026-01-15",
        -50_000,
        "Online Transfer to Savings",
    )
    .await;
    let in_1 = insert_txn(
        &app,
        &f,
        f.feed_savings,
        "t2",
        "2026-01-15",
        50_000,
        "Online Transfer from Checking",
    )
    .await;

    // 2. Within default 3-day window.
    let out_2 = insert_txn(&app, &f, f.feed_checking, "t3", "2026-01-10", -10_000, "ACH Transfer").await;
    let in_2 = insert_txn(&app, &f, f.feed_savings, "t4", "2026-01-13", 10_000, "ACH Transfer").await;

    // 3. Beyond default 3-day window (4 days apart) — won't match until company setting updated.
    let out_3 = insert_txn(&app, &f, f.feed_checking, "t5", "2026-01-01", -7_500, "Wire Out").await;
    let in_3 = insert_txn(&app, &f, f.feed_savings, "t6", "2026-01-05", 7_500, "Wire In").await;

    // 4. Same feed account — never matches.
    let _same_a = insert_txn(&app, &f, f.feed_checking, "t7", "2026-01-15", -3_000, "Internal A").await;
    let _same_b = insert_txn(&app, &f, f.feed_checking, "t8", "2026-01-15", 3_000, "Internal B").await;

    // 5. Reversal-looking descriptions — excluded.
    let _rev_out = insert_txn(&app, &f, f.feed_checking, "t9", "2026-01-15", -4_200, "Payment").await;
    let _rev_in = insert_txn(
        &app,
        &f,
        f.feed_savings,
        "t10",
        "2026-01-15",
        4_200,
        "Payment REFUND from vendor",
    )
    .await;
    let _nsf_out = insert_txn(&app, &f, f.feed_checking, "t11", "2026-01-15", -4_300, "Check").await;
    let _nsf_in = insert_txn(&app, &f, f.feed_savings, "t12", "2026-01-15", 4_300, "ACH NSF Return").await;

    let first = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(first["window_days"], 3);
    assert_eq!(first["suggested_count"], 2);
    assert_eq!(first["reversal_skipped_count"], 2);

    let mut pairs: Vec<(Uuid, Uuid)> = first["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            assert_eq!(m["status"], "suggested");
            assert_eq!(m["match_type"], "transfer");
            let l = Uuid::parse_str(m["left_transaction"]["id"].as_str().unwrap()).unwrap();
            let r = Uuid::parse_str(m["right_transaction"]["id"].as_str().unwrap()).unwrap();
            assert!(l < r, "stored canonically with left < right");
            (l, r)
        })
        .collect();
    pairs.sort();

    let mut expected = vec![
        if out_1 < in_1 { (out_1, in_1) } else { (in_1, out_1) },
        if out_2 < in_2 { (out_2, in_2) } else { (in_2, out_2) },
    ];
    expected.sort();
    assert_eq!(pairs, expected);

    // Rerunning does not duplicate suggestions.
    let second = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(second["suggested_count"], 0);
    assert_eq!(second["matches"].as_array().unwrap().len(), 0);

    // Raising the company's transfer_match_window_days setting to 5 picks up the 4-day pair.
    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "settings.update",
            json!({ "transfer_match_window_days": 5 }),
        )
        .await,
    );
    let third = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(third["window_days"], 5);
    assert_eq!(third["suggested_count"], 1);
    let m3 = &third["matches"][0];
    let (l3, r3) = if out_3 < in_3 { (out_3, in_3) } else { (in_3, out_3) };
    assert_eq!(m3["left_transaction"]["id"], l3.to_string());
    assert_eq!(m3["right_transaction"]["id"], r3.to_string());
    assert_eq!(m3["date_distance_days"], 4);
}

#[tokio::test]
async fn suggest_enforces_card_direction_and_tie_breaks_nearest_date() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // Card payoff (+card, -bank) matches; reimbursement pattern (-card, +bank) does NOT.
    let payoff_card = insert_txn(
        &app,
        &f,
        f.feed_card,
        "c1",
        "2026-04-20",
        1_578_570,
        "ONLINE PAYMENT FROM CHK",
    )
    .await;
    let payoff_bank = insert_txn(
        &app,
        &f,
        f.feed_checking,
        "b1",
        "2026-04-20",
        -1_578_570,
        "payment to CRD",
    )
    .await;
    let _charge_card = insert_txn(&app, &f, f.feed_card, "c2", "2026-04-15", -90_000, "VENDOR PURCHASE").await;
    let _deposit_bank = insert_txn(&app, &f, f.feed_checking, "b2", "2026-04-16", 90_000, "REIMBURSEMENT").await;

    // Tie-break by closest date.
    let outflow = insert_txn(&app, &f, f.feed_checking, "b3", "2026-04-15", -10_000, "Out").await;
    let near = insert_txn(&app, &f, f.feed_savings, "s1", "2026-04-15", 10_000, "Near").await;
    let _far = insert_txn(&app, &f, f.feed_savings, "s2", "2026-04-17", 10_000, "Far").await;

    let res = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(res["suggested_count"], 2);

    let pairs: Vec<(Uuid, Uuid)> = res["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                Uuid::parse_str(m["left_transaction"]["id"].as_str().unwrap()).unwrap(),
                Uuid::parse_str(m["right_transaction"]["id"].as_str().unwrap()).unwrap(),
            )
        })
        .collect();

    let payoff_pair = if payoff_card < payoff_bank {
        (payoff_card, payoff_bank)
    } else {
        (payoff_bank, payoff_card)
    };
    let tie_pair = if outflow < near {
        (outflow, near)
    } else {
        (near, outflow)
    };

    assert!(pairs.contains(&payoff_pair), "expected card payoff match in {pairs:?}");
    assert!(
        pairs.contains(&tie_pair),
        "expected nearest-date tie-break match in {pairs:?}"
    );
}

// ── Confirm, reject, unlink, stale guard, closed period, journal reversal ────

#[tokio::test]
async fn confirm_posts_transfer_entry_and_unlink_reverses_and_suppresses_resuggestion() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // Outflow from Checking on 2026-02-12, inflow to Savings on 2026-02-10 -> entry dated earlier (2026-02-10).
    let outflow = insert_txn(&app, &f, f.feed_checking, "u1", "2026-02-12", -25_000, "Transfer Out").await;
    let inflow = insert_txn(&app, &f, f.feed_savings, "u2", "2026-02-10", 25_000, "Transfer In").await;

    let suggested = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(suggested["suggested_count"], 1);
    let match_id = suggested["matches"][0]["id"].as_str().unwrap().to_owned();

    // Confirm posts one balanced entry (Dr Savings, Cr Checking) with earlier date & exact memo.
    let confirmed = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": match_id }))
            .await,
    );
    assert_eq!(confirmed["match"]["status"], "confirmed");
    assert!(confirmed["match"]["matched_at"].is_string());
    assert_eq!(confirmed["match"]["left_transaction"]["status"], "matched");
    assert_eq!(confirmed["match"]["right_transaction"]["status"], "matched");

    let je = &confirmed["journal_entry"];
    let je_id = je["id"].as_str().unwrap().to_owned();
    assert_eq!(confirmed["match"]["journal_entry_id"], je_id);
    assert_eq!(je["status"], "posted");
    assert_eq!(je["entry_date"], "2026-02-10");
    assert_eq!(je["entry_type"], "standard");
    assert_eq!(je["source"], "import");
    assert_eq!(je["memo"], "Transfer: Checking → Savings");

    let lines = je["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], f.savings_gl.to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 25_000);
    assert_eq!(lines[1]["account_id"], f.checking_gl.to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 25_000);

    // Both bank transactions are matched with active posting links referencing the match.
    for txn_id in [outflow, inflow] {
        let got = TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": txn_id }))
                .await,
        );
        assert_eq!(got["transaction"]["status"], "matched");
        assert_eq!(got["transaction"]["journal_entry_id"], je_id);
        let postings = got["postings"].as_array().unwrap();
        assert_eq!(postings.len(), 1);
        assert_eq!(postings[0]["lifecycle_status"], "active");
        assert_eq!(postings[0]["evidence"]["relationship"], "transfer");
        assert_eq!(postings[0]["evidence"]["transaction_match_id"], match_id);
    }

    // Confirming again refuses with match_already_confirmed.
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": match_id }))
                .await
        ),
        "match_already_confirmed"
    );

    // Unlink requires Confirmed tier (preview -> confirm_token -> commit).
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "transfer.unlink", json!({ "id": match_id }))
                .await
        ),
        "needs_confirmation"
    );

    let unlinked = TestApp::ok(
        app.confirm(&f.owner, f.company, "transfer.unlink", json!({ "id": match_id }))
            .await,
    );
    assert_eq!(unlinked["match"]["status"], "ended");
    assert_eq!(unlinked["match"]["end_reason"], "transfer_unlinked");
    assert_eq!(unlinked["match"]["left_transaction"]["status"], "pending");
    assert_eq!(unlinked["match"]["right_transaction"]["status"], "pending");
    assert_eq!(unlinked["journal_entry_action"], "reversed");
    assert!(unlinked["reversal_entry_id"].is_string());

    // Original entry is now reversed.
    let orig_je = TestApp::ok(
        app.run(&f.owner, f.company, "journal.get", json!({ "id": je_id }))
            .await,
    );
    assert_eq!(orig_je["journal_entry"]["status"], "reversed");

    // Both transactions are back to pending and their posting links closed as reversed with transfer_unlinked.
    for txn_id in [outflow, inflow] {
        let got = TestApp::ok(
            app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": txn_id }))
                .await,
        );
        assert_eq!(got["transaction"]["status"], "pending");
        assert!(got["transaction"]["journal_entry_id"].is_null());
        let postings = got["postings"].as_array().unwrap();
        assert_eq!(postings.len(), 1);
        assert_eq!(postings[0]["lifecycle_status"], "reversed");
        assert_eq!(postings[0]["end_reason"], "transfer_unlinked");
    }

    // Rerunning the matcher NEVER re-suggests the unlinked (ended) pair.
    let rerun = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(rerun["suggested_count"], 0);
}

#[tokio::test]
async fn reject_keeps_transactions_pending_and_prevents_resuggestion() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    let out = insert_txn(&app, &f, f.feed_checking, "r1", "2026-01-15", -10_000, "Out").await;
    let inc = insert_txn(&app, &f, f.feed_savings, "r2", "2026-01-15", 10_000, "In").await;

    let suggested = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    let match_id = suggested["matches"][0]["id"].as_str().unwrap().to_owned();

    let rejected = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.reject", json!({ "id": match_id }))
            .await,
    );
    assert_eq!(rejected["match"]["status"], "rejected");
    assert_eq!(rejected["match"]["left_transaction"]["status"], "pending");
    assert_eq!(rejected["match"]["right_transaction"]["status"], "pending");

    // Rejecting again fails (only suggested matches can be rejected).
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "transfer.reject", json!({ "id": match_id }))
                .await
        ),
        "match_not_suggested"
    );

    // Matcher never re-suggests the rejected pair.
    let rerun = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(rerun["suggested_count"], 0);

    // Manual transfer.create can explicitly re-open the rejected pair, then confirm succeeds.
    let reopened = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.create",
            json!({ "left_transaction_id": out, "right_transaction_id": inc }),
        )
        .await,
    );
    assert_eq!(reopened["reopened"], true);
    assert_eq!(reopened["match"]["id"], match_id);
    assert_eq!(reopened["match"]["status"], "suggested");

    let confirmed = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": match_id }))
            .await,
    );
    assert_eq!(confirmed["match"]["status"], "confirmed");
}

#[tokio::test]
async fn confirm_refuses_stale_match_unmapped_feed_and_closed_period() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // Case 1: One row categorized before confirm -> stale_match (409 Conflict).
    let out_1 = insert_txn(&app, &f, f.feed_checking, "s1", "2026-01-15", -12_000, "Out").await;
    let _in_1 = insert_txn(&app, &f, f.feed_savings, "s2", "2026-01-15", 12_000, "In").await;
    let sug_1 = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    let m1_id = sug_1["matches"][0]["id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "bank_transaction.categorize",
            json!({ "id": out_1, "account_id": f.expense_gl }),
        )
        .await,
    );
    let stale_err = app
        .run(&f.owner, f.company, "transfer.confirm", json!({ "id": m1_id }))
        .await
        .unwrap_err();
    assert_eq!(stale_err.code(), "stale_match");
    assert_eq!(stale_err.status(), StatusCode::CONFLICT);
    let m1_after = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.get", json!({ "id": m1_id }))
            .await,
    );
    assert_eq!(m1_after["match"]["status"], "suggested");

    // Case 2: Amount inverted before confirm -> stale_match (409 Conflict).
    let out_2 = insert_txn(&app, &f, f.feed_checking, "s3", "2026-01-16", -15_000, "Out2").await;
    let _in_2 = insert_txn(&app, &f, f.feed_savings, "s4", "2026-01-16", 15_000, "In2").await;
    let sug_2 = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    let m2_id = sug_2["matches"][0]["id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.run(&f.owner, f.company, "bank_transaction.invert", json!({ "id": out_2 }))
            .await,
    );
    let stale_amt = app
        .run(&f.owner, f.company, "transfer.confirm", json!({ "id": m2_id }))
        .await
        .unwrap_err();
    assert_eq!(stale_amt.code(), "stale_match");
    assert_eq!(stale_amt.status(), StatusCode::CONFLICT);

    // Case 3: Unmapped feed account -> feed_account_unmapped.
    let _out_3 = insert_txn(&app, &f, f.feed_unmapped, "s5", "2026-01-17", -18_000, "Out3").await;
    let _in_3 = insert_txn(&app, &f, f.feed_savings, "s6", "2026-01-17", 18_000, "In3").await;
    let sug_3 = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    let m3_id = sug_3["matches"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": m3_id }))
                .await
        ),
        "feed_account_unmapped"
    );

    // Case 4: Closed period refuses confirm AND refuses unlink.
    let mar_period_id = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "period.create",
            json!({ "name": "March 2026", "start_date": "2026-03-01", "end_date": "2026-03-31" }),
        )
        .await,
    )["period"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Confirm a transfer in March while open, then close March and test unlink refusal.
    let _out_4 = insert_txn(&app, &f, f.feed_checking, "s7", "2026-03-10", -20_000, "Mar Out").await;
    let _in_4 = insert_txn(&app, &f, f.feed_savings, "s8", "2026-03-10", 20_000, "Mar In").await;
    let sug_4 = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    let m4_id = sug_4["matches"][0]["id"].as_str().unwrap().to_owned();
    TestApp::ok(
        app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": m4_id }))
            .await,
    );

    // Close March 2026 (no pending rows left in March, and the #60 reconciliation
    // gate needs every feed-backed cash account reconciled through the period end).
    // Earlier cases leave unmatched pending rows on these feeds; set them aside.
    let pending = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "bank_transaction.list",
            json!({ "status": "pending" }),
        )
        .await,
    );
    for t in pending["transactions"].as_array().unwrap() {
        if t["posted_on"].as_str().unwrap() <= "2026-03-31" {
            TestApp::ok(
                app.run(&f.owner, f.company, "bank_transaction.ignore", json!({ "id": t["id"] }))
                    .await,
            );
        }
    }
    for gl in [f.checking_gl, f.savings_gl] {
        reconcile_all_through(&app, &f, gl, "2026-03-31").await;
    }
    TestApp::ok(
        app.run(&f.owner, f.company, "period.close", json!({ "id": mar_period_id }))
            .await,
    );

    // Unlinking a confirmed transfer in a closed period must refuse and keep match confirmed.
    assert_eq!(
        code(
            app.confirm(&f.owner, f.company, "transfer.unlink", json!({ "id": m4_id }))
                .await
        ),
        "period_not_open"
    );
    let m4_after = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.get", json!({ "id": m4_id }))
            .await,
    );
    assert_eq!(m4_after["match"]["status"], "confirmed");

    // Confirming a new transfer dated inside closed March 2026 must refuse with period_locked.
    let out_5 = insert_txn(&app, &f, f.feed_checking, "s9", "2026-03-20", -5_000, "Late Mar Out").await;
    let in_5 = insert_txn(&app, &f, f.feed_savings, "s10", "2026-03-20", 5_000, "Late Mar In").await;
    let m5 = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.create",
            json!({ "left_transaction_id": out_5, "right_transaction_id": in_5 }),
        )
        .await,
    );
    let m5_id = m5["match"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": m5_id }))
                .await
        ),
        "period_locked"
    );
}

#[tokio::test]
async fn direct_journal_reverse_ends_confirmed_transfer_match_and_unlink_deletes_draft_entry() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // Part A: Direct `journal.reverse` on a confirmed transfer's posted entry ends the match.
    let out = insert_txn(&app, &f, f.feed_checking, "jr1", "2026-02-05", -9_000, "Out").await;
    let inc = insert_txn(&app, &f, f.feed_savings, "jr2", "2026-02-05", 9_000, "In").await;
    let m = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.create",
            json!({ "left_transaction_id": out, "right_transaction_id": inc }),
        )
        .await,
    );
    let match_id = m["match"]["id"].as_str().unwrap().to_owned();
    let conf = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.confirm", json!({ "id": match_id }))
            .await,
    );
    let je_id = conf["journal_entry"]["id"].as_str().unwrap().to_owned();

    TestApp::ok(
        app.confirm(&f.owner, f.company, "journal.reverse", json!({ "id": je_id }))
            .await,
    );

    let after = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.get", json!({ "id": match_id }))
            .await,
    );
    assert_eq!(after["match"]["status"], "ended");
    assert_eq!(after["match"]["end_reason"], "journal_entry_reversed");
    assert_eq!(after["match"]["left_transaction"]["status"], "pending");
    assert_eq!(after["match"]["right_transaction"]["status"], "pending");

    // Part B: If a confirmed match points to a Draft entry (e.g. legacy import), unlink deletes the draft.
    let d_out = insert_txn(&app, &f, f.feed_checking, "dr1", "2026-02-06", -8_000, "Draft Out").await;
    let d_inc = insert_txn(&app, &f, f.feed_savings, "dr2", "2026-02-06", 8_000, "Draft In").await;
    let (dl, dr) = if d_out < d_inc { (d_out, d_inc) } else { (d_inc, d_out) };

    let mut tx = app.store.begin(f.company).await.unwrap();
    let period = periods::ensure_open_period_for(
        &mut tx,
        f.company,
        NaiveDate::from_ymd_opt(2026, 2, 6).unwrap(),
        app.now(),
    )
    .await
    .unwrap()
    .period;
    let draft = journal::create(
        &mut tx,
        f.company,
        NewJournalEntry {
            period_id: period.id,
            entry_date: NaiveDate::from_ymd_opt(2026, 2, 6).unwrap(),
            memo: Some("Draft transfer"),
            entry_type: EntryType::Standard,
            source: EntrySource::Import,
            kind: EntryKind::Normal,
            contact_id: None,
            csv_upload_id: None,
            created_by: None,
        },
        &[
            NewJournalLine {
                account_id: f.savings_gl,
                side: Side::Debit,
                amount: Cents(8_000),
                memo: None,
                contact_id: None,
                position: 1,
            },
            NewJournalLine {
                account_id: f.checking_gl,
                side: Side::Credit,
                amount: Cents(8_000),
                memo: None,
                contact_id: None,
                position: 2,
            },
        ],
        app.now(),
    )
    .await
    .unwrap();

    let dm = transfers::create_suggested(&mut tx, f.company, dl, dr, Some(ActorKind::System), None, app.now())
        .await
        .unwrap();
    transfers::mark_confirmed(&mut tx, dm.id, draft.id, Some(ActorKind::System), None, None, app.now())
        .await
        .unwrap();
    let ev = json!({ "relationship": "transfer", "transaction_match_id": dm.id });
    let link = OpenPostingLink {
        created_by_kind: Some(ActorKind::System),
        created_by_id: None,
        mutation_decision_id: None,
        rule_type: None,
        rule_id: None,
        rule_version: None,
        rule_version_id: None,
        evidence: &ev,
    };
    bank_transactions::link_to_journal_entry(
        &mut tx,
        f.company,
        dl,
        TransactionStatus::Matched,
        draft.id,
        &link,
        app.now(),
    )
    .await
    .unwrap();
    bank_transactions::link_to_journal_entry(
        &mut tx,
        f.company,
        dr,
        TransactionStatus::Matched,
        draft.id,
        &link,
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let unlinked_draft = TestApp::ok(
        app.confirm(&f.owner, f.company, "transfer.unlink", json!({ "id": dm.id }))
            .await,
    );
    assert_eq!(unlinked_draft["match"]["status"], "ended");
    assert_eq!(unlinked_draft["journal_entry_action"], "deleted");
    assert!(unlinked_draft["match"]["journal_entry_id"].is_null());
    assert_eq!(
        code(
            app.run(&f.owner, f.company, "journal.get", json!({ "id": draft.id }))
                .await
        ),
        "not_found"
    );
}

// ── Manual create validations (ported from transaction_matches_spec.rb) ──────

#[tokio::test]
async fn manual_create_validates_all_rules_and_canonicalizes_ids() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    // 1. Canonicalizes when right < left AND ignores date window (30 days apart).
    let a = insert_txn(&app, &f, f.feed_checking, "m1", "2026-01-01", 3_000, "In").await;
    let b = insert_txn(&app, &f, f.feed_savings, "m2", "2026-02-01", -3_000, "Out").await;
    let (low, high) = if a < b { (a, b) } else { (b, a) };

    let created = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.create",
            json!({ "left_transaction_id": high, "right_transaction_id": low }),
        )
        .await,
    );
    assert_eq!(created["match"]["status"], "suggested");
    assert_eq!(created["match"]["left_transaction"]["id"], low.to_string());
    assert_eq!(created["match"]["right_transaction"]["id"], high.to_string());
    assert_eq!(created["match"]["date_distance_days"], 31);

    // 2. Duplicate create on existing suggested pair -> match_already_exists.
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": low, "right_transaction_id": high }),
            )
            .await
        ),
        "match_already_exists"
    );

    // 3. Same-account transactions refused.
    let sa1 = insert_txn(&app, &f, f.feed_checking, "m3", "2026-01-10", -5_000, "Same A").await;
    let sa2 = insert_txn(&app, &f, f.feed_checking, "m4", "2026-01-10", 5_000, "Same B").await;
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": sa1, "right_transaction_id": sa2 }),
            )
            .await
        ),
        "same_feed_account"
    );

    // 4. Non-opposite amounts refused.
    let no1 = insert_txn(&app, &f, f.feed_checking, "m5", "2026-01-10", -5_000, "NoOpp A").await;
    let no2 = insert_txn(&app, &f, f.feed_savings, "m6", "2026-01-10", 3_000, "NoOpp B").await;
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": no1, "right_transaction_id": no2 }),
            )
            .await
        ),
        "amounts_not_opposite"
    );

    // 5. Zero amounts refused.
    let z1 = insert_txn(&app, &f, f.feed_checking, "m7", "2026-01-10", 0, "Zero A").await;
    let z2 = insert_txn(&app, &f, f.feed_savings, "m8", "2026-01-10", 0, "Zero B").await;
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": z1, "right_transaction_id": z2 }),
            )
            .await
        ),
        "zero_amount"
    );

    // 6. Non-pending transaction refused.
    let p1 = insert_txn(&app, &f, f.feed_checking, "m9", "2026-01-10", -5_000, "Pend").await;
    let p2 = insert_txn(&app, &f, f.feed_savings, "m10", "2026-01-10", 5_000, "Ignored").await;
    TestApp::ok(
        app.run(&f.owner, f.company, "bank_transaction.ignore", json!({ "id": p2 }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": p1, "right_transaction_id": p2 }),
            )
            .await
        ),
        "transaction_not_pending"
    );

    // 7. Already-active match on one side refused.
    let extra = insert_txn(&app, &f, f.feed_savings, "m11", "2026-01-01", -3_000, "Extra").await;
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": a, "right_transaction_id": extra }),
            )
            .await
        ),
        "transaction_already_matched"
    );

    // 8. Cannot link another company's transaction -> not_found (RLS isolation).
    let other_f = setup_fixture(&app).await;
    let other_txn = insert_txn(
        &app,
        &other_f,
        other_f.feed_checking,
        "o1",
        "2026-01-10",
        -5_000,
        "Other",
    )
    .await;
    let my_txn = insert_txn(&app, &f, f.feed_savings, "m12", "2026-01-10", 5_000, "Mine").await;
    assert_eq!(
        code(
            app.run(
                &f.owner,
                f.company,
                "transfer.create",
                json!({ "left_transaction_id": other_txn, "right_transaction_id": my_txn }),
            )
            .await
        ),
        "not_found"
    );
}

// ── Bulk confirm, bulk reject, list filtering, and #55 seam ──────────────────

#[tokio::test]
async fn bulk_confirm_bulk_reject_list_and_post_import_seam() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    let a1 = insert_txn(&app, &f, f.feed_checking, "bk1", "2026-01-10", -1_000, "A1").await;
    let _a2 = insert_txn(&app, &f, f.feed_savings, "bk2", "2026-01-10", 1_000, "A2").await;
    let b1 = insert_txn(&app, &f, f.feed_checking, "bk3", "2026-01-11", -2_000, "B1").await;
    let _b2 = insert_txn(&app, &f, f.feed_savings, "bk4", "2026-01-11", 2_000, "B2").await;
    let c1 = insert_txn(&app, &f, f.feed_unmapped, "bk5", "2026-01-12", -3_000, "C1").await;
    let _c2 = insert_txn(&app, &f, f.feed_savings, "bk6", "2026-01-12", 3_000, "C2").await;

    // Test #55 post-import seam: focus_ids=[a1] suggests ONLY (a1, a2) and ignores (b1, b2) & (c1, c2).
    let seam_spec = visibooks_domain::commands::find("transfer.suggest").unwrap();
    let focus_res = TestApp::ok(
        commands::run_spec(
            &app.state,
            &f.owner,
            f.company,
            seam_spec,
            empty(),
            Mode::Commit { confirm_token: None },
            move |cx, _input| {
                Box::pin(async move {
                    let out = suggest_transfers_in_tx(
                        cx,
                        SuggestOptions {
                            window_days: None,
                            exclude_ids: &[],
                            focus_ids: Some(&[a1]),
                        },
                    )
                    .await?;
                    Ok(json!({ "count": out.matches.len(), "ids": out.matches.iter().map(|m| m.id).collect::<Vec<_>>() }))
                })
            },
        )
        .await,
    );
    assert_eq!(focus_res["count"], 1);
    let m_a = focus_res["ids"][0].as_str().unwrap().to_owned();

    // Now suggest remaining rows (b and c), excluding nothing.
    let rest = TestApp::ok(app.run(&f.owner, f.company, "transfer.suggest", empty()).await);
    assert_eq!(rest["suggested_count"], 2);
    let mut m_b = String::new();
    let mut m_c = String::new();
    for m in rest["matches"].as_array().unwrap() {
        let l = m["left_transaction"]["id"].as_str().unwrap();
        let r = m["right_transaction"]["id"].as_str().unwrap();
        if l == b1.to_string() || r == b1.to_string() {
            m_b = m["id"].as_str().unwrap().to_owned();
        } else if l == c1.to_string() || r == c1.to_string() {
            m_c = m["id"].as_str().unwrap().to_owned();
        }
    }
    assert!(!m_b.is_empty() && !m_c.is_empty());

    // Bulk confirm [m_a, m_c (unmapped), nonexistent] -> 1 confirmed, 2 skipped.
    let bc = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.bulk_confirm",
            json!({ "ids": [m_a, m_c, Uuid::now_v7()] }),
        )
        .await,
    );
    assert_eq!(bc["confirmed"], 1);
    assert_eq!(bc["skipped"], 2);

    // Bulk reject [m_b, m_a (already confirmed)] -> 1 rejected, 1 skipped.
    let br = TestApp::ok(
        app.run(
            &f.owner,
            f.company,
            "transfer.bulk_reject",
            json!({ "ids": [m_b, m_a] }),
        )
        .await,
    );
    assert_eq!(br["rejected"], 1);
    assert_eq!(br["skipped"], 1);

    // List filters work cleanly.
    let confirmed_list = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.list", json!({ "status": "confirmed" }))
            .await,
    );
    assert_eq!(confirmed_list["matches"].as_array().unwrap().len(), 1);
    assert_eq!(confirmed_list["matches"][0]["id"], m_a);

    let rejected_list = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.list", json!({ "status": "rejected" }))
            .await,
    );
    assert_eq!(rejected_list["matches"].as_array().unwrap().len(), 1);
    assert_eq!(rejected_list["matches"][0]["id"], m_b);

    let by_txn = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.list", json!({ "transaction_id": c1 }))
            .await,
    );
    assert_eq!(by_txn["matches"].as_array().unwrap().len(), 1);
    assert_eq!(by_txn["matches"][0]["id"], m_c);

    // Verify store::transfers::list_active_transaction_ids returns active (suggested + confirmed) IDs (a1, a2, c1, c2) but NOT rejected (b1, b2).
    let mut tx = app.store.begin(f.company).await.unwrap();
    let active_ids = transfers::list_active_transaction_ids(&mut tx).await.unwrap();
    assert!(active_ids.contains(&a1));
    assert!(active_ids.contains(&c1));
    assert!(!active_ids.contains(&b1));
    tx.rollback().await.unwrap();
}

// ── Agent MCP `transfer_link` + proposals + permissions ──────────────────────

#[tokio::test]
async fn agent_transfer_link_dry_run_default_proposal_approval_and_permissions() {
    let Some(app) = TestApp::new().await else { return };
    let f = setup_fixture(&app).await;

    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    app.grant(f.company, &viewer, Role::Viewer).await;
    app.grant(f.company, &accountant, Role::Accountant).await;

    let (prep_agent, prep_key) = app
        .agent(f.company, &f.owner, &[Permission::Read, Permission::Prepare])
        .await;
    let (_read_agent, read_key) = app.agent(f.company, &f.owner, &[Permission::Read]).await;

    let out = insert_txn(&app, &f, f.feed_checking, "ag1", "2026-01-20", -40_000, "Card Payment").await;
    let inc = insert_txn(&app, &f, f.feed_card, "ag2", "2026-01-20", 40_000, "Payment Received").await;

    // 1. Agent cannot call person_only transfer commands.
    let m_created = TestApp::ok(
        app.run(
            &prep_agent,
            f.company,
            "transfer.create",
            json!({ "left_transaction_id": out, "right_transaction_id": inc }),
        )
        .await,
    );
    let m_id = m_created["match"]["id"].as_str().unwrap().to_owned();

    assert_eq!(
        code(
            app.run(&prep_agent, f.company, "transfer.confirm", json!({ "id": m_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&prep_agent, f.company, "transfer.reject", json!({ "id": m_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(&viewer, f.company, "transfer.confirm", json!({ "id": m_id }))
                .await
        ),
        "forbidden"
    );

    // 2. MCP tools/list exposes `transfer_link` for Prepare agent, hides person_only commands, hides from Read agent.
    let list_prep = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let prep_names: Vec<&str> = list_prep["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(prep_names.contains(&"transfer_link"), "{prep_names:?}");
    assert!(!prep_names.contains(&"transfer_confirm"), "person_only must be hidden");
    assert!(!prep_names.contains(&"transfer_unlink"), "person_only must be hidden");

    let list_read = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let read_names: Vec<&str> = list_read["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!read_names.contains(&"transfer_link"));

    // 3. Read-only-scoped agent calling `transfer_link` is refused by mutation policy (scope_missing).
    let unauth = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "transfer_link",
                "arguments": {
                    "left_transaction_id": out,
                    "right_transaction_id": inc,
                    "dry_run": false,
                    "rationale": "Matching checking payment to credit card payoff"
                }
            }
        }),
    )
    .await;
    assert_eq!(unauth["result"]["isError"], true);
    assert!(
        unauth["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("mutation_not_authorized")
    );

    // 4. Default MCP `transfer_link` call is dry_run=true: previews would_post lines without creating a proposal or posting.
    let dry = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "transfer_link",
                "arguments": {
                    "left_transaction_id": out,
                    "right_transaction_id": inc
                }
            }
        }),
    )
    .await;
    assert!(dry["result"].get("isError").is_none(), "dry run failed: {dry}");
    let sc = &dry["result"]["structuredContent"];
    assert_eq!(sc["preview"], true);
    assert_eq!(sc["would_post"]["entry_date"], "2026-01-20");
    assert_eq!(sc["would_post"]["memo"], "Transfer: Checking → Company Card");
    assert_eq!(sc["would_post"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(sc["would_post"]["lines"][0]["account_id"], f.card_gl.to_string());
    assert_eq!(sc["would_post"]["lines"][0]["side"], "debit");

    // No proposals persisted from dry run.
    let props_after_dry = TestApp::ok(app.run(&f.owner, f.company, "proposal.list", empty()).await);
    assert_eq!(props_after_dry["proposals"].as_array().unwrap().len(), 0);

    // 5. Calling with dry_run=false and missing rationale is refused.
    let no_rat = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "transfer_link",
                "arguments": {
                    "left_transaction_id": out,
                    "right_transaction_id": inc,
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    assert_eq!(no_rat["result"]["isError"], true);
    assert!(
        no_rat["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("invalid_rationale")
    );

    // 6. Calling with dry_run=false and rationale queues a `transfer_link` proposal; nothing posts yet.
    let queued = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "transfer_link",
                "arguments": {
                    "left_transaction_id": out,
                    "right_transaction_id": inc,
                    "dry_run": false,
                    "title": "Link card payment",
                    "rationale": "Checking outflow of $400 matches credit card payoff on 2026-01-20."
                }
            }
        }),
    )
    .await;
    assert!(queued["result"].get("isError").is_none(), "queue failed: {queued}");
    let proposal_id = queued["result"]["structuredContent"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        queued["result"]["structuredContent"]["proposal"]["kind"],
        "transfer_link"
    );
    assert_eq!(queued["result"]["structuredContent"]["proposal"]["status"], "pending");

    // Transactions are STILL pending until a person approves.
    let out_before = TestApp::ok(
        app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": out }))
            .await,
    );
    assert_eq!(out_before["transaction"]["status"], "pending");

    // 7. Accountant approves the proposal -> confirms the existing suggested match and posts the transfer JE!
    let approved = TestApp::ok(
        app.run(&accountant, f.company, "proposal.approve", json!({ "id": proposal_id }))
            .await,
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["result"]["transaction_match_id"], m_id);
    let je_id = approved["proposal"]["result"]["journal_entry_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let m_after = TestApp::ok(
        app.run(&f.owner, f.company, "transfer.get", json!({ "id": m_id }))
            .await,
    );
    assert_eq!(m_after["match"]["status"], "confirmed");
    assert_eq!(m_after["match"]["journal_entry_id"], je_id);

    // Posting lineage carries both transaction_match_id and proposal_id.
    let out_after = TestApp::ok(
        app.run(&f.owner, f.company, "bank_transaction.get", json!({ "id": out }))
            .await,
    );
    assert_eq!(out_after["transaction"]["status"], "matched");
    assert_eq!(out_after["postings"][0]["evidence"]["proposal_id"], proposal_id);
    assert_eq!(out_after["postings"][0]["evidence"]["transaction_match_id"], m_id);
}

#[tokio::test]
async fn rls_isolates_transaction_matches_across_companies() {
    let Some(app) = TestApp::new().await else { return };
    let fa = setup_fixture(&app).await;
    let fb = setup_fixture(&app).await;

    let _a1 = insert_txn(&app, &fa, fa.feed_checking, "rls1", "2026-01-10", -5_000, "A Out").await;
    let _a2 = insert_txn(&app, &fa, fa.feed_savings, "rls2", "2026-01-10", 5_000, "A In").await;
    let sug = TestApp::ok(app.run(&fa.owner, fa.company, "transfer.suggest", empty()).await);
    let match_id = sug["matches"][0]["id"].as_str().unwrap().to_owned();

    // Company B sees 0 matches and gets not_found by ID.
    let list_b = TestApp::ok(app.run(&fb.owner, fb.company, "transfer.list", empty()).await);
    assert_eq!(list_b["matches"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(
            app.run(&fb.owner, fb.company, "transfer.get", json!({ "id": match_id }))
                .await
        ),
        "not_found"
    );

    // Unscoped sees 0 rows in transaction_matches.
    let mut unscoped = app.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM transaction_matches")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn confirm_refuses_when_books_not_opened() {
    let Some(app) = TestApp::new().await else { return };
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;
    // Deliberately do NOT call app.open_books.

    let checking_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let savings_gl = Uuid::parse_str(
        TestApp::ok(
            app.run(
                &owner,
                company,
                "account.create",
                json!({ "number": "1020", "name": "Savings", "account_type": "asset", "sub_type": "bank" }),
            )
            .await,
        )["account"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let mut tx = app.store.begin(company).await.unwrap();
    let conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name: "CSV",
            provider: Provider::Csv,
            status: visibooks_domain::connection::ConnectionStatus::Active,
            external_ref: None,
            features: &visibooks_domain::connection::default_features(),
        },
        app.now(),
    )
    .await
    .unwrap();
    let f1 = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: "c1",
            account_id: Some(checking_gl),
            name: "Checking",
            kind: FeedAccountKind::Bank,
            mask: None,
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    let f2 = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: "c2",
            account_id: Some(savings_gl),
            name: "Savings",
            kind: FeedAccountKind::Bank,
            mask: None,
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    let t1 = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn.id,
            feed_account_id: f1.id,
            external_id: "e1",
            posted_on: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
            description: Some("Out"),
            amount: Cents(-5_000),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap()
    .into_transaction()
    .id;
    let t2 = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id: conn.id,
            feed_account_id: f2.id,
            external_id: "e2",
            posted_on: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
            description: Some("In"),
            amount: Cents(5_000),
            currency: "USD",
            raw_payload: &json!({}),
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
    )
    .await
    .unwrap()
    .into_transaction()
    .id;
    tx.commit().await.unwrap();

    let m = TestApp::ok(
        app.run(
            &owner,
            company,
            "transfer.create",
            json!({ "left_transaction_id": t1, "right_transaction_id": t2 }),
        )
        .await,
    );
    let m_id = m["match"]["id"].as_str().unwrap();

    assert_eq!(
        code(
            app.run(&owner, company, "transfer.confirm", json!({ "id": m_id }))
                .await
        ),
        "ledger_start_date_missing"
    );

    // Suppress unused import warning on CommandError when needed.
    let _: fn(Result<Value, CommandError>) -> &'static str = code;
}
