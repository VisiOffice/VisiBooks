mod common;

use axum::body::Body;
use axum::http::Request;
use chrono::{TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::close_readiness::{CODE_INVALIDATED_RECONCILIATIONS, CODE_UNRECONCILED_ACCOUNTS};
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};
use visibooks_store::reconciliations;

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn create_period(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    name: &str,
    start: &str,
    end: &str,
) -> Uuid {
    let v = TestApp::ok(
        app.run(
            actor,
            company,
            "period.create",
            json!({ "name": name, "start_date": start, "end_date": end }),
        )
        .await,
    );
    Uuid::parse_str(v["period"]["id"].as_str().unwrap()).unwrap()
}

/// Posts a balanced two-line journal entry touching `primary_account` and `offset_account`,
/// returning `(entry_id, primary_line_id)`.
#[allow(clippy::too_many_arguments)]
async fn post_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    period_id: Uuid,
    date: &str,
    primary_account: Uuid,
    offset_account: Uuid,
    side: &str,
    amount: i64,
    memo: &str,
) -> (Uuid, Uuid) {
    let other_side = if side == "debit" { "credit" } else { "debit" };
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "period_id": period_id,
                "entry_date": date,
                "memo": memo,
                "lines": [
                    { "account_id": primary_account, "side": side, "amount": amount, "memo": memo },
                    { "account_id": offset_account, "side": other_side, "amount": amount },
                ]
            }),
        )
        .await,
    );
    let entry_id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": entry_id })).await);
    let line_id = posted["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["account_id"] == primary_account.to_string())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    (entry_id, line_id)
}

async fn setup_feed(app: &TestApp, company: Uuid, account_id: Uuid) -> (Uuid, Uuid) {
    let mut tx = app.store.begin(company).await.unwrap();
    let conn = match connections::find_csv_connection(&mut tx).await.unwrap() {
        Some(c) => c,
        None => connections::create_connection(
            &mut tx,
            company,
            &NewConnection {
                name: "Bank CSV",
                provider: Provider::Csv,
                status: ConnectionStatus::Active,
                external_ref: None,
                features: &std::collections::BTreeMap::new(),
            },
            app.now(),
        )
        .await
        .unwrap(),
    };
    let ext_id = format!("ext-{}", Uuid::now_v7());
    let feed = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            external_account_id: &ext_id,
            account_id: Some(account_id),
            name: "Checking Feed",
            kind: FeedAccountKind::Bank,
            mask: Some("1234"),
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (conn.id, feed.id)
}

