//! Integration tests for issue #46: feed health (balance drift, balance check
//! unavailable, disconnected/stalled connections, funded accounts without feeds,
//! feed cadence, pre-ledger pending rows, provider disagreements, provider
//! acknowledgements + MCP `acknowledge_transactions`, `feed_account.stale`, and
//! `report.feed_health`).
//!
//! Ports the Rails specs listed in issue #46:
//! - `spec/services/books/reports/invariant_check_spec.rb` (feed checks)
//! - `spec/services/books/reports/exceptions_spec.rb` (feed health items, sorting, summary)
//! - `spec/services/books/reports/balance_check_unavailable_spec.rb`
//! - `spec/services/books/stale_feeds_spec.rb`
//! - `spec/requests/api/v1/books/agent_acknowledge_transactions_spec.rb`

mod common;

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::Request;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};
use visibooks_domain::feed_health::BALANCES_PERMISSION_MISSING;
use visibooks_domain::invariants::{
    CHECK_BALANCE_CHECK_UNAVAILABLE, CHECK_BANK_BALANCE_DRIFT, CHECK_DISCONNECTED_FEED, CHECK_FEEDS_ARE_CURRENT,
    CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS, CHECK_PENDING_ROWS_CAN_POST, CHECK_PROVIDER_AGREES_WITH_THE_ROW,
};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};
use visibooks_store::feed_health as store_feed_health;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn ts(y: i32, m: u32, day: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()
}

async fn create_account(app: &TestApp, actor: &visibooks_server::Actor, company: Uuid, input: Value) -> Uuid {
    let v = TestApp::ok(app.run(actor, company, "account.create", input).await);
    Uuid::parse_str(v["account"]["id"].as_str().unwrap()).unwrap()
}

async fn post_entry(
    app: &TestApp,
    actor: &visibooks_server::Actor,
    company: Uuid,
    date: &str,
    debit_acct: Uuid,
    credit_acct: Uuid,
    amount: i64,
) -> Uuid {
    let created = TestApp::ok(
        app.run(
            actor,
            company,
            "journal.create",
            json!({
                "entry_date": date,
                "lines": [
                    { "account_id": debit_acct, "side": "debit", "amount": amount },
                    { "account_id": credit_acct, "side": "credit", "amount": amount },
                ]
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["journal_entry"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(app.run(actor, company, "journal.post", json!({ "id": id })).await);
    id
}

async fn seed_connection(
    app: &TestApp,
    company: Uuid,
    name: &str,
    provider: Provider,
    status: ConnectionStatus,
    last_synced_at: Option<DateTime<Utc>>,
    last_error: Option<&str>,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name,
            provider,
            status,
            external_ref: None,
            features: &BTreeMap::from([("feed".to_owned(), true)]),
        },
        app.now(),
    )
    .await
    .unwrap();
    if last_synced_at.is_some() || last_error.is_some() {
        sqlx::query("UPDATE connections SET last_synced_at = $2, last_error = $3 WHERE id = $1")
            .bind(conn.id)
            .bind(last_synced_at)
            .bind(last_error)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    conn.id
}

async fn seed_feed(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    external_account_id: &str,
    account_id: Option<Uuid>,
    name: &str,
    kind: FeedAccountKind,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let fa = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id,
            external_account_id,
            account_id,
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

async fn set_feed_balance(
    app: &TestApp,
    company: Uuid,
    feed_account_id: Uuid,
    balance_cents: Option<i64>,
    balance_as_of: Option<DateTime<Utc>>,
    balance_error: Option<&str>,
) {
    let mut tx = app.store.begin(company).await.unwrap();
    sqlx::query(
        "UPDATE feed_accounts
         SET balance_cents = $2, balance_as_of = $3, balance_error = $4
         WHERE id = $1",
    )
    .bind(feed_account_id)
    .bind(balance_cents)
    .bind(balance_as_of)
    .bind(balance_error)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_txn(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    feed_account_id: Uuid,
    external_id: &str,
    posted_on: NaiveDate,
    description: &str,
    amount_cents: i64,
    raw_payload: Value,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id,
            feed_account_id,
            external_id,
            posted_on,
            description: Some(description),
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &raw_payload,
            memo: None,
            contact_id: None,
            batch_ref: None,
        },
        app.now(),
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

fn find_failure<'a>(report: &'a Value, check: &str) -> Option<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == check)
}

fn find_failures<'a>(report: &'a Value, check: &str) -> Vec<&'a Value> {
    report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["check"] == check)
        .collect()
}

