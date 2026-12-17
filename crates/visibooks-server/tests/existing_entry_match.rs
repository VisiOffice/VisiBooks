mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{Duration, NaiveDate};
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

async fn setup_csv_feed(app: &TestApp, owner: &Actor, company: Uuid, name: &str, gl_account: Uuid) -> (Uuid, Uuid) {
    let created = TestApp::ok(
        app.run(
            owner,
            company,
            "connection.create",
            json!({
                "provider": "csv",
                "name": name,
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

async fn add_feed_account(
    app: &TestApp,
    company: Uuid,
    conn_id: Uuid,
    external_account_id: &str,
    gl_account: Option<Uuid>,
    name: &str,
    kind: FeedAccountKind,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let fa = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn_id,
            external_account_id,
            account_id: gl_account,
            name,
            kind,
            mask: None,
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    fa.id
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
            raw_payload: &json!({ "source_id": external_id }),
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

async fn create_period(app: &TestApp, owner: &Actor, company: Uuid, name: &str, start: &str, end: &str) {
    TestApp::ok(
        app.run(
            owner,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    );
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

fn agent_key_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Agent { key_id, .. } => *key_id,
        _ => panic!("expected agent actor"),
    }
}

fn person_id(actor: &Actor) -> Uuid {
    match actor {
        Actor::Person { person_id } => *person_id,
        _ => panic!("expected person actor"),
    }
}

// ── Ported from spec/requests/api/books/transactions_match_candidates_spec.rb ──

#[tokio::test]
async fn match_candidates_filters_by_amount_account_window_side_status_and_claims() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;
    create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;

    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2320", "name": "Amex", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let other_card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2330", "name": "Visa", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let supplies = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;

    let (conn, card_feed) = setup_csv_feed(&app, &owner, c, "Amex CSV", card).await;
    let txn = insert_txn(
        &app,
        c,
        conn,
        card_feed,
        "amex-1",
        "2026-01-15",
        -5_790,
        Some("AMAZON.COM"),
    )
    .await;

    // 1. Eligible posted entry matching exact amount on card credit side.
    let good = create_je(
        &app,
        &owner,
        c,
        "2026-01-15",
        "Amazon supplies",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    // 2. Different amount — excluded.
    let wrong_amount = create_je(&app, &owner, c, "2026-01-15", "Big order", supplies, card, 9_999, true).await;
    // 3. Different GL account — excluded.
    let wrong_account = create_je(
        &app,
        &owner,
        c,
        "2026-01-15",
        "Visa supplies",
        supplies,
        other_card,
        5_790,
        true,
    )
    .await;
    // 4. Outside ±7 day window — excluded.
    let too_late = create_je(
        &app,
        &owner,
        c,
        "2026-01-30",
        "Late supplies",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    let boundary_minus_7 = create_je(
        &app,
        &owner,
        c,
        "2026-01-08",
        "Boundary -7",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    let boundary_plus_7 = create_je(
        &app,
        &owner,
        c,
        "2026-01-22",
        "Boundary +7",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    let boundary_minus_8 = create_je(
        &app,
        &owner,
        c,
        "2026-01-07",
        "Boundary -8",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    // 5. Wrong side (reversal-shaped: debits card for 5790) — excluded.
    let wrong_side = create_je(
        &app,
        &owner,
        c,
        "2026-01-15",
        "Reversal-shaped refund",
        card,
        supplies,
        5_790,
        true,
    )
    .await;
    // 6. Draft entry — excluded.
    let draft = create_je(
        &app,
        &owner,
        c,
        "2026-01-15",
        "Draft supplies",
        supplies,
        card,
        5_790,
        false,
    )
    .await;
    // 7. Reversed entry — excluded (and its reversal has wrong side so also excluded).
    let reversed = create_je(
        &app,
        &owner,
        c,
        "2026-01-15",
        "Reversed supplies",
        supplies,
        card,
        5_790,
        true,
    )
    .await;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": reversed }))
            .await,
    );

    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": txn }))
            .await,
    );
    assert_eq!(res["eligible"], true);
    assert_eq!(res["reasons"], json!([]));
    let candidates = res["candidates"].as_array().unwrap();
    let ids: Vec<&str> = candidates.iter().map(|e| e["id"].as_str().unwrap()).collect();
    // Closest date first: day 0 (`good`), then distance 7 (`boundary_minus_7` before `boundary_plus_7` by date ASC).
    assert_eq!(
        ids,
        vec![
            good.to_string(),
            boundary_minus_7.to_string(),
            boundary_plus_7.to_string(),
        ]
    );
    assert_eq!(candidates[0]["journal_entry_id"], good.to_string());
    assert_eq!(candidates[0]["total_debits"], 5_790);
    assert_eq!(candidates[0]["total_credits"], 5_790);
    assert_eq!(candidates[0]["date_distance_days"], 0);
    assert_eq!(candidates[0]["eligible"], true);
    assert_eq!(candidates[0]["reasons"], json!([]));
    assert_eq!(candidates[1]["date_distance_days"], 7);
    assert_eq!(candidates[2]["date_distance_days"], 7);

    // Ensure excluded entries never appeared.
    for excluded in [
        wrong_amount,
        wrong_account,
        too_late,
        boundary_minus_8,
        wrong_side,
        draft,
        reversed,
    ] {
        assert!(
            !ids.contains(&excluded.to_string().as_str()),
            "excluded entry {excluded} must not appear in eligible candidates"
        );
    }

    // With include_ineligible=true, nearby entries on the feed's GL account carry their exact reasons.
    let all = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": txn, "limit": 50, "include_ineligible": true }),
        )
        .await,
    );
    let by_id = |target: Uuid| -> &Value {
        all["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == target.to_string())
            .unwrap_or_else(|| panic!("expected entry {target} in include_ineligible list"))
    };
    assert_eq!(by_id(good)["eligible"], true);
    assert_eq!(by_id(wrong_amount)["eligible"], false);
    assert_eq!(by_id(wrong_amount)["reasons"], json!(["amount"]));
    assert_eq!(by_id(wrong_side)["reasons"], json!(["side"]));
    assert_eq!(by_id(draft)["reasons"], json!(["not_posted"]));
    assert_eq!(by_id(reversed)["reasons"], json!(["reversed"]));
    assert_eq!(by_id(boundary_minus_8)["reasons"], json!(["date"]));
    assert_eq!(by_id(too_late)["reasons"], json!(["date"]));

    // Claim `good` from another row on a SECOND feed mapped to the SAME GL account -> excluded.
    let card_feed_2 = add_feed_account(
        &app,
        c,
        conn,
        "amex-second-feed",
        Some(card),
        "Amex Feed #2",
        FeedAccountKind::CreditCard,
    )
    .await;
    let other_txn = insert_txn(
        &app,
        c,
        conn,
        card_feed_2,
        "amex-dup-feed-1",
        "2026-01-15",
        -5_790,
        Some("AMAZON.COM"),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": other_txn, "journal_entry_id": good }),
        )
        .await,
    );

    let after_claim = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": txn }))
            .await,
    );
    let ids_after: Vec<&str> = after_claim["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert!(!ids_after.contains(&good.to_string().as_str()));

    let diag = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": txn, "limit": 50, "include_ineligible": true }),
        )
        .await,
    );
    let good_diag = diag["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == good.to_string())
        .unwrap();
    assert_eq!(good_diag["eligible"], false);
    assert_eq!(good_diag["reasons"], json!(["already_claimed"]));
}

#[tokio::test]
async fn match_candidates_orders_closest_date_first_and_caps_at_20() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;
    create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, "Checking", bank).await;

    let base_date = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
    let txn = insert_txn(&app, c, conn, feed, "t-cap", "2026-01-15", -1_000, Some("VENDOR")).await;

    // Create 25 eligible entries spread across offsets -7..=+7.
    for i in 0..25i64 {
        let offset = (i % 15) - 7; // -7..=+7
        let dt = (base_date + Duration::days(offset)).format("%Y-%m-%d").to_string();
        create_je(&app, &owner, c, &dt, &format!("Entry {i}"), expense, bank, 1_000, true).await;
    }

    let res = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": txn }))
            .await,
    );
    let cands = res["candidates"].as_array().unwrap();
    assert_eq!(cands.len(), 20, "default limit is 20");
    assert_eq!(res["count"], 20);

    // Distances are monotonically non-decreasing.
    let distances: Vec<i64> = cands
        .iter()
        .map(|e| e["date_distance_days"].as_i64().unwrap())
        .collect();
    assert!(distances.windows(2).all(|w| w[0] <= w[1]), "not sorted: {distances:?}");
    assert_eq!(distances[0], 0);

    // Custom limit works, invalid limits fail.
    let five = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": txn, "limit": 5 }),
        )
        .await,
    );
    assert_eq!(five["candidates"].as_array().unwrap().len(), 5);
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "bank_transaction.match_candidates",
                json!({ "id": txn, "limit": 0 }),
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
                "bank_transaction.match_candidates",
                json!({ "id": txn, "limit": 101 }),
            )
            .await
        ),
        "invalid_input"
    );
}