async fn insert_pending_feed_txn(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    feed_account_id: Uuid,
    posted_on: &str,
    amount_cents: i64,
    description: &str,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let ext_id = format!("txn-{}", Uuid::now_v7());
    let raw = json!({});
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id,
            feed_account_id,
            external_id: &ext_id,
            posted_on: posted_on.parse().unwrap(),
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &raw,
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

async fn mcp(app: &TestApp, key: &str, body: Value) -> Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn mcp_result_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

/// Ported from Rails `reconciliations_spec.rb` (GET show):
/// verifies cleared_lines, uncleared_lines (excluding prior-reconciled,
/// reversing, draft, and post-end_date lines), totals, toggle history, and
/// that `reconciliation.get` is a pure read emitting zero events.
#[tokio::test]
async fn create_get_list_update_toggle_and_candidate_filtering() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 4, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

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
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue" }),
    )
    .await;

    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;
    let mar = create_period(&app, &owner, c, "March 2026", "2026-03-01", "2026-03-31").await;
    let apr = create_period(&app, &owner, c, "April 2026", "2026-04-01", "2026-04-30").await;

    // Prior period entry & completed reconciliation.
    let (_, prior_line) = post_entry(
        &app,
        &owner,
        c,
        feb,
        "2026-02-28",
        bank,
        revenue,
        "debit",
        1_000,
        "Prior",
    )
    .await;
    let prior_recon = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": feb, "end_date": "2026-02-28", "ending_balance_cents": 1_000 }),
        )
        .await,
    );
    let prior_id = Uuid::parse_str(prior_recon["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": prior_id, "journal_line_id": prior_line }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": prior_id }))
            .await,
    );

    // Current period lines: cleared, uncleared, reversed (+ its reversing entry), draft, and post-end_date.
    let (_, cleared_line) = post_entry(
        &app,
        &owner,
        c,
        mar,
        "2026-03-03",
        bank,
        revenue,
        "debit",
        5_000,
        "Cleared",
    )
    .await;
    let (_, uncleared_line) = post_entry(
        &app,
        &owner,
        c,
        mar,
        "2026-03-06",
        bank,
        expense,
        "credit",
        2_000,
        "Uncleared",
    )
    .await;
    let (to_rev_id, _) = post_entry(
        &app,
        &owner,
        c,
        mar,
        "2026-03-07",
        bank,
        expense,
        "credit",
        1_500,
        "Will Reverse",
    )
    .await;
    let rev_res = TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": to_rev_id }))
            .await,
    );
    let reversing_line_id: Uuid = rev_res["reversal"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["account_id"] == bank.to_string())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Post-end_date line.
    let (_, apr_line) = post_entry(
        &app,
        &owner,
        c,
        apr,
        "2026-04-01",
        bank,
        revenue,
        "debit",
        9_000,
        "After end date",
    )
    .await;

    // Draft journal entry in March.
    let draft_je = TestApp::ok(
        app.run(
            &owner,
            c,
            "journal.create",
            json!({
                "period_id": mar,
                "entry_date": "2026-03-04",
                "memo": "Draft JE",
                "lines": [
                    { "account_id": bank, "side": "debit", "amount": 3_000 },
                    { "account_id": revenue, "side": "credit", "amount": 3_000 },
                ]
            }),
        )
        .await,
    );
    let draft_line_id: Uuid = draft_je["journal_entry"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["account_id"] == bank.to_string())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Create March draft reconciliation and toggle cleared_line.
    let mar_recon = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": mar, "end_date": "2026-03-31", "ending_balance_cents": 5_500 }),
        )
        .await,
    );
    let mar_id = Uuid::parse_str(mar_recon["reconciliation"]["id"].as_str().unwrap()).unwrap();

    // Update ending balance to 6_000; unchanged update refuses with no_change.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.update",
            json!({ "id": mar_id, "ending_balance_cents": 6_000 }),
        )
        .await,
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reconciliation.update",
                json!({ "id": mar_id, "ending_balance_cents": 6_000 }),
            )
            .await
        ),
        "no_change"
    );

    // Toggle cleared_line on, then off, then back on to verify unticking keeps history.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": mar_id, "journal_line_id": cleared_line }),
        )
        .await,
    );
    let untick = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": mar_id, "journal_line_id": cleared_line }),
        )
        .await,
    );
    assert_eq!(untick["toggled"], false);
    assert_eq!(untick["item"]["lifecycle_status"], "reversed");
    assert_eq!(untick["item"]["end_reason"], "manually_uncleared");
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": mar_id, "journal_line_id": cleared_line }),
        )
        .await,
    );

    // Invalid toggle attempts are refused.
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": mar_id, "journal_line_id": prior_line }),
            )
            .await
        ),
        "line_already_reconciled"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": mar_id, "journal_line_id": draft_line_id }),
            )
            .await
        ),
        "line_not_posted"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": mar_id, "journal_line_id": reversing_line_id }),
            )
            .await
        ),
        "reversing_entry_not_reconcilable"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": mar_id, "journal_line_id": apr_line }),
            )
            .await
        ),
        "line_after_end_date"
    );

    // `reconciliation.get` is pure Read (zero events) and returns exact math & lines.
    let events_before = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    let got = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": mar_id })).await);
    let events_after = TestApp::ok(app.run(&owner, c, "event.list", empty()).await)["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_before, events_after);

    assert_eq!(got["reconciliation"]["starting_balance_cents"], 1_000);
    assert_eq!(got["reconciliation"]["cleared_delta_cents"], 5_000);
    assert_eq!(got["reconciliation"]["computed_ending_balance_cents"], 6_000);
    assert_eq!(got["reconciliation"]["difference_cents"], 0);
    assert_eq!(got["reconciliation"]["balanced"], true);
    assert_eq!(got["cleared_lines"].as_array().unwrap().len(), 1);
    assert_eq!(got["cleared_lines"][0]["id"], cleared_line.to_string());
    assert_eq!(got["uncleared_lines"].as_array().unwrap().len(), 1);
    assert_eq!(got["uncleared_lines"][0]["id"], uncleared_line.to_string());
    assert_eq!(got["pending_transactions"], json!([]));
    assert_eq!(got["item_history"].as_array().unwrap().len(), 1);

    // List filters work.
    let drafts = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.list",
            json!({ "account_id": bank, "status": "draft" }),
        )
        .await,
    );
    assert_eq!(drafts["reconciliations"].as_array().unwrap().len(), 1);
    assert_eq!(drafts["reconciliations"][0]["id"], mar_id.to_string());
}

/// Credit-normal accounts (credit cards) flip sign so positive statement balances
/// compare naturally against ledger debit-minus-credit totals across periods.
#[tokio::test]
async fn credit_normal_credit_card_reconciliation_chain() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;

    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2100", "name": "Corporate Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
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
        json!({ "number": "5010", "name": "Software", "account_type": "expense" }),
    )
    .await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;

    // Month 1: $125 charge (credit on card). Statement ending balance = +$125.00.
    let (_, charge1) = post_entry(
        &app,
        &owner,
        c,
        jan,
        "2026-01-10",
        card,
        expense,
        "credit",
        12_500,
        "SaaS",
    )
    .await;
    let r1 = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": card, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": 12_500 }),
        )
        .await,
    );
    let r1_id = Uuid::parse_str(r1["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": r1_id, "journal_line_id": charge1 }),
        )
        .await,
    );
    let done1 = TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": r1_id }))
            .await,
    );
    assert_eq!(done1["reconciliation"]["credit_normal"], true);
    assert_eq!(done1["reconciliation"]["cleared_delta_cents"], -12_500);
    assert_eq!(done1["reconciliation"]["difference_cents"], 0);

    // Month 2: pay off $125 (debit card) and charge $50 (credit card). Statement ending balance = $50.00.
    let (_, pay) = post_entry(
        &app,
        &owner,
        c,
        feb,
        "2026-02-05",
        card,
        bank,
        "debit",
        12_500,
        "Card Payment",
    )
    .await;
    let (_, charge2) = post_entry(
        &app,
        &owner,
        c,
        feb,
        "2026-02-14",
        card,
        expense,
        "credit",
        5_000,
        "Hosting",
    )
    .await;
    let r2 = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": card, "period_id": feb, "end_date": "2026-02-28", "ending_balance_cents": 5_000 }),
        )
        .await,
    );
    let r2_id = Uuid::parse_str(r2["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": r2_id, "journal_line_id": pay }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": r2_id, "journal_line_id": charge2 }),
        )
        .await,
    );
    let done2 = TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": r2_id }))
            .await,
    );
    assert_eq!(done2["reconciliation"]["starting_balance_cents"], -12_500);
    assert_eq!(done2["reconciliation"]["cleared_delta_cents"], 7_500);
    assert_eq!(done2["reconciliation"]["difference_cents"], 0);
    assert_eq!(done2["reconciliation"]["status"], "completed");
}