// ── bank_balance_drift ────────────────────────────────────────────────────────

#[tokio::test]
async fn bank_balance_drift_checks_freshness_pending_offset_and_tolerance() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let now = ts(2026, 4, 15, 12);
    app.set_now(now);

    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Operating Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "4000", "name": "Revenue", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    // Book balance on bank = +$1,000.00 (debit).
    post_entry(&app, &owner, co, "2026-04-01", bank, rev, 100_000).await;

    let conn = seed_connection(
        &app,
        co,
        "Mercury",
        Provider::Mercury,
        ConnectionStatus::Active,
        Some(now),
        None,
    )
    .await;
    let feed = seed_feed(
        &app,
        co,
        conn,
        &format!("merc_{}", Uuid::now_v7()),
        Some(bank),
        "Operating Checking",
        FeedAccountKind::Bank,
    )
    .await;

    // Pending outflow of -$150.00 reduces expected bank balance to $850.00.
    seed_txn(
        &app,
        co,
        conn,
        feed,
        "pend-1",
        d(2026, 4, 14),
        "PENDING VENDOR",
        -15_000,
        json!({}),
    )
    .await;

    // Provider says $850.01 (within 1 cent tolerance) -> clean!
    set_feed_balance(&app, co, feed, Some(85_001), Some(now - Duration::hours(1)), None).await;
    let inv_ok = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv_ok, CHECK_BANK_BALANCE_DRIFT).is_none());
    let fh_ok = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    assert_eq!(fh_ok["balance_drift"], json!([]));

    // Provider says $800.00 -> drift = 80_000 - (100_000 - 15_000) = -5_000 (-$50.00).
    set_feed_balance(&app, co, feed, Some(80_000), Some(now - Duration::hours(2)), None).await;
    let inv_drift = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    let f = find_failure(&inv_drift, CHECK_BANK_BALANCE_DRIFT).expect("expected bank_balance_drift");
    assert_eq!(f["severity"], "warning");
    assert_eq!(f["summary"], "Operating Checking is off -$50.00 against the bank");
    assert_eq!(f["evidence"]["feeds"][0]["provider_balance_minor"], 80_000);
    assert_eq!(f["evidence"]["feeds"][0]["book_balance_minor"], 100_000);
    assert_eq!(f["evidence"]["feeds"][0]["pending_minor"], -15_000);
    assert_eq!(f["evidence"]["feeds"][0]["drift_minor"], -5_000);
    assert_eq!(f["evidence"]["feeds"][0]["amount_minor"], 5_000);

    let fh_drift = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    assert_eq!(fh_drift["balance_drift"].as_array().unwrap().len(), 1);
    assert_eq!(fh_drift["items"][0]["category"], "bank_balance_drift");
    assert_eq!(fh_drift["items"][0]["severity"], "warning");
    assert_eq!(fh_drift["items"][0]["amount_minor"], 5_000);

    // Balance older than 3 days -> skipped even though drift is huge.
    set_feed_balance(
        &app,
        co,
        feed,
        Some(10_000),
        Some(now - Duration::days(3) - Duration::minutes(1)),
        None,
    )
    .await;
    let inv_stale = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv_stale, CHECK_BANK_BALANCE_DRIFT).is_none());
}

// ── balance_check_unavailable (ported from balance_check_unavailable_spec.rb) ─