#[tokio::test]
async fn match_candidates_reports_row_level_reasons_when_unmapped_or_not_pending() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;
    create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let je = create_je(&app, &owner, c, "2026-01-15", "Posted", expense, bank, 2_500, true).await;

    let (conn, feed) = setup_csv_feed(&app, &owner, c, "Checking", bank).await;

    // Unmapped feed account.
    let u_feed = add_feed_account(
        &app,
        c,
        conn,
        "unmapped-1",
        None,
        "Unmapped Feed",
        FeedAccountKind::Bank,
    )
    .await;
    let unmapped_txn = insert_txn(&app, c, conn, u_feed, "u-1", "2026-01-15", -2_500, Some("UNMAPPED")).await;
    let res = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": unmapped_txn }),
        )
        .await,
    );
    assert_eq!(res["eligible"], false);
    assert_eq!(res["reasons"], json!(["feed_account_unmapped"]));
    assert!(res["candidates"].as_array().unwrap().is_empty());

    // Attempting to match an unmapped row fails with match_ineligible and records decision.
    let err = app
        .run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": unmapped_txn, "journal_entry_id": je }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "match_ineligible");
    assert!(err.to_string().contains("feed_account_unmapped"), "{err}");

    // Ignored (non-pending) transaction.
    let ignored_txn = insert_txn(&app, c, conn, feed, "ign-1", "2026-01-15", -2_500, Some("IGNORED")).await;
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": ignored_txn }))
            .await,
    );

    let res = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": ignored_txn }),
        )
        .await,
    );
    assert_eq!(res["eligible"], false);
    assert_eq!(res["reasons"], json!(["transaction_not_pending"]));
    assert!(res["candidates"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn unlink_matched_transaction_detaches_without_reversing_and_restores_candidate() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;
    create_period(&app, &owner, c, "Jan 2026", "2026-01-01", "2026-01-31").await;

    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2320", "name": "Amex", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let supplies = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, "Amex", card).await;
    let txn1 = insert_txn(&app, c, conn, feed, "a-1", "2026-01-15", -5_790, Some("AMAZON")).await;
    let txn2 = insert_txn(&app, c, conn, feed, "a-2", "2026-01-15", -5_790, Some("AMAZON")).await;
    let entry = create_je(&app, &owner, c, "2026-01-15", "Amazon", supplies, card, 5_790, true).await;

    // Match txn1 -> entry.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": txn1, "journal_entry_id": entry }),
        )
        .await,
    );
    // txn2 cannot see it while txn1 holds the active claim.
    let blocked = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": txn2 }))
            .await,
    );
    assert!(blocked["candidates"].as_array().unwrap().is_empty());

    // Unlink txn1 -> entry remains posted (not reversed), txn1 returns to pending.
    let unlinked = TestApp::ok(
        app.confirm(&owner, c, "bank_transaction.unlink", json!({ "id": txn1 }))
            .await,
    );
    assert_eq!(unlinked["journal_entry_action"], "detached");
    assert_eq!(unlinked["transaction"]["status"], "pending");
    assert!(unlinked["transaction"]["journal_entry_id"].is_null());

    let je_after = TestApp::ok(app.run(&owner, c, "journal.get", json!({ "id": entry })).await);
    assert_eq!(je_after["journal_entry"]["status"], "posted");

    // Entry is now eligible again for txn2.
    let restored = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": txn2 }))
            .await,
    );
    assert_eq!(restored["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(restored["candidates"][0]["id"], entry.to_string());
}

// ── Ported from spec/requests/api/v1/books/agent_proposals_spec.rb ────────────

#[tokio::test]
async fn agent_match_records_decision_posting_link_event_and_complete_lineage() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, bank_feed) = setup_csv_feed(&app, &owner, c, "Checking", bank).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let key_id = agent_key_id(&agent);

    let txn = insert_txn(
        &app,
        c,
        conn,
        bank_feed,
        "staples-1",
        "2026-02-10",
        -4_200,
        Some("STAPLES"),
    )
    .await;
    let entry = create_je(&app, &owner, c, "2026-02-10", "Staples", expense, bank, 4_200, true).await;
    create_je(&app, &owner, c, "2026-02-10", "Other", expense, bank, 9_999, true).await;

    let cands = TestApp::ok(
        app.run(&agent, c, "bank_transaction.match_candidates", json!({ "id": txn }))
            .await,
    );
    assert_eq!(cands["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(cands["candidates"][0]["journal_entry_id"], entry.to_string());

    let matched = TestApp::ok(
        app.run(
            &agent,
            c,
            "bank_transaction.match",
            json!({ "id": txn, "journal_entry_id": entry }),
        )
        .await,
    );
    assert_eq!(matched["transaction"]["status"], "matched");
    assert_eq!(matched["transaction"]["journal_entry_id"], entry.to_string());
    assert_eq!(matched["decision"]["policy_id"], "MATCH_EXISTING_ENTRY_V1");
    assert_eq!(matched["decision"]["outcome"], "auto_execute");
    assert_eq!(matched["decision"]["eligible"], true);
    assert_eq!(matched["decision"]["reasons"], json!([]));

    let match_decision_id: Uuid = matched["match_decision_id"].as_str().unwrap().parse().unwrap();

    // Check active posting link.
    assert_eq!(matched["posting"]["journal_entry_id"], entry.to_string());
    assert_eq!(matched["posting"]["lifecycle_status"], "active");
    assert_eq!(matched["posting"]["created_by_kind"], "agent");
    assert_eq!(matched["posting"]["created_by_id"], key_id.to_string());
    assert_eq!(
        matched["posting"]["mutation_decision_id"],
        match_decision_id.to_string()
    );
    assert_eq!(matched["posting"]["evidence"]["relationship"], "existing_entry_match");
    assert_eq!(matched["posting"]["evidence"]["policy_id"], "MATCH_EXISTING_ENTRY_V1");

    // Check persisted MATCH_EXISTING_ENTRY mutation decision.
    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, Some(txn), 10).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(decisions.len(), 1);
    let d = &decisions[0];
    assert_eq!(d.id, match_decision_id);
    assert_eq!(d.policy_name, "MATCH_EXISTING_ENTRY");
    assert_eq!(d.policy_version, 1);
    assert_eq!(d.action, "match_existing_entry");
    assert_eq!(d.outcome, "auto_execute");
    assert_eq!(d.reason, "invariants_satisfied");
    assert_eq!(d.source, "agent.bank_transaction.match");
    assert_eq!(d.initiator_kind, "agent");
    assert_eq!(d.initiator_id, Some(key_id));
    assert_eq!(d.subject_id, Some(txn));
    assert_eq!(d.evidence["journal_entry_id"], entry.to_string());
    assert_eq!(d.evidence["amount_cents"], -4_200);

    // Check emitted event.
    let events = TestApp::ok(
        app.run(&owner, c, "event.list", json!({ "kind": "bank_transaction.matched" }))
            .await,
    );
    let evs = events["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["entity_id"], txn.to_string());
    assert_eq!(evs[0]["mutation_decision_id"], match_decision_id.to_string());
    assert_eq!(
        evs[0]["payload"]["mutation_policy"]["policy_id"],
        "MATCH_EXISTING_ENTRY_V1"
    );

    // Check ledger.lineage from both the bank transaction and the journal entry.
    let txn_lineage = TestApp::ok(
        app.run(&owner, c, "ledger.lineage", json!({ "bank_transaction_id": txn }))
            .await,
    );
    assert_eq!(txn_lineage["lineage_status"], "complete");
    assert_eq!(txn_lineage["lifecycle"]["transaction_status"], "matched");
    assert!(
        txn_lineage["authorization"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["policy_id"] == "MATCH_EXISTING_ENTRY_V1" && a["id"] == match_decision_id.to_string())
    );

    let je_lineage = TestApp::ok(
        app.run(&owner, c, "ledger.lineage", json!({ "journal_entry_id": entry }))
            .await,
    );
    assert_eq!(je_lineage["lineage_status"], "complete");
    assert!(
        je_lineage["authorization"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["policy_id"] == "MATCH_EXISTING_ENTRY_V1" && a["id"] == match_decision_id.to_string())
    );
}

#[tokio::test]
async fn match_rejects_every_ineligible_case_and_records_reject_mutation_decisions() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let savings = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Savings", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, bank_feed) = setup_csv_feed(&app, &owner, c, "Checking", bank).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let key_id = agent_key_id(&agent);

    let txn = insert_txn(&app, c, conn, bank_feed, "t-rej", "2026-02-10", -4_200, Some("STAPLES")).await;

    let wrong_amount = create_je(&app, &owner, c, "2026-02-10", "Wrong amt", expense, bank, 4_100, true).await;
    let wrong_acct = create_je(
        &app,
        &owner,
        c,
        "2026-02-10",
        "Wrong acct",
        expense,
        savings,
        4_200,
        true,
    )
    .await;
    let wrong_side = create_je(&app, &owner, c, "2026-02-10", "Wrong side", bank, expense, 4_200, true).await;
    let outside_date = create_je(
        &app,
        &owner,
        c,
        "2026-02-20",
        "Outside date",
        expense,
        bank,
        4_200,
        true,
    )
    .await;
    let draft = create_je(&app, &owner, c, "2026-02-10", "Draft", expense, bank, 4_200, false).await;
    let reversed = create_je(&app, &owner, c, "2026-02-10", "Reversed", expense, bank, 4_200, true).await;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": reversed }))
            .await,
    );

    let claimed_entry = create_je(&app, &owner, c, "2026-02-10", "Claimed", expense, bank, 4_200, true).await;
    let claimant = insert_txn(
        &app,
        c,
        conn,
        bank_feed,
        "t-claimant",
        "2026-02-10",
        -4_200,
        Some("OTHER"),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": claimant, "journal_entry_id": claimed_entry }),
        )
        .await,
    );

    let cases = [
        (wrong_amount, "amount"),
        (wrong_acct, "account"),
        (wrong_side, "side"),
        (outside_date, "date"),
        (draft, "not_posted"),
        (reversed, "reversed"),
        (claimed_entry, "already_claimed"),
    ];

    for (je_id, expected_reason) in cases {
        let err = app
            .run(
                &agent,
                c,
                "bank_transaction.match",
                json!({ "id": txn, "journal_entry_id": je_id }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "match_ineligible", "case {expected_reason}");
        assert!(
            err.to_string().contains(expected_reason),
            "expected '{expected_reason}' in error: {err}"
        );
    }

    // Row stayed pending with zero posting links.
    let txn_after = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": txn })).await);
    assert_eq!(txn_after["transaction"]["status"], "pending");
    assert!(txn_after["transaction"]["journal_entry_id"].is_null());
    assert!(txn_after["postings"].as_array().unwrap().is_empty());

    // All 7 rejections were recorded as immutable MATCH_EXISTING_ENTRY_V1 decisions.
    let mut tx = app.store.begin(c).await.unwrap();
    let decisions = mutation_decisions::list(&mut tx, Some(txn), 20).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(decisions.len(), cases.len());
    for d in &decisions {
        assert_eq!(d.policy_name, "MATCH_EXISTING_ENTRY");
        assert_eq!(d.policy_version, 1);
        assert_eq!(d.outcome, "reject");
        assert_eq!(d.source, "agent.bank_transaction.match");
        assert_eq!(d.initiator_kind, "agent");
        assert_eq!(d.initiator_id, Some(key_id));
        assert_eq!(d.subject_id, Some(txn));
        assert_eq!(d.evidence["eligible"], false);
    }
    let recorded_reasons: Vec<&str> = decisions.iter().map(|d| d.reason.as_str()).collect();
    for (_, expected_reason) in cases {
        assert!(
            recorded_reasons.contains(&expected_reason),
            "missing recorded reject decision for {expected_reason}: {recorded_reasons:?}"
        );
    }
}