/// Ported from Rails `reconciliation_coverage_spec.rb`:
/// first reconciliation measures 100% coverage across all prior months since first
/// activity; subsequent reconciliations start coverage the day after the prior recon;
/// pending feed rows on or before end_date block completion.
#[tokio::test]
async fn coverage_and_completion_gates() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 8, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1020", "name": "Joint Savings", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let interest = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4001", "name": "Interest", "account_type": "revenue" }),
    )
    .await;

    let mut line_ids = Vec::new();
    let mut jul_period = Uuid::nil();
    for month in 1u32..=7 {
        let start = format!("2026-{month:02}-01");
        let end = match month {
            2 => "2026-02-28".to_owned(),
            4 | 6 => format!("2026-{month:02}-30"),
            _ => format!("2026-{month:02}-31"),
        };
        let pid = create_period(&app, &owner, c, &format!("2026-{month:02}"), &start, &end).await;
        if month == 7 {
            jul_period = pid;
        }
        let (_, lid) = post_entry(
            &app,
            &owner,
            c,
            pid,
            &format!("2026-{month:02}-28"),
            bank,
            interest,
            "debit",
            1,
            "Penny interest",
        )
        .await;
        line_ids.push(lid);
    }

    let (conn_id, feed_id) = setup_feed(&app, c, bank).await;
    let pending_in_range = insert_pending_feed_txn(&app, c, conn_id, feed_id, "2026-07-20", 1, "Pending Jul").await;
    let _pending_after = insert_pending_feed_txn(&app, c, conn_id, feed_id, "2026-08-01", 1, "Pending Aug").await;

    let recon = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jul_period, "end_date": "2026-07-31", "ending_balance_cents": 7 }),
        )
        .await,
    );
    let recon_id = Uuid::parse_str(recon["reconciliation"]["id"].as_str().unwrap()).unwrap();

    // Clear 6 of 7 lines -> blocked by not_balanced, pending_transactions, incomplete_coverage.
    for &lid in &line_ids[..6] {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": recon_id, "journal_line_id": lid }),
            )
            .await,
        );
    }
    assert_eq!(
        code(
            app.run(&owner, c, "reconciliation.complete", json!({ "id": recon_id }))
                .await
        ),
        "not_balanced"
    );

    // Clear the 7th line -> balanced (7/7 = 100%), still blocked by pending feed row on 2026-07-20.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": recon_id, "journal_line_id": line_ids[6] }),
        )
        .await,
    );
    let detail = TestApp::ok(
        app.run(&owner, c, "reconciliation.get", json!({ "id": recon_id }))
            .await,
    );
    assert_eq!(detail["reconciliation"]["total_lines"], 7);
    assert_eq!(detail["reconciliation"]["coverage_pct"], 100);
    assert_eq!(detail["reconciliation"]["pending_transaction_count"], 1);
    assert_eq!(
        code(
            app.run(&owner, c, "reconciliation.complete", json!({ "id": recon_id }))
                .await
        ),
        "pending_transactions"
    );

    // Ignore the in-range pending row (August pending row does NOT block July).
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": pending_in_range }))
            .await,
    );
    let completed = TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );
    assert_eq!(completed["reconciliation"]["status"], "completed");

    // August reconciliation starts coverage 2026-08-01 and allows outstanding uncleared lines.
    let aug = create_period(&app, &owner, c, "August 2026", "2026-08-01", "2026-08-31").await;
    let (_, aug_cleared) = post_entry(
        &app,
        &owner,
        c,
        aug,
        "2026-08-10",
        bank,
        interest,
        "debit",
        10,
        "Cleared",
    )
    .await;
    let (_, _aug_outstanding) = post_entry(
        &app,
        &owner,
        c,
        aug,
        "2026-08-30",
        bank,
        interest,
        "debit",
        50,
        "In transit",
    )
    .await;
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": _pending_after }))
            .await,
    );

    let aug_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": aug, "end_date": "2026-08-31", "ending_balance_cents": 17 }),
        )
        .await,
    );
    let aug_id = Uuid::parse_str(aug_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": aug_id, "journal_line_id": aug_cleared }),
        )
        .await,
    );
    let aug_detail = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": aug_id })).await);
    assert_eq!(aug_detail["reconciliation"]["total_lines"], 2);
    assert_eq!(aug_detail["reconciliation"]["cleared_lines"], 1);
    assert_eq!(aug_detail["reconciliation"]["coverage_pct"], 50);
    // Prior reconciliation exists, so 50% coverage still completes when balanced!
    let aug_done = TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": aug_id }))
            .await,
    );
    assert_eq!(aug_done["reconciliation"]["status"], "completed");
}