#[tokio::test]
async fn balance_check_unavailable_matches_rails_spec() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let now = ts(2026, 4, 15, 12);
    app.set_now(now);

    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Harbor Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let conn = seed_connection(
        &app,
        co,
        "Stripe",
        Provider::StripeFc,
        ConnectionStatus::Active,
        Some(now),
        None,
    )
    .await;

    // 1. Mapped feed with balances_permission_missing -> reported.
    let mapped = seed_feed(
        &app,
        co,
        conn,
        &format!("fca_mapped_{}", Uuid::now_v7()),
        Some(bank),
        "Harbor Checking",
        FeedAccountKind::Bank,
    )
    .await;
    set_feed_balance(&app, co, mapped, None, None, Some(BALANCES_PERMISSION_MISSING)).await;

    // 2. Unmapped feed with balances_permission_missing -> ignored.
    let unmapped = seed_feed(
        &app,
        co,
        conn,
        &format!("fca_unmapped_{}", Uuid::now_v7()),
        None,
        "Unmapped Checking",
        FeedAccountKind::Bank,
    )
    .await;
    set_feed_balance(&app, co, unmapped, None, None, Some(BALANCES_PERMISSION_MISSING)).await;

    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    let f = find_failure(&inv, CHECK_BALANCE_CHECK_UNAVAILABLE).expect("expected balance_check_unavailable");
    assert_eq!(f["severity"], "warning");
    assert!(
        f["summary"]
            .as_str()
            .unwrap()
            .contains("can't be checked against the bank balance")
    );
    assert!(
        f["fix_hint"]
            .as_str()
            .unwrap()
            .contains("grant the balances permission")
    );
    assert_eq!(f["evidence"]["feeds"].as_array().unwrap().len(), 1);
    assert_eq!(f["evidence"]["feeds"][0]["feed_account_id"], mapped.to_string());

    let fh = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    let items: Vec<&Value> = fh["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "balance_check_unavailable")
        .collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["resource_id"], mapped.to_string());
    assert_eq!(items[0]["severity"], "warning");
    assert!(
        items[0]["next_step"]
            .as_str()
            .unwrap()
            .contains("grant the balances permission")
    );

    // 3. Once the account reports a balance and clears balance_error -> says nothing.
    set_feed_balance(&app, co, mapped, Some(0), Some(now), None).await;
    let inv_after = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv_after, CHECK_BALANCE_CHECK_UNAVAILABLE).is_none());
    let fh_after = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    assert_eq!(fh_after["balance_check_unavailable"], json!([]));
}

// ── disconnected_feed ─────────────────────────────────────────────────────────

#[tokio::test]
async fn disconnected_feed_flags_error_critical_stalled_warning_and_ignores_disabled() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let now = ts(2026, 4, 20, 12);
    app.set_now(now);

    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let broken_conn = seed_connection(
        &app,
        co,
        "Stripe Main",
        Provider::StripeFc,
        ConnectionStatus::Error,
        Some(now - Duration::days(10)),
        Some("institution_disconnected"),
    )
    .await;
    let stalled_conn = seed_connection(
        &app,
        co,
        "Mercury Ops",
        Provider::Mercury,
        ConnectionStatus::Active,
        Some(now - Duration::days(6)),
        None,
    )
    .await;
    let _healthy = seed_connection(
        &app,
        co,
        "Ramp Cards",
        Provider::Ramp,
        ConnectionStatus::Active,
        Some(now - Duration::days(2)),
        None,
    )
    .await;
    let _disabled = seed_connection(
        &app,
        co,
        "Old Mercury",
        Provider::Mercury,
        ConnectionStatus::Disabled,
        Some(now - Duration::days(30)),
        None,
    )
    .await;
    let _csv = seed_connection(
        &app,
        co,
        "CSV Import",
        Provider::Csv,
        ConnectionStatus::Active,
        None,
        None,
    )
    .await;

    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], false, "error connection makes books not ok");
    let failures = find_failures(&inv, CHECK_DISCONNECTED_FEED);
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0]["severity"], "critical");
    assert_eq!(
        failures[0]["evidence"]["connections"][0]["connection_id"],
        broken_conn.to_string()
    );
    assert_eq!(failures[1]["severity"], "warning");
    assert_eq!(
        failures[1]["evidence"]["connections"][0]["connection_id"],
        stalled_conn.to_string()
    );
    assert_eq!(failures[1]["evidence"]["connections"][0]["age_days"], 6);

    let fh = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    assert_eq!(fh["summary"]["critical_count"], 1);
    assert_eq!(fh["summary"]["warning_count"], 1);
    assert_eq!(fh["summary"]["total_count"], 2);
    // Critical sorts ahead of warning.
    assert_eq!(fh["items"][0]["severity"], "critical");
    assert_eq!(fh["items"][0]["resource_id"], broken_conn.to_string());
    assert_eq!(fh["items"][1]["severity"], "warning");
    assert_eq!(fh["items"][1]["resource_id"], stalled_conn.to_string());
}

// ── funded_accounts_have_feeds, feeds_are_current, pending_rows_can_post ──────