#[tokio::test]
async fn inter_account_entry_claimed_once_by_each_side_and_refuses_duplicate_side_claim() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    create_period(&app, &owner, c, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let checking = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2010", "name": "Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let (conn_chk, chk_feed) = setup_csv_feed(&app, &owner, c, "Checking", checking).await;
    let (conn_crd, crd_feed) = setup_csv_feed(&app, &owner, c, "Card", card).await;
    let (agent, _) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;

    // Book a checking -> card payment via bank_transaction.categorize on the checking row:
    // Dr Card $42.00 / Cr Checking $42.00.
    let chk_row = insert_txn(
        &app,
        c,
        conn_chk,
        chk_feed,
        "chk-pay-1",
        "2026-02-10",
        -4_200,
        Some("AMEX AUTOPAY"),
    )
    .await;
    let cat = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.categorize",
            json!({ "id": chk_row, "account_id": card }),
        )
        .await,
    );
    let transfer_entry: Uuid = cat["journal_entry"]["id"].as_str().unwrap().parse().unwrap();

    // Card side arrives a day earlier: +4200 (debit to card liability).
    let card_row = insert_txn(
        &app,
        c,
        conn_crd,
        crd_feed,
        "crd-pay-1",
        "2026-02-09",
        4_200,
        Some("PAYMENT THANK YOU"),
    )
    .await;

    let card_cands = TestApp::ok(
        app.run(
            &agent,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": card_row }),
        )
        .await,
    );
    assert_eq!(card_cands["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(
        card_cands["candidates"][0]["journal_entry_id"],
        transfer_entry.to_string()
    );

    // Agent matches the card side to the same entry.
    let matched = TestApp::ok(
        app.run(
            &agent,
            c,
            "bank_transaction.match",
            json!({ "id": card_row, "journal_entry_id": transfer_entry }),
        )
        .await,
    );
    assert_eq!(matched["transaction"]["status"], "matched");
    assert_eq!(matched["transaction"]["journal_entry_id"], transfer_entry.to_string());

    // Original checking row is still linked to the same entry.
    let chk_after = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": chk_row }))
            .await,
    );
    assert_eq!(chk_after["transaction"]["journal_entry_id"], transfer_entry.to_string());

    // A SECOND card row cannot claim the card side again.
    let card_row_2 = insert_txn(
        &app,
        c,
        conn_crd,
        crd_feed,
        "crd-pay-2",
        "2026-02-10",
        4_200,
        Some("PAYMENT THANK YOU 2"),
    )
    .await;
    let cands_2 = TestApp::ok(
        app.run(
            &agent,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": card_row_2 }),
        )
        .await,
    );
    assert!(cands_2["candidates"].as_array().unwrap().is_empty());
    let err_card_2 = app
        .run(
            &agent,
            c,
            "bank_transaction.match",
            json!({ "id": card_row_2, "journal_entry_id": transfer_entry }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_card_2.code(), "match_ineligible");
    assert!(err_card_2.to_string().contains("already_claimed"), "{err_card_2}");

    // A SECOND checking row cannot claim the checking side again.
    let chk_row_2 = insert_txn(
        &app,
        c,
        conn_chk,
        chk_feed,
        "chk-pay-2",
        "2026-02-10",
        -4_200,
        Some("AMEX AUTOPAY 2"),
    )
    .await;
    let err_chk_2 = app
        .run(
            &agent,
            c,
            "bank_transaction.match",
            json!({ "id": chk_row_2, "journal_entry_id": transfer_entry }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_chk_2.code(), "match_ineligible");
    assert!(err_chk_2.to_string().contains("already_claimed"), "{err_chk_2}");
}

#[tokio::test]
async fn multi_line_loan_payment_and_inflow_entries_match_correctly() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    create_period(&app, &owner, c, "Apr 2026", "2026-04-01", "2026-04-30").await;

    let cash = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let note_rec = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1050", "name": "Note Receivable", "account_type": "asset", "sub_type": "other_asset" }),
    )
    .await;
    let loan_pay = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2050", "name": "Loan Payable", "account_type": "liability", "sub_type": "long_term_loan" }),
    )
    .await;
    let int_inc = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4150", "name": "Interest Income", "account_type": "revenue", "sub_type": "other_income" }),
    )
    .await;
    let int_exp = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5040", "name": "Interest Expense", "account_type": "expense", "sub_type": "interest" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, "Checking", cash).await;

    // 3-line lent-loan deposit entry: Dr Cash 119018 / Cr Note Rec 80079 + Cr Interest Income 38939
    let lent_je: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-04-01",
                "memo": "Loan payment received",
                "lines": [
                    { "account_id": cash, "side": "debit", "amount": 119_018 },
                    { "account_id": note_rec, "side": "credit", "amount": 80_079 },
                    { "account_id": int_inc, "side": "credit", "amount": 38_939 },
                ]
            }),
        )
        .await,
    )["journal_entry"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": lent_je })).await);

    // 3-line borrowed-loan payment entry: Dr Loan Payable 80079 + Dr Interest Exp 38939 / Cr Cash 119018
    let borrowed_je: Uuid = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "entry_date": "2026-04-01",
                "memo": "Loan payment paid",
                "lines": [
                    { "account_id": loan_pay, "side": "debit", "amount": 80_079 },
                    { "account_id": int_exp, "side": "debit", "amount": 38_939 },
                    { "account_id": cash, "side": "credit", "amount": 119_018 },
                ]
            }),
        )
        .await,
    )["journal_entry"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    TestApp::ok(app.run(&owner, c, "journal.post", json!({ "id": borrowed_je })).await);

    let deposit = insert_txn(&app, c, conn, feed, "dep-1", "2026-04-03", 119_018, Some("721 OAK")).await;
    let withdrawal = insert_txn(&app, c, conn, feed, "wdr-1", "2026-04-03", -119_018, Some("BANK LOAN")).await;

    // Deposit sees ONLY lent_je (debit on cash).
    let dep_cands = TestApp::ok(
        app.run(&owner, c, "bank_transaction.match_candidates", json!({ "id": deposit }))
            .await,
    );
    assert_eq!(dep_cands["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(dep_cands["candidates"][0]["id"], lent_je.to_string());

    // Withdrawal sees ONLY borrowed_je (credit on cash).
    let wdr_cands = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match_candidates",
            json!({ "id": withdrawal }),
        )
        .await,
    );
    assert_eq!(wdr_cands["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(wdr_cands["candidates"][0]["id"], borrowed_je.to_string());

    // Both match cleanly.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": deposit, "journal_entry_id": lent_je }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": withdrawal, "journal_entry_id": borrowed_je }),
        )
        .await,
    );
}