/// Ported from Rails `reconciliations_spec.rb` (DELETE, POST void, POST restart):
/// pristine draft is deleted, draft with item history is abandoned as voided,
/// voiding reopens a closed period, refuses if a later completed recon exists,
/// and restart reopens a voided or invalidated reconciliation as a draft.
#[tokio::test]
async fn delete_abandon_void_and_restart_lifecycle() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Revenue", "account_type": "revenue" }),
    )
    .await;

    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;

    // 1. Pristine draft is hard-deleted.
    let pristine = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": 0 }),
        )
        .await,
    );
    let pristine_id = Uuid::parse_str(pristine["reconciliation"]["id"].as_str().unwrap()).unwrap();
    let del = TestApp::ok(
        app.run(&owner, c, "reconciliation.delete", json!({ "id": pristine_id }))
            .await,
    );
    assert_eq!(del["deleted"], true);
    assert_eq!(del["abandoned"], false);
    assert_eq!(
        code(
            app.run(&owner, c, "reconciliation.get", json!({ "id": pristine_id }))
                .await
        ),
        "not_found"
    );

    // 2. Draft with items is abandoned (kept as voided audit record, items voided).
    let (_, jan_line) = post_entry(&app, &owner, c, jan, "2026-01-15", bank, rev, "debit", 1_000, "Jan").await;
    let dirty = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": 1_000 }),
        )
        .await,
    );
    let dirty_id = Uuid::parse_str(dirty["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": dirty_id, "journal_line_id": jan_line }),
        )
        .await,
    );
    let abandoned = TestApp::ok(
        app.run(&owner, c, "reconciliation.delete", json!({ "id": dirty_id }))
            .await,
    );
    assert_eq!(abandoned["abandoned"], true);
    assert_eq!(abandoned["deleted"], false);
    assert_eq!(abandoned["reconciliation"]["status"], "voided");

    let abandoned_got = TestApp::ok(
        app.run(&owner, c, "reconciliation.get", json!({ "id": dirty_id }))
            .await,
    );
    assert_eq!(abandoned_got["item_history"][0]["lifecycle_status"], "voided");
    assert_eq!(
        abandoned_got["item_history"][0]["end_reason"],
        "reconciliation_abandoned"
    );

    // 3. Restart the abandoned reconciliation back into draft and complete it.
    let restarted = TestApp::ok(
        app.run(&owner, c, "reconciliation.restart", json!({ "id": dirty_id }))
            .await,
    );
    assert_eq!(restarted["reconciliation"]["status"], "draft");
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": dirty_id, "journal_line_id": jan_line }),
        )
        .await,
    );
    // Cannot void a draft.
    assert_eq!(
        code(
            app.confirm(&owner, c, "reconciliation.void", json!({ "id": dirty_id }))
                .await
        ),
        "reconciliation_not_voidable"
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": dirty_id }))
            .await,
    );

    // Complete February as well -> voiding January is refused while February is completed.
    let (_, feb_line) = post_entry(&app, &owner, c, feb, "2026-02-15", bank, rev, "debit", 2_000, "Feb").await;
    let feb_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": feb, "end_date": "2026-02-28", "ending_balance_cents": 3_000 }),
        )
        .await,
    );
    let feb_id = Uuid::parse_str(feb_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": feb_id, "journal_line_id": feb_line }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": feb_id }))
            .await,
    );

    assert_eq!(
        code(
            app.confirm(&owner, c, "reconciliation.void", json!({ "id": dirty_id }))
                .await
        ),
        "later_reconciliation_exists"
    );

    // Close February, then void February -> voids items AND reopens February period!
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": feb })).await);
    let voided_feb = TestApp::ok(
        app.confirm(&owner, c, "reconciliation.void", json!({ "id": feb_id }))
            .await,
    );
    assert_eq!(voided_feb["reconciliation"]["status"], "voided");
    assert_eq!(voided_feb["period_reopened"], true);
    assert_eq!(voided_feb["period"]["status"], "open");

    let feb_got = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": feb_id })).await);
    assert_eq!(feb_got["cleared_lines"].as_array().unwrap().len(), 0);
    assert_eq!(feb_got["item_history"][0]["lifecycle_status"], "voided");
    assert_eq!(feb_got["item_history"][0]["end_reason"], "reconciliation_voided");
}