#[tokio::test]
async fn funded_accounts_cadence_and_pre_ledger_pending_match_rails_specs() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let today = d(2026, 4, 20);
    app.set_now(ts(2026, 4, 20, 12));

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
    let cogs = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "5000", "name": "COGS", "account_type": "expense", "sub_type": "cogs" }),
    )
    .await;

    // 1. Funded bank account with no feed -> funded_accounts_have_feeds warns.
    post_entry(&app, &owner, co, "2026-03-10", cogs, bank, 2_500).await;
    let inv1 = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    let f = find_failure(&inv1, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS).expect("expected funded_accounts_have_feeds");
    assert_eq!(f["severity"], "warning");
    assert_eq!(f["evidence"]["accounts"][0]["account"], "1010 Checking");
    assert_eq!(f["evidence"]["accounts"][0]["balance_minor"], -2_500);

    // Attach a feed -> funded_accounts_have_feeds clears.
    let conn = seed_connection(
        &app,
        co,
        "Mercury",
        Provider::Mercury,
        ConnectionStatus::Active,
        Some(app.now()),
        None,
    )
    .await;
    let daily_feed = seed_feed(
        &app,
        co,
        conn,
        &format!("f_daily_{}", Uuid::now_v7()),
        Some(bank),
        "Daily Checking",
        FeedAccountKind::Bank,
    )
    .await;
    let monthly_feed = seed_feed(
        &app,
        co,
        conn,
        &format!("f_monthly_{}", Uuid::now_v7()),
        None,
        "Monthly Feed",
        FeedAccountKind::Bank,
    )
    .await;
    let tiny_feed = seed_feed(
        &app,
        co,
        conn,
        &format!("f_tiny_{}", Uuid::now_v7()),
        None,
        "Tiny Feed",
        FeedAccountKind::Bank,
    )
    .await;

    // 2. Cadence: daily silent 21d (flagged), monthly silent 35d (ok), tiny 2 rows 400d ago (ok).
    for i in 0..20i64 {
        seed_txn(
            &app,
            co,
            conn,
            daily_feed,
            &format!("d_{i}"),
            today - Duration::days(21 + i),
            "Daily row",
            -100,
            json!({}),
        )
        .await;
    }
    for i in 0..6i64 {
        let row_id = seed_txn(
            &app,
            co,
            conn,
            monthly_feed,
            &format!("m_{i}"),
            today - Duration::days(35 + i * 30),
            "Monthly row",
            -100,
            json!({}),
        )
        .await;
        // Ignore pre-2026 rows on monthly_feed so only our explicit pre-ledger test row triggers pending_rows_can_post.
        if today - Duration::days(35 + i * 30) < d(2026, 1, 1) {
            TestApp::ok(
                app.run(&owner, co, "bank_transaction.ignore", json!({ "id": row_id }))
                    .await,
            );
        }
    }
    for i in 0..2i64 {
        let row_id = seed_txn(
            &app,
            co,
            conn,
            tiny_feed,
            &format!("t_{i}"),
            today - Duration::days(400 + i),
            "Tiny row",
            -100,
            json!({}),
        )
        .await;
        TestApp::ok(
            app.run(&owner, co, "bank_transaction.ignore", json!({ "id": row_id }))
                .await,
        );
    }

    // 3. Pending row predating ledger_start_date (2025-06-01 < 2026-01-01).
    seed_txn(
        &app,
        co,
        conn,
        daily_feed,
        "pre-ledger-old",
        d(2025, 6, 1),
        "Old row",
        -900,
        json!({}),
    )
    .await;

    let inv2 = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv2, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS).is_none());

    let cadence = find_failure(&inv2, CHECK_FEEDS_ARE_CURRENT).expect("expected feeds_are_current");
    assert_eq!(cadence["severity"], "warning");
    let flagged_feeds = cadence["evidence"]["feeds"].as_array().unwrap();
    assert_eq!(flagged_feeds.len(), 1);
    assert_eq!(flagged_feeds[0]["feed_account_id"], daily_feed.to_string());
    assert_eq!(flagged_feeds[0]["typical_gap_days"], 1);
    assert!(flagged_feeds[0]["days_quiet"].as_i64().unwrap() >= 21);

    let pre_ledger = find_failure(&inv2, CHECK_PENDING_ROWS_CAN_POST).expect("expected pending_rows_can_post");
    assert_eq!(pre_ledger["severity"], "warning");
    assert_eq!(pre_ledger["evidence"]["count"], 1);
    assert_eq!(pre_ledger["evidence"]["earliest"], "2025-06-01");
    assert!(pre_ledger["fix_hint"].as_str().unwrap().contains("ignore_pre_ledger"));
}