#[tokio::test]
async fn match_idempotency_preview_and_concurrency_locking() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;
    create_period(&app, &owner, c, "Mar 2026", "2026-03-01", "2026-03-31").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn, feed) = setup_csv_feed(&app, &owner, c, "Checking", bank).await;

    let entry1 = create_je(&app, &owner, c, "2026-03-10", "Entry 1", expense, bank, 3_000, true).await;
    let entry2 = create_je(&app, &owner, c, "2026-03-10", "Entry 2", expense, bank, 3_000, true).await;
    let bad_entry = create_je(&app, &owner, c, "2026-03-10", "Bad amt", expense, bank, 9_999, true).await;
    let txn = insert_txn(&app, c, conn, feed, "m-1", "2026-03-10", -3_000, Some("VENDOR")).await;

    // 1. Preview on eligible and ineligible records NOTHING.
    let prev_ok = TestApp::ok(
        app.preview(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": txn, "journal_entry_id": entry1 }),
        )
        .await,
    );
    assert_eq!(prev_ok["preview"], true);
    assert_eq!(prev_ok["transaction"]["status"], "matched");

    assert_eq!(
        code(
            app.preview(
                &owner,
                c,
                "bank_transaction.match",
                json!({ "id": txn, "journal_entry_id": bad_entry }),
            )
            .await
        ),
        "match_ineligible"
    );

    let mut tx = app.store.begin(c).await.unwrap();
    assert!(
        mutation_decisions::list(&mut tx, Some(txn), 10)
            .await
            .unwrap()
            .is_empty()
    );
    tx.rollback().await.unwrap();
    let still_pending = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": txn })).await);
    assert_eq!(still_pending["transaction"]["status"], "pending");

    // 2. Commit match by person records person-initiated decision.
    let committed = TestApp::ok(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": txn, "journal_entry_id": entry1 }),
        )
        .await,
    );
    assert_eq!(committed["transaction"]["status"], "matched");
    assert_eq!(committed["posting"]["created_by_kind"], "person");
    assert_eq!(committed["posting"]["created_by_id"], person_id(&owner).to_string());

    // 3. Re-matching to the SAME entry is idempotent (`no_change`, no extra decision or link).
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "bank_transaction.match",
                json!({ "id": txn, "journal_entry_id": entry1 }),
            )
            .await
        ),
        "no_change"
    );
    let after_replay = TestApp::ok(app.run(&owner, c, "bank_transaction.get", json!({ "id": txn })).await);
    assert_eq!(after_replay["transaction"]["status"], "matched");
    assert_eq!(after_replay["transaction"]["journal_entry_id"], entry1.to_string());
    assert_eq!(after_replay["postings"].as_array().unwrap().len(), 1);

    // 4. Attempting to match an already-matched row to a DIFFERENT entry is refused.
    let err_diff = app
        .run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": txn, "journal_entry_id": entry2 }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_diff.code(), "match_ineligible");
    assert!(err_diff.to_string().contains("transaction_not_pending"), "{err_diff}");

    // 5. Concurrent matches from two pending rows on the same GL account to the same entry:
    //    row locks ensure strictly one succeeds and the other fails with `already_claimed`.
    let race_entry = create_je(&app, &owner, c, "2026-03-12", "Race", expense, bank, 7_500, true).await;
    let race_a = insert_txn(&app, c, conn, feed, "race-a", "2026-03-12", -7_500, Some("RACE A")).await;
    let race_b = insert_txn(&app, c, conn, feed, "race-b", "2026-03-12", -7_500, Some("RACE B")).await;

    let (res_a, res_b) = tokio::join!(
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": race_a, "journal_entry_id": race_entry }),
        ),
        app.run(
            &owner,
            c,
            "bank_transaction.match",
            json!({ "id": race_b, "journal_entry_id": race_entry }),
        ),
    );

    let (winner_id, loser_id, loser_err) = match (res_a, res_b) {
        (Ok(_), Err(e)) => (race_a, race_b, e),
        (Err(e), Ok(_)) => (race_b, race_a, e),
        (Ok(_), Ok(_)) => panic!("both concurrent matches succeeded on the same GL account!"),
        (Err(e1), Err(e2)) => panic!("both concurrent matches failed: {e1} / {e2}"),
    };
    assert_eq!(loser_err.code(), "match_ineligible");
    assert!(loser_err.to_string().contains("already_claimed"), "{loser_err}");

    let winner_state = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": winner_id }))
            .await,
    );
    assert_eq!(winner_state["transaction"]["status"], "matched");
    assert_eq!(winner_state["transaction"]["journal_entry_id"], race_entry.to_string());

    let loser_state = TestApp::ok(
        app.run(&owner, c, "bank_transaction.get", json!({ "id": loser_id }))
            .await,
    );
    assert_eq!(loser_state["transaction"]["status"], "pending");
    assert!(loser_state["transaction"]["journal_entry_id"].is_null());
}