/// Ported from Rails `reconciliation_release_spec.rb`:
/// when a later-period draft holds an earlier-period line and the earlier
/// reconciliation claims it, the later draft releases it with audit history so
/// a journal line is never active in two reconciliations simultaneously.
#[tokio::test]
async fn earlier_reconciliation_releases_line_from_later_draft() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-12-01").await;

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
    let jan = create_period(&app, &owner, c, "January 2026", "2026-01-01", "2026-01-31").await;
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;

    let (_, jan_line) = post_entry(
        &app,
        &owner,
        c,
        jan,
        "2026-01-15",
        bank,
        expense,
        "credit",
        10_000,
        "Jan",
    )
    .await;
    let (_, feb_line) = post_entry(
        &app,
        &owner,
        c,
        feb,
        "2026-02-15",
        bank,
        expense,
        "credit",
        20_000,
        "Feb",
    )
    .await;

    let feb_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": feb, "end_date": "2026-02-28", "ending_balance_cents": -30_000 }),
        )
        .await,
    );
    let feb_id = Uuid::parse_str(feb_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": feb_id, "journal_line_id": jan_line }),
        )
        .await,
    );
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": feb_id, "journal_line_id": feb_line }),
        )
        .await,
    );

    // January draft claims jan_line -> automatically releases it from Feb draft.
    let jan_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": -10_000 }),
        )
        .await,
    );
    let jan_id = Uuid::parse_str(jan_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    let claimed = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": jan_id, "journal_line_id": jan_line }),
        )
        .await,
    );
    assert_eq!(claimed["released_from_reconciliation_id"], feb_id.to_string());
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": jan_id }))
            .await,
    );

    let feb_got = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": feb_id })).await);
    assert_eq!(feb_got["cleared_lines"].as_array().unwrap().len(), 1);
    assert_eq!(feb_got["cleared_lines"][0]["id"], feb_line.to_string());
    assert_eq!(feb_got["item_history"][0]["lifecycle_status"], "reversed");
    assert_eq!(
        feb_got["item_history"][0]["end_reason"],
        "claimed_by_earlier_reconciliation"
    );
    assert_eq!(feb_got["reconciliation"]["starting_balance_cents"], -10_000);
    assert_eq!(feb_got["reconciliation"]["cleared_delta_cents"], -20_000);
    assert_eq!(feb_got["reconciliation"]["difference_cents"], 0);
}