// ── provider_agrees_with_the_row + acknowledge_provider + MCP verb ───────────

#[tokio::test]
async fn provider_disagreements_and_acknowledgements_match_rails_specs_and_mcp_dry_run() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    app.set_now(ts(2026, 8, 20, 12));

    let owner = app.person("Owner").await;
    let viewer = app.person("Viewer").await;
    let stranger = app.person("Stranger").await;
    let co = app.company(&owner).await;
    let co_other = app.company(&owner).await;
    app.grant(co, &viewer, Role::Viewer).await;
    app.open_books(&owner, co, "2026-01-01").await;
    app.open_books(&owner, co_other, "2026-01-01").await;

    let bank = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let exp = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "6100", "name": "Hosting", "account_type": "expense", "sub_type": "other_expense" }),
    )
    .await;

    let conn = seed_connection(
        &app,
        co,
        "Stripe",
        Provider::StripeFc,
        ConnectionStatus::Active,
        Some(app.now()),
        None,
    )
    .await;
    let feed = seed_feed(
        &app,
        co,
        conn,
        &format!("fca_ack_{}", Uuid::now_v7()),
        Some(bank),
        "Checking",
        FeedAccountKind::Bank,
    )
    .await;

    // Seed rows:
    // 1. voided categorized -> critical
    let voided_id = seed_txn(
        &app,
        co,
        conn,
        feed,
        "void-1",
        d(2026, 8, 5),
        "Acme Cloud Hosting",
        -18_500,
        json!({ "status": "void", "amount": -18_500 }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": voided_id, "account_id": exp }),
        )
        .await,
    );

    // 2. settled at different amount -> warning
    let drifted_id = seed_txn(
        &app,
        co,
        conn,
        feed,
        "drift-1",
        d(2026, 8, 6),
        "Hotel Stay",
        -12_500,
        json!({ "status": "posted", "amount": -12_100 }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": drifted_id, "account_id": exp }),
        )
        .await,
    );

    // 3. pending void, ignored void, agreeing posted, and plain (no provider status) -> ignored by check
    let _pending_void = seed_txn(
        &app,
        co,
        conn,
        feed,
        "pend-void",
        d(2026, 8, 7),
        "Pending Hold",
        -100,
        json!({ "status": "void", "amount": -100 }),
    )
    .await;
    let ignored_void = seed_txn(
        &app,
        co,
        conn,
        feed,
        "ign-void",
        d(2026, 8, 7),
        "Ignored Hold",
        -200,
        json!({ "status": "void", "amount": -200 }),
    )
    .await;
    TestApp::ok(
        app.run(&owner, co, "bank_transaction.ignore", json!({ "id": ignored_void }))
            .await,
    );
    let agreed_id = seed_txn(
        &app,
        co,
        conn,
        feed,
        "agreed-1",
        d(2026, 8, 8),
        "Normal Charge",
        -300,
        json!({ "status": "posted", "amount": -300 }),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": agreed_id, "account_id": exp }),
        )
        .await,
    );
    let plain_id = seed_txn(
        &app,
        co,
        conn,
        feed,
        "plain-1",
        d(2026, 8, 9),
        "No Provider Status",
        -400,
        json!({}),
    )
    .await;
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": plain_id, "account_id": exp }),
        )
        .await,
    );

    // Invariant check reports both critical (void) and warning (drifted).
    let inv = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv["ok"], false);
    let prov_failures = find_failures(&inv, CHECK_PROVIDER_AGREES_WITH_THE_ROW);
    assert_eq!(prov_failures.len(), 2);
    assert_eq!(prov_failures[0]["severity"], "critical");
    assert!(
        prov_failures[0]["summary"]
            .as_str()
            .unwrap()
            .contains("1 posted row(s) are authorization holds")
    );
    assert_eq!(prov_failures[0]["evidence"]["rows"][0]["amount_minor"], -18_500);
    assert_eq!(prov_failures[1]["severity"], "warning");
    assert_eq!(
        prov_failures[1]["evidence"]["rows"][0]["provider_amount_minor"],
        -12_100
    );

    // Permission & validation checks on `bank_transaction.acknowledge_provider`.
    assert_eq!(
        code(
            app.run(
                &viewer,
                co,
                "bank_transaction.acknowledge_provider",
                json!({ "id": voided_id, "note": "checked statement" }),
            )
            .await
        ),
        "forbidden"
    );
    assert_eq!(
        code(
            app.run(
                &stranger,
                co,
                "bank_transaction.acknowledge_provider",
                json!({ "id": voided_id, "note": "checked statement" }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co_other,
                "bank_transaction.acknowledge_provider",
                json!({ "id": voided_id, "note": "checked statement" }),
            )
            .await
        ),
        "not_found"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.acknowledge_provider",
                json!({ "id": voided_id, "note": "ok" }),
            )
            .await
        ),
        "note_required"
    );
    assert_eq!(
        code(
            app.run(
                &owner,
                co,
                "bank_transaction.acknowledge_provider",
                json!({ "id": plain_id, "note": "checked the statement" }),
            )
            .await
        ),
        "nothing_to_acknowledge"
    );

    // MCP `acknowledge_transactions`: listed in tools/list with dry_run default true.
    let (_agent, key) = app.agent(co, &owner, &[Permission::Read, Permission::Prepare]).await;
    let tools = mcp(&app, &key, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let ack_tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "acknowledge_transactions")
        .expect("acknowledge_transactions exposed over MCP");
    assert_eq!(ack_tool["inputSchema"]["properties"]["dry_run"]["default"], true);

    // MCP call WITHOUT dry_run defaults to dry-run preview (rolls back, invariant still critical).
    let dry = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "acknowledge_transactions",
                "arguments": {
                    "transaction_ids": [voided_id],
                    "note": "on the August card statement closing 8/14/26"
                }
            }
        }),
    )
    .await;
    assert_eq!(dry["result"]["structuredContent"]["preview"], true);
    assert_eq!(dry["result"]["structuredContent"]["acknowledged"], 1);
    let inv_still = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(find_failures(&inv_still, CHECK_PROVIDER_AGREES_WITH_THE_ROW).len(), 2);

    // MCP call with dry_run: false commits, records agent actor, keeps raw_payload untouched.
    let commit = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "acknowledge_transactions",
                "arguments": {
                    "transaction_ids": [voided_id],
                    "note": "on the August card statement closing 8/14/26",
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    assert_eq!(commit["result"]["structuredContent"]["acknowledged"], 1);
    assert_eq!(commit["result"]["structuredContent"]["results"][0]["ok"], true);
    assert!(
        commit["result"]["structuredContent"]["results"][0]["memo"]
            .as_str()
            .unwrap()
            .contains("Confirmed: on the August card statement closing 8/14/26")
    );

    // Inspect transaction via bank_transaction.get: raw_payload is untouched, acknowledgement stored separately.
    let detail = TestApp::ok(
        app.run(&owner, co, "bank_transaction.get", json!({ "id": voided_id }))
            .await,
    );
    assert_eq!(
        detail["transaction"]["raw_payload"],
        json!({ "status": "void", "amount": -18_500 })
    );
    assert!(detail["transaction"]["raw_payload"].get("visibooks").is_none());
    let acks = detail["provider_acknowledgements"].as_array().unwrap();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0]["provider_status"], "void");
    assert_eq!(acks[0]["provider_amount_cents"], -18_500);
    assert_eq!(acks[0]["actor_kind"], "agent");
    assert_eq!(acks[0]["note"], "on the August card statement closing 8/14/26");

    // Event feed.provider_status_acknowledged was emitted.
    let events = TestApp::ok(app.run(&owner, co, "event.list", empty()).await);
    assert_eq!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "feed.provider_status_acknowledged")
            .count(),
        1
    );

    // Append-only trigger refuses UPDATE and DELETE on provider_acknowledgements.
    {
        let ack_id = Uuid::parse_str(acks[0]["id"].as_str().unwrap()).unwrap();
        let mut tx = app.store.begin(co).await.unwrap();
        let upd_err = sqlx::query("UPDATE provider_acknowledgements SET note = 'tampered' WHERE id = $1")
            .bind(ack_id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(
            upd_err.to_string().contains("append-only"),
            "unexpected error: {upd_err}"
        );
        tx.rollback().await.unwrap();
    }

    // Critical failure is gone; only drifted warning remains.
    let inv_after_void_ack = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert_eq!(inv_after_void_ack["ok"], true);
    let rem = find_failures(&inv_after_void_ack, CHECK_PROVIDER_AGREES_WITH_THE_ROW);
    assert_eq!(rem.len(), 1);
    assert_eq!(rem[0]["severity"], "warning");

    // Acknowledge the drifted row directly via command -> invariant passes completely.
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.acknowledge_provider",
            json!({ "id": drifted_id, "note": "difference booked on adjustment JE" }),
        )
        .await,
    );
    let inv_clean = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    assert!(find_failure(&inv_clean, CHECK_PROVIDER_AGREES_WITH_THE_ROW).is_none());

    // If the provider later changes its word on voided_id (to posted at -20000), it surfaces again!
    {
        let mut tx = app.store.begin(co).await.unwrap();
        sqlx::query("UPDATE imported_transactions SET raw_payload = $2 WHERE id = $1")
            .bind(voided_id)
            .bind(json!({ "status": "posted", "amount": -20_000 }))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let inv_changed = TestApp::ok(app.run(&owner, co, "ledger.check_invariants", empty()).await);
    let changed =
        find_failure(&inv_changed, CHECK_PROVIDER_AGREES_WITH_THE_ROW).expect("re-surfaced after provider change");
    assert_eq!(changed["severity"], "warning");
    assert_eq!(changed["evidence"]["rows"][0]["id"], voided_id.to_string());
    assert_eq!(changed["evidence"]["rows"][0]["provider_amount_minor"], -20_000);

    // MCP batch reporting per-row errors for plain row + unknown UUID (0 acknowledged -> error carrying results).
    let missing_id = Uuid::now_v7();
    let bad_batch = mcp(
        &app,
        &key,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "acknowledge_transactions",
                "arguments": {
                    "transaction_ids": [plain_id, missing_id],
                    "note": "checked the statement",
                    "dry_run": false
                }
            }
        }),
    )
    .await;
    assert_eq!(bad_batch["result"]["isError"], true);
    let err_json: Value = serde_json::from_str(bad_batch["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err_json["acknowledged"], 0);
    let err_map: BTreeMap<String, String> = err_json["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["transaction_id"].as_str().unwrap().to_owned(),
                r["error"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        err_map.get(&plain_id.to_string()).map(String::as_str),
        Some("nothing_to_acknowledge")
    );
    assert_eq!(
        err_map.get(&missing_id.to_string()).map(String::as_str),
        Some("not_found")
    );

    // Confirm store still has 1 ack for voided_id.
    {
        let mut tx = app.store.begin(co).await.unwrap();
        let list = store_feed_health::list_acknowledgements_for_transaction(&mut tx, voided_id)
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
    }
}

// ── Stale feeds (`feed_account.stale` + `report.feed_health`) ────────────────
// Ported from spec/services/books/stale_feeds_spec.rb

#[tokio::test]
async fn stale_feeds_matches_rails_spec_and_remains_advisory_only() {
    let Some(app) = TestApp::new().await else {
        return;
    };
    let today = d(2026, 10, 20);
    app.set_now(ts(2026, 10, 20, 12));

    let owner = app.person("Owner").await;
    let co = app.company(&owner).await;
    app.open_books(&owner, co, "2026-01-01").await;

    let harbor_acct = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1010", "name": "Harbor Checking", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let fastpay_acct = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1020", "name": "Fastpay", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let inactive_acct = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "1030", "name": "Dormant Wallet", "account_type": "asset", "sub_type": "bank" }),
    )
    .await;
    let rev = create_account(
        &app,
        &owner,
        co,
        json!({ "number": "4000", "name": "Sales", "account_type": "revenue", "sub_type": "income" }),
    )
    .await;

    let stripe_conn = seed_connection(
        &app,
        co,
        "Stripe",
        Provider::StripeFc,
        ConnectionStatus::Active,
        Some(app.now()),
        None,
    )
    .await;
    let csv_conn = seed_connection(
        &app,
        co,
        "CSV Import",
        Provider::Csv,
        ConnectionStatus::Active,
        None,
        None,
    )
    .await;

    let harbor = seed_feed(
        &app,
        co,
        stripe_conn,
        &format!("fca_harbor_{}", Uuid::now_v7()),
        Some(harbor_acct),
        "Harbor Checking",
        FeedAccountKind::Bank,
    )
    .await;
    let fastpay = seed_feed(
        &app,
        co,
        csv_conn,
        &format!("csv_{fastpay_acct}"),
        Some(fastpay_acct),
        "Fastpay",
        FeedAccountKind::Bank,
    )
    .await;
    let dormant = seed_feed(
        &app,
        co,
        csv_conn,
        &format!("csv_{inactive_acct}"),
        Some(inactive_acct),
        "Dormant Wallet",
        FeedAccountKind::Bank,
    )
    .await;
    TestApp::ok(
        app.run(&owner, co, "account.deactivate", json!({ "id": inactive_acct }))
            .await,
    );

    // Anchor rows (ignored) + dormant row
    let f_anchor = seed_txn(
        &app,
        co,
        csv_conn,
        fastpay,
        "f1",
        today - Duration::days(50),
        "Customer Payout",
        120_000,
        json!({}),
    )
    .await;
    let h_anchor = seed_txn(
        &app,
        co,
        stripe_conn,
        harbor,
        "h1",
        today - Duration::days(1),
        "UTILITY WEB PAY",
        -25_000,
        json!({}),
    )
    .await;
    let d_anchor = seed_txn(
        &app,
        co,
        csv_conn,
        dormant,
        "d1",
        today - Duration::days(90),
        "Old Wallet",
        1_000,
        json!({}),
    )
    .await;
    for id in [f_anchor, h_anchor, d_anchor] {
        TestApp::ok(
            app.run(&owner, co, "bank_transaction.ignore", json!({ "id": id }))
                .await,
        );
    }

    // Pending rows on Harbor Checking: 2 naming Fastpay, 1 unrelated.
    let cashout1 = seed_txn(
        &app,
        co,
        stripe_conn,
        harbor,
        "c1",
        today - Duration::days(20),
        "FASTPAY  |  CASHOUT",
        40_000,
        json!({}),
    )
    .await;
    let cashout2 = seed_txn(
        &app,
        co,
        stripe_conn,
        harbor,
        "c2",
        today - Duration::days(45),
        "FASTPAY  |  CASHOUT",
        15_000,
        json!({}),
    )
    .await;
    let _other = seed_txn(
        &app,
        co,
        stripe_conn,
        harbor,
        "o1",
        today - Duration::days(15),
        "NORTHSTAR CREDIT CRD | EPAY",
        -30_000,
        json!({}),
    )
    .await;

    // 1. Finds Fastpay (not inactive Dormant Wallet) and the 2 waiting cashout rows.
    let res = TestApp::ok(app.run(&owner, co, "feed_account.stale", empty()).await);
    assert_eq!(res["company_active"], true);
    let stale = res["stale_feeds"].as_array().unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0]["feed_account_id"], fastpay.to_string());
    assert_eq!(stale[0]["name"], "Fastpay");
    assert_eq!(stale[0]["last_on"], (today - Duration::days(50)).to_string());
    assert_eq!(stale[0]["days_stale"], 50);
    assert_eq!(stale[0]["connection_broken"], false);
    assert_eq!(stale[0]["waiting_is_suggestion"], true);
    let mut waiting: Vec<String> = stale[0]["waiting_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    waiting.sort();
    let mut expected = vec![cashout1.to_string(), cashout2.to_string()];
    expected.sort();
    assert_eq!(waiting, expected);

    // Also surfaced in `report.feed_health` with severity warning.
    let fh = TestApp::ok(app.run(&owner, co, "report.feed_health", empty()).await);
    assert_eq!(fh["stale_feeds"].as_array().unwrap().len(), 1);
    assert_eq!(fh["items"][0]["category"], "stale_feed");
    assert_eq!(fh["items"][0]["severity"], "warning");
    assert_eq!(fh["items"][0]["count"], 2);
    assert_eq!(fh["items"][0]["age_days"], 50);

    // 2. Says nothing while the company itself is quiet (60 days later).
    let quiet = TestApp::ok(
        app.run(
            &owner,
            co,
            "feed_account.stale",
            json!({ "as_of": (today + Duration::days(60)).to_string() }),
        )
        .await,
    );
    assert_eq!(quiet["company_active"], false);
    assert_eq!(quiet["stale_feeds"], json!([]));

    // 3. Issue #46 "Don't carry over": waiting hint is advisory only, never a hard hold —
    // categorizing a waiting row still succeeds without error.
    TestApp::ok(
        app.run(
            &owner,
            co,
            "bank_transaction.categorize",
            json!({ "id": cashout1, "account_id": rev }),
        )
        .await,
    );
}