#[tokio::test]
async fn permissions_rls_and_mcp_rails_verbs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let accountant = app.person("Accountant").await;
    let c1 = app.company(&owner).await;
    let c2 = app.company(&owner).await;
    app.grant(c1, &viewer, Role::Viewer).await;
    app.grant(c1, &accountant, Role::Accountant).await;
    app.open_books(&owner, c1, "2026-01-01").await;
    app.open_books(&owner, c2, "2026-01-01").await;
    create_period(&app, &owner, c1, "Feb 2026", "2026-02-01", "2026-02-28").await;
    create_period(&app, &owner, c2, "Feb 2026", "2026-02-01", "2026-02-28").await;

    let bank1 = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp1 = create_account(
        &app,
        &owner,
        c1,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let (conn1, feed1) = setup_csv_feed(&app, &owner, c1, "Checking", bank1).await;
    let txn1 = insert_txn(&app, c1, conn1, feed1, "p-1", "2026-02-10", -1_500, Some("COFFEE")).await;
    let txn2 = insert_txn(&app, c1, conn1, feed1, "p-2", "2026-02-10", -2_500, Some("TEA")).await;
    let je1 = create_je(&app, &owner, c1, "2026-02-10", "Coffee", exp1, bank1, 1_500, true).await;
    let je2 = create_je(&app, &owner, c1, "2026-02-10", "Tea", exp1, bank1, 2_500, true).await;

    // Cross-company entry in c2 is invisible from c1 (RLS).
    let bank2 = create_account(
        &app,
        &owner,
        c2,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp2 = create_account(
        &app,
        &owner,
        c2,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let je_other_co = create_je(&app, &owner, c2, "2026-02-10", "Other co", exp2, bank2, 1_500, true).await;
    assert_eq!(
        code(
            app.run(
                &owner,
                c1,
                "bank_transaction.match",
                json!({ "id": txn1, "journal_entry_id": je_other_co }),
            )
            .await
        ),
        "not_found"
    );

    // Viewer can read candidates, cannot match.
    TestApp::ok(
        app.run(&viewer, c1, "bank_transaction.match_candidates", json!({ "id": txn1 }))
            .await,
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c1,
                "bank_transaction.match",
                json!({ "id": txn1, "journal_entry_id": je1 }),
            )
            .await
        ),
        "forbidden"
    );

    // Accountant can match.
    let acct_res = TestApp::ok(
        app.run(
            &accountant,
            c1,
            "bank_transaction.match",
            json!({ "id": txn1, "journal_entry_id": je1 }),
        )
        .await,
    );
    assert_eq!(acct_res["transaction"]["status"], "matched");

    // Agent keys & MCP.
    let (_, read_key) = app.agent(c1, &owner, &[Permission::Read]).await;
    let (_, prep_key) = app.agent(c1, &owner, &[Permission::Read, Permission::Prepare]).await;

    let read_list = mcp(
        &app,
        &read_key,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let read_names: Vec<&str> = read_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(read_names.contains(&"get_match_candidates"));
    assert!(!read_names.contains(&"match_transaction"));

    let prep_list = mcp(
        &app,
        &prep_key,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let prep_names: Vec<&str> = prep_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(prep_names.contains(&"get_match_candidates"));
    assert!(prep_names.contains(&"match_transaction"));
    assert!(!prep_names.contains(&"bank_transaction_match_candidates"));
    assert!(!prep_names.contains(&"bank_transaction_match"));

    // Read-only scope agent refused when calling match_transaction via MCP.
    let denied = mcp(
        &app,
        &read_key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "match_transaction",
                "arguments": { "transaction_id": txn2, "journal_entry_id": je2 }
            }
        }),
    )
    .await;
    assert_eq!(denied["result"]["isError"], true);

    // Prepare agent calls get_match_candidates with Rails `transaction_id` + `entity`.
    let mcp_cands = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "get_match_candidates",
                "arguments": { "entity": "ignored", "transaction_id": txn2 }
            }
        }),
    )
    .await;
    assert_eq!(
        mcp_cands["result"]["structuredContent"]["candidates"][0]["journal_entry_id"],
        je2.to_string()
    );

    // Passing both `id` and `transaction_id` is rejected as invalid_input.
    let both_ids = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "get_match_candidates",
                "arguments": { "id": txn2, "transaction_id": txn2 }
            }
        }),
    )
    .await;
    assert_eq!(both_ids["result"]["isError"], true);

    // Generated tool name also works on tools/call.
    let gen_cands = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "bank_transaction_match_candidates",
                "arguments": { "id": txn2 }
            }
        }),
    )
    .await;
    assert_eq!(
        gen_cands["result"]["structuredContent"]["candidates"][0]["journal_entry_id"],
        je2.to_string()
    );

    // Prepare agent calls match_transaction via MCP with Rails `transaction_id` + `entity`.
    let mcp_match = mcp(
        &app,
        &prep_key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "match_transaction",
                "arguments": {
                    "entity": "ignored",
                    "transaction_id": txn2,
                    "journal_entry_id": je2
                }
            }
        }),
    )
    .await;
    assert_eq!(
        mcp_match["result"]["structuredContent"]["transaction"]["status"],
        "matched"
    );
    assert_eq!(
        mcp_match["result"]["structuredContent"]["transaction"]["journal_entry_id"],
        je2.to_string()
    );
    assert_eq!(
        mcp_match["result"]["structuredContent"]["decision"]["policy_id"],
        "MATCH_EXISTING_ENTRY_V1"
    );

    // Verify no extra journal entry was created (still only je1 + je2 in c1).
    let jes = TestApp::ok(app.run(&owner, c1, "journal.list", empty()).await);
    let non_ob: Vec<&Value> = jes["journal_entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["entry_type"] != "opening")
        .collect();
    assert_eq!(non_ob.len(), 2);
}