/// Event-driven invalidation (replaces Rails view-time `check_invalidation!`):
/// - Reversing a cleared line's journal entry invalidates immediately with `entry_reversed`.
/// - Reopening a covered period lists affected reconciliations in `period.reopen_impact`
///   and invalidates them immediately in `period.reopen` with `period_reopened`, without
///   affecting reconciliations of later periods.
/// - Replacing opening balances tombstones items and reopens affected reconciliations.
#[tokio::test]
async fn event_driven_invalidation_on_reversal_period_reopen_and_opening_balance() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue" }),
    )
    .await;

    // Open books with $1,000 opening balance on Checking.
    TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": bank, "debit": 100_000 }]
            }),
        )
        .await,
    );

    let periods = TestApp::ok(app.run(&owner, c, "period.list", empty()).await);
    let jan: Uuid = periods["periods"][0]["id"].as_str().unwrap().parse().unwrap();
    let feb = create_period(&app, &owner, c, "February 2026", "2026-02-01", "2026-02-28").await;

    let (jan_je_id, jan_line) = post_entry(
        &app,
        &owner,
        c,
        jan,
        "2026-01-15",
        bank,
        rev,
        "debit",
        50_000,
        "Jan Sale",
    )
    .await;

    // Complete January reconciliation (clearing both opening line and jan_line).
    let jan_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": 150_000 }),
        )
        .await,
    );
    let jan_id = Uuid::parse_str(jan_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    let jan_got = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": jan_id })).await);
    for l in jan_got["uncleared_lines"].as_array().unwrap() {
        TestApp::ok(
            app.run(
                &owner,
                c,
                "reconciliation.toggle_line",
                json!({ "id": jan_id, "journal_line_id": l["id"] }),
            )
            .await,
        );
    }
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": jan_id }))
            .await,
    );

    // Complete February reconciliation as well.
    let (_, feb_line) = post_entry(
        &app,
        &owner,
        c,
        feb,
        "2026-02-15",
        bank,
        rev,
        "debit",
        25_000,
        "Feb Sale",
    )
    .await;
    let feb_r = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": feb, "end_date": "2026-02-28", "ending_balance_cents": 175_000 }),
        )
        .await,
    );
    let feb_id = Uuid::parse_str(feb_r["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": feb_id, "journal_line_id": feb_line }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": feb_id }))
            .await,
    );

    // 1. Close Jan -> check reopen_impact -> reopen Jan -> Jan recon invalidated immediately, Feb untouched!
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);
    let impact = TestApp::ok(app.run(&owner, c, "period.reopen_impact", json!({ "id": jan })).await);
    assert_eq!(impact["affected_reconciliations"].as_array().unwrap().len(), 1);
    assert_eq!(impact["affected_reconciliations"][0]["id"], jan_id.to_string());

    let reopened = TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": jan })).await);
    assert_eq!(reopened["affected_reconciliations"].as_array().unwrap().len(), 1);
    assert_eq!(
        reopened["affected_reconciliations"][0]["stale_reason"],
        "period_reopened"
    );

    // Verify directly in DB (without calling reconciliation.get!) that status is already invalidated.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let jan_db = reconciliations::get(&mut tx, jan_id).await.unwrap().unwrap();
        assert_eq!(jan_db.status.as_str(), "invalidated");
        assert_eq!(jan_db.stale_reason.unwrap().as_str(), "period_reopened");
        assert_eq!(jan_db.invalidation_reasons.len(), 1);
        let feb_db = reconciliations::get(&mut tx, feb_id).await.unwrap().unwrap();
        assert_eq!(feb_db.status.as_str(), "completed");
        tx.rollback().await.unwrap();
    }

    // 2. Restart & re-complete January, then reverse jan_je_id -> immediately invalidated with entry_reversed!
    TestApp::ok(
        app.run(&owner, c, "reconciliation.restart", json!({ "id": jan_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": jan_id }))
            .await,
    );
    let _ = jan_line;
    TestApp::ok(
        app.confirm(&owner, c, "journal.reverse", json!({ "id": jan_je_id }))
            .await,
    );

    {
        let mut tx = app.store.begin(c).await.unwrap();
        let jan_db = reconciliations::get(&mut tx, jan_id).await.unwrap().unwrap();
        assert_eq!(jan_db.status.as_str(), "invalidated");
        assert_eq!(jan_db.stale_reason.unwrap().as_str(), "entry_reversed");
        assert_eq!(jan_db.invalidation_reasons[0].journal_entry_id, Some(jan_je_id));
        tx.rollback().await.unwrap();
    }

    // 3. Re-saving opening balances detaches opening line items and reopens jan_id back to draft!
    let ob_saved = TestApp::ok(
        app.confirm(
            &owner,
            c,
            "opening_balance.save",
            json!({
                "ledger_start_date": "2026-01-01",
                "lines": [{ "account_id": bank, "debit": 120_000 }]
            }),
        )
        .await,
    );
    let reopened_ids = ob_saved["reopened_reconciliation_ids"].as_array().unwrap();
    assert!(reopened_ids.iter().any(|id| id == &json!(jan_id)));
    let jan_after_ob = TestApp::ok(app.run(&owner, c, "reconciliation.get", json!({ "id": jan_id })).await);
    assert_eq!(jan_after_ob["reconciliation"]["status"], "draft");
}

/// Close readiness and `period.close` gates for `unreconciled_accounts` and
/// `invalidated_reconciliations`.
#[tokio::test]
async fn close_readiness_and_period_close_enforce_reconciliation_gates() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Sales", "account_type": "revenue" }),
    )
    .await;
    let _ = setup_feed(&app, c, bank).await;

    let jan: Uuid = TestApp::ok(app.run(&owner, c, "period.list", empty()).await)["periods"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let (je_id, bank_line) = post_entry(
        &app,
        &owner,
        c,
        jan,
        "2026-01-15",
        bank,
        rev,
        "debit",
        10_000,
        "Deposit",
    )
    .await;

    // 1. Feed-backed bank account has uncleared posted line -> blocked by unreconciled_accounts!
    let r1 = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": jan }))
            .await,
    );
    assert_eq!(r1["ready"], false);
    assert_eq!(r1["blockers"][0]["code"], CODE_UNRECONCILED_ACCOUNTS);
    assert_eq!(
        code(app.run(&owner, c, "period.close", json!({ "id": jan })).await),
        CODE_UNRECONCILED_ACCOUNTS
    );

    // 2. Complete the reconciliation -> ready becomes true and period closes!
    let rec = TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.create",
            json!({ "account_id": bank, "period_id": jan, "end_date": "2026-01-31", "ending_balance_cents": 10_000 }),
        )
        .await,
    );
    let rec_id = Uuid::parse_str(rec["reconciliation"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.toggle_line",
            json!({ "id": rec_id, "journal_line_id": bank_line }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": rec_id }))
            .await,
    );

    let r2 = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": jan }))
            .await,
    );
    assert_eq!(r2["ready"], true);
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);

    // 3. Reopen January -> reconciliation invalidated -> blocked by invalidated_reconciliations!
    TestApp::ok(app.confirm(&owner, c, "period.reopen", json!({ "id": jan })).await);
    let r3 = TestApp::ok(
        app.run(&owner, c, "report.close_readiness", json!({ "period_id": jan }))
            .await,
    );
    assert_eq!(r3["ready"], false);
    assert_eq!(r3["blockers"][0]["code"], CODE_INVALIDATED_RECONCILIATIONS);
    assert_eq!(
        code(app.run(&owner, c, "period.close", json!({ "id": jan })).await),
        CODE_INVALIDATED_RECONCILIATIONS
    );

    // 4. Restart & re-complete (keeping the cleared line) -> closes cleanly again!
    let _ = je_id;
    TestApp::ok(
        app.run(&owner, c, "reconciliation.restart", json!({ "id": rec_id }))
            .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": rec_id }))
            .await,
    );
    TestApp::ok(app.run(&owner, c, "period.close", json!({ "id": jan })).await);
}

/// Ported from Rails `agent_draft_reconciliation_spec.rb`:
/// MCP `get_reconciliation_status` and `draft_reconciliation` (dry-run by default),
/// Rails `ending_balance_minor` alias, preserving ticks when `journal_line_ids` is
/// omitted, explicit empty list clearing ticks, conflict codes, permissions, and RLS.
#[tokio::test]
async fn mcp_reconciliation_status_draft_reconciliation_permissions_and_rls() {
    let Some(app) = TestApp::new().await else { return };
    app.set_now(Utc.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap());

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let other_owner = app.person("Other").await;
    let c = app.company(&owner).await;
    let c2 = app.company(&other_owner).await;
    app.grant(c, &viewer, Role::Viewer).await;
    app.open_books(&owner, c, "2026-01-01").await;
    app.open_books(&other_owner, c2, "2026-01-01").await;

    let (agent_actor, key) = app.agent(c, &owner, &[Permission::Read, Permission::Prepare]).await;
    let (_ro_actor, ro_key) = app.agent(c, &owner, &[Permission::Read]).await;

    let bank = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1010", "name": "Mega Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let card = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "2100", "name": "Corporate Card", "account_type": "liability", "sub_type": "credit_card" }),
    )
    .await;
    let clearing_with_feed = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "1090", "name": "Stripe Clearing", "account_type": "asset", "sub_type": "clearing" }),
    )
    .await;
    let expense = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "5010", "name": "Supplies", "account_type": "expense" }),
    )
    .await;
    let revenue = create_account(
        &app,
        &owner,
        c,
        json!({ "number": "4010", "name": "Services", "account_type": "revenue" }),
    )
    .await;
    let foreign_bank = create_account(
        &app,
        &other_owner,
        c2,
        json!({ "number": "1010", "name": "Foreign Bank", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;

    let (conn_id, feed_id) = setup_feed(&app, c, bank).await;
    let _ = setup_feed(&app, c, clearing_with_feed).await;

    let sep = create_period(&app, &owner, c, "September 2026", "2026-09-01", "2026-09-30").await;
    let oct = create_period(&app, &owner, c, "October 2026", "2026-10-01", "2026-10-31").await;

    let (_, dep1) = post_entry(
        &app,
        &owner,
        c,
        sep,
        "2026-09-05",
        bank,
        revenue,
        "debit",
        20_000,
        "Deposit A",
    )
    .await;
    let (_, pmt1) = post_entry(
        &app,
        &owner,
        c,
        sep,
        "2026-09-12",
        bank,
        expense,
        "credit",
        5_000,
        "Vendor B",
    )
    .await;
    let (_, _oct_dep) = post_entry(
        &app,
        &owner,
        c,
        oct,
        "2026-10-02",
        bank,
        revenue,
        "debit",
        9_999,
        "Oct deposit",
    )
    .await;
    let (_, cc_charge) = post_entry(
        &app,
        &owner,
        c,
        sep,
        "2026-09-10",
        card,
        expense,
        "credit",
        12_500,
        "Software",
    )
    .await;
    let pending_sep = insert_pending_feed_txn(&app, c, conn_id, feed_id, "2026-09-20", -1_000, "Pending").await;

    // 1. MCP tools/list advertises get_reconciliation_status and draft_reconciliation (dry_run default true),
    //    and omits person_only commands reconciliation_complete and reconciliation_void.
    let list_res = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_reconciliation_status"));
    let draft_tool = tools.iter().find(|t| t["name"] == "draft_reconciliation").unwrap();
    assert_eq!(draft_tool["inputSchema"]["properties"]["dry_run"]["default"], true);
    assert!(!tools.iter().any(|t| t["name"] == "reconciliation_complete"));
    assert!(!tools.iter().any(|t| t["name"] == "reconciliation_void"));

    // 2. get_reconciliation_status returns bank, card, AND clearing_with_feed (excludes expense/revenue).
    let status_res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "get_reconciliation_status", "arguments": { "entity": "team:1" } }
        }),
    )
    .await;
    let status_json = mcp_result_json(&status_res);
    let accts = status_json["accounts"].as_array().unwrap();
    assert_eq!(accts.len(), 3);
    let bank_status = accts.iter().find(|a| a["account_number"] == "1010").unwrap();
    assert_eq!(bank_status["book_balance_cents"], 24_999);
    assert_eq!(bank_status["pending_transaction_count"], 1);
    assert_eq!(bank_status["last_reconciled_through"], Value::Null);

    // 3. draft_reconciliation defaults to dry_run=true -> writes nothing, reports blockers & candidates.
    let dry_res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_number": "1010",
                    "end_date": "2026-09-30",
                    "ending_balance_minor": 15_000,
                    "journal_line_ids": [dep1]
                }
            }
        }),
    )
    .await;
    let dry_json = mcp_result_json(&dry_res);
    assert_eq!(dry_json["preview"], true);
    let r = &dry_json;
    assert_eq!(r["dry_run"], true);
    assert_eq!(r["action"], "create");
    assert_eq!(r["starting_balance_cents"], 0);
    assert_eq!(r["cleared_delta_cents"], 20_000);
    assert_eq!(r["difference_cents"], -5_000);
    assert_eq!(r["balanced"], false);
    assert_eq!(r["pending_transaction_count"], 1);
    assert_eq!(r["complete_blocked"], true);
    assert_eq!(r["complete_blockers"].as_array().unwrap().len(), 3);
    assert_eq!(r["uncleared_lines"].as_array().unwrap().len(), 2);

    // Nothing written to DB by dry run (even for a month without a period yet).
    assert_eq!(
        TestApp::ok(app.run(&owner, c, "reconciliation.list", empty()).await)["reconciliations"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 4. dry_run=false creates the draft in place, preserves ticks when omitted, clears on [].
    TestApp::ok(
        app.run(&owner, c, "bank_transaction.ignore", json!({ "id": pending_sep }))
            .await,
    );
    let real_res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_number": "1010",
                    "end_date": "2026-09-30",
                    "ending_balance_minor": 15_000,
                    "journal_line_ids": [dep1, pmt1],
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    let real_json = mcp_result_json(&real_res);
    assert_eq!(real_json["dry_run"], false);
    assert_eq!(real_json["action"], "create");
    assert_eq!(real_json["status"], "draft");
    assert_eq!(real_json["difference_cents"], 0);
    assert_eq!(real_json["complete_blocked"], false);
    let recon_id = Uuid::parse_str(real_json["reconciliation_id"].as_str().unwrap()).unwrap();

    // Update balance omitting journal_line_ids -> preserves both existing ticks!
    let upd_preserve = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_id": bank,
                    "end_date": "2026-09-30",
                    "ending_balance_cents": 16_000,
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    let upd_json = mcp_result_json(&upd_preserve);
    assert_eq!(upd_json["action"], "update");
    assert_eq!(upd_json["cleared_journal_line_ids"].as_array().unwrap().len(), 2);
    assert_eq!(upd_json["added_line_ids"], json!([]));
    assert_eq!(upd_json["removed_line_ids"], json!([]));

    // Explicit empty list [] clears all ticks (reversing them with agent_draft_updated).
    let cleared_all = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_id": bank,
                    "end_date": "2026-09-30",
                    "ending_balance_cents": 0,
                    "journal_line_ids": [],
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    let cleared_json = mcp_result_json(&cleared_all);
    assert_eq!(cleared_json["cleared_journal_line_ids"], json!([]));
    assert_eq!(cleared_json["removed_line_ids"].as_array().unwrap().len(), 2);

    let after_clear = TestApp::ok(
        app.run(&owner, c, "reconciliation.get", json!({ "id": recon_id }))
            .await,
    );
    assert_eq!(after_clear["item_history"].as_array().unwrap().len(), 2);
    assert_eq!(after_clear["item_history"][0]["end_reason"], "agent_draft_updated");

    // 5. Credit card via draft_reconciliation balances with positive statement balance.
    let cc_res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_number": "2100",
                    "end_date": "2026-09-30",
                    "ending_balance_minor": 12_500,
                    "journal_line_ids": [cc_charge],
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    let cc_json = mcp_result_json(&cc_res);
    assert_eq!(cc_json["credit_normal"], true);
    assert_eq!(cc_json["cleared_delta_cents"], -12_500);
    assert_eq!(cc_json["difference_cents"], 0);
    assert_eq!(cc_json["balanced"], true);

    // 6. Auto-creates open monthly period when none exists for end_date (Nov 2026).
    let nov_res = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": {
                    "account_id": card,
                    "end_date": "2026-11-30",
                    "ending_balance_cents": 12_500,
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    let nov_json = mcp_result_json(&nov_res);
    assert_eq!(nov_json["period"]["name"], "November 2026");

    // 7. Complete September on bank -> draft_reconciliation refuses already_reconciled & later_reconciliation_exists.
    TestApp::ok(
        app.run(
            &owner,
            c,
            "reconciliation.draft",
            json!({
                "account_id": bank,
                "end_date": "2026-09-30",
                "ending_balance_cents": 15_000,
                "journal_line_ids": [dep1, pmt1]
            }),
        )
        .await,
    );
    TestApp::ok(
        app.run(&owner, c, "reconciliation.complete", json!({ "id": recon_id }))
            .await,
    );

    assert_eq!(
        code(
            app.run(
                &agent_actor,
                c,
                "reconciliation.draft",
                json!({ "account_id": bank, "end_date": "2026-09-30", "ending_balance_cents": 15_000 }),
            )
            .await
        ),
        "already_reconciled"
    );
    assert_eq!(
        code(
            app.run(
                &agent_actor,
                c,
                "reconciliation.draft",
                json!({ "account_id": bank, "end_date": "2026-08-31", "ending_balance_cents": 0 }),
            )
            .await
        ),
        "later_reconciliation_exists"
    );

    // Non-reconcilable account, foreign account (RLS), and unknown journal_line_id are refused.
    assert_eq!(
        code(
            app.run(
                &agent_actor,
                c,
                "reconciliation.draft",
                json!({ "account_id": expense, "end_date": "2026-10-31", "ending_balance_cents": 0 }),
            )
            .await
        ),
        "account_not_reconcilable"
    );
    assert_eq!(
        code(
            app.run(
                &agent_actor,
                c,
                "reconciliation.draft",
                json!({ "account_id": foreign_bank, "end_date": "2026-10-31", "ending_balance_cents": 0 }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &agent_actor,
                c,
                "reconciliation.draft",
                json!({
                    "account_id": bank,
                    "end_date": "2026-10-31",
                    "ending_balance_cents": 0,
                    "journal_line_ids": [Uuid::now_v7()]
                }),
            )
            .await
        ),
        "invalid_journal_line_ids"
    );

    // 8. Permissions & person_only enforcement + RLS isolation.
    assert_eq!(
        code(
            app.run(&agent_actor, c, "reconciliation.complete", json!({ "id": recon_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.confirm(&agent_actor, c, "reconciliation.void", json!({ "id": recon_id }))
                .await
        ),
        "person_only"
    );
    assert_eq!(
        code(
            app.run(
                &viewer,
                c,
                "reconciliation.create",
                json!({
                    "account_id": bank, "end_date": "2026-10-31", "ending_balance_cents": 0
                })
            )
            .await
        ),
        "forbidden"
    );
    let ro_err = mcp(
        &app,
        &ro_key,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "draft_reconciliation",
                "arguments": { "account_id": bank, "end_date": "2026-10-31", "ending_balance_cents": 0 }
            }
        }),
    )
    .await;
    assert_eq!(ro_err["result"]["isError"], true);

    // Cross-tenant RLS isolation: company 2 cannot see company 1's reconciliation.
    assert_eq!(
        code(
            app.run(&other_owner, c2, "reconciliation.get", json!({ "id": recon_id }))
                .await
        ),
        "not_found"
    );
}
