//! Integration tests for issue #107: 30-day receipt backup coverage,
//! `missing_receipt_backup` exceptions, per-company exclusion pattern settings,
//! inbox stats wiring, dismissals, sightings, and health score impact.
//!
//! Ports the Rails specs listed in issue #107 with completely invented test data:
//! - `spec/services/books/receipt_coverage_spec.rb`
//! - Missing-receipt cases in `spec/services/books/reports/exceptions_spec.rb`
//!   and `spec/services/books/reports/exception_severity_spec.rb`

mod common;

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use common::{TestApp, code, empty};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};
use visibooks_domain::receipt_coverage::{MAX_EXCLUSION_PATTERN_LEN, MAX_EXCLUSION_PATTERNS};
use visibooks_server::Actor;
use visibooks_store::bank_transactions::{self, NewImportedTransaction};
use visibooks_store::connections::{self, NewConnection, NewFeedAccount};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn ts(y: i32, m: u32, day: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()
}

fn minimal_png_bytes(salt: u8) -> Vec<u8> {
    // Valid PNG magic header + distinct payload byte so SHA-256 differs per upload.
    vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, salt, 0x01, 0x02, 0x03]
}

async fn seed_feed(
    app: &TestApp,
    company: Uuid,
    provider: Provider,
    status: ConnectionStatus,
    last_synced_at: Option<DateTime<Utc>>,
    last_error: Option<&str>,
) -> (Uuid, Uuid) {
    let mut tx = app.store.begin(company).await.unwrap();
    let ext_conn = format!("conn-{}", Uuid::new_v4());
    let conn = connections::create_connection(
        &mut tx,
        company,
        &NewConnection {
            name: "Operating Bank Feed",
            provider,
            status,
            external_ref: Some(&ext_conn),
            features: &BTreeMap::from([("feed".to_owned(), true)]),
        },
        app.now(),
    )
    .await
    .unwrap();
    if last_synced_at.is_some() || last_error.is_some() {
        sqlx::query(
            "UPDATE connections
             SET last_synced_at = $2, last_error = $3
             WHERE id = $1",
        )
        .bind(conn.id)
        .bind(last_synced_at)
        .bind(last_error)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    let ext_fa = format!("fa-{}", Uuid::new_v4());
    let fa = connections::create_feed_account(
        &mut tx,
        company,
        &NewFeedAccount {
            connection_id: conn.id,
            account_id: None,
            external_account_id: &ext_fa,
            name: "Business Checking 4012",
            mask: Some("4012"),
            kind: FeedAccountKind::Bank,
            currency: "USD",
        },
        app.now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (conn.id, fa.id)
}

#[allow(clippy::too_many_arguments)]
async fn seed_txn(
    app: &TestApp,
    company: Uuid,
    connection_id: Uuid,
    feed_account_id: Uuid,
    posted_on: NaiveDate,
    description: Option<&str>,
    memo: Option<&str>,
    amount_cents: i64,
) -> Uuid {
    let mut tx = app.store.begin(company).await.unwrap();
    let ext_id = format!("txn-{}", Uuid::new_v4());
    let outcome = bank_transactions::insert_imported(
        &mut tx,
        company,
        &NewImportedTransaction {
            connection_id,
            feed_account_id,
            external_id: &ext_id,
            posted_on,
            description,
            amount: Cents(amount_cents),
            currency: "USD",
            raw_payload: &json!({}),
            memo,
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

async fn attach_receipt_to_txn(app: &TestApp, actor: &Actor, company: Uuid, txn_id: Uuid, salt: u8) {
    let b64 = BASE64_STANDARD.encode(minimal_png_bytes(salt));
    let uploaded = TestApp::ok(
        app.run(
            actor,
            company,
            "receipt.upload",
            json!({
                "filename": format!("receipt-{salt}.png"),
                "content_type": "image/png",
                "content_base64": b64,
            }),
        )
        .await,
    );
    let receipt_id = uploaded["receipt_document"]["id"].as_str().unwrap();
    TestApp::ok(
        app.run(
            actor,
            company,
            "receipt.attach",
            json!({
                "id": receipt_id,
                "imported_transaction_id": txn_id,
            }),
        )
        .await,
    );
}

#[tokio::test]
async fn receipt_coverage_summary_and_inbox_stats() {
    let Some(app) = TestApp::new().await else { return };
    let today = d(2026, 7, 30);
    app.set_now(ts(2026, 7, 30, 14));
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    // Empty company starts at 100.0% coverage.
    let empty_list = TestApp::ok(app.run(&owner, company, "receipt.list", empty()).await);
    assert_eq!(
        empty_list["stats"]["coverage"],
        json!({
            "window_days": 30,
            "candidate_transaction_count": 0,
            "covered_transaction_count": 0,
            "missing_transaction_count": 0,
            "covered_spend_cents": 0,
            "missing_spend_cents": 0,
            "high_risk_missing_count": 0,
            "coverage_pct": 100.0,
        })
    );

    let (conn_id, feed_id) = seed_feed(
        &app,
        company,
        Provider::Csv,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 30, 10)),
        None,
    )
    .await;

    // 1. Covered candidate (attached via receipt.attach)
    let covered_txn = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(1),
        Some("NORTHWIND HARDWARE 4410"),
        None,
        -11_250,
    )
    .await;
    attach_receipt_to_txn(&app, &owner, company, covered_txn, 1).await;

    // 2. Missing high-risk candidate (3 days ago, $384.00)
    let missing_high_risk = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(3),
        Some("HARBOR LUMBER #208"),
        None,
        -38_400,
    )
    .await;

    // 3. Missing low-risk candidate (on exact window start: Jul 1 = today - 29 days, $50.00 < $75.00)
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        d(2026, 7, 1),
        Some("CASCADE OFFICE COFFEE"),
        None,
        -5_000,
    )
    .await;

    // Excluded transactions that must not affect counts or spend:
    // - Online payment
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(2),
        Some("Online Payment 90012345 To PACIFIC CARD SERVICES 07/28"),
        None,
        -42_000,
    )
    .await;
    // - Check number
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(1),
        Some("CHECK # 2048"),
        None,
        -20_000,
    )
    .await;
    // - ACH trace / loan line
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(1),
        Some("ORIG CO NAME:REGIONAL CREDIT LOAN ORIG ID:9100000123 CO ENTRY DESCR:PAYMENT SEC:CCD TRACE#:001122334455"),
        None,
        -18_000,
    )
    .await;
    // - Positive inflow
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(1),
        Some("CLIENT RETAINER DEPOSIT"),
        None,
        90_000,
    )
    .await;
    // - Blank description & memo
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(1),
        Some("   "),
        None,
        -25_000,
    )
    .await;
    // - Outside 30-day inclusive window (Jun 30 = today - 30 days)
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        d(2026, 6, 30),
        Some("OLDER SUPPLIER CO"),
        None,
        -60_000,
    )
    .await;
    // - Ignored transaction
    let ignored_txn = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(2),
        Some("DUPLICATE FEED ROW"),
        None,
        -30_000,
    )
    .await;
    TestApp::ok(
        app.run(&owner, company, "bank_transaction.ignore", json!({ "id": ignored_txn }))
            .await,
    );

    // 3 candidates: 1 covered ($112.50), 2 missing ($384.00 + $50.00 = $434.00), 1 high-risk missing, 33.3%
    let listed = TestApp::ok(app.run(&owner, company, "receipt.list", empty()).await);
    assert_eq!(
        listed["stats"]["coverage"],
        json!({
            "window_days": 30,
            "candidate_transaction_count": 3,
            "covered_transaction_count": 1,
            "missing_transaction_count": 2,
            "covered_spend_cents": 11_250,
            "missing_spend_cents": 43_400,
            "high_risk_missing_count": 1,
            "coverage_pct": 33.3,
        })
    );

    // Attaching a receipt to the high-risk transaction immediately updates coverage to 66.7% and 0 high-risk missing.
    attach_receipt_to_txn(&app, &owner, company, missing_high_risk, 2).await;
    let after_attach = TestApp::ok(app.run(&owner, company, "receipt.list", empty()).await);
    assert_eq!(
        after_attach["stats"]["coverage"],
        json!({
            "window_days": 30,
            "candidate_transaction_count": 3,
            "covered_transaction_count": 2,
            "missing_transaction_count": 1,
            "covered_spend_cents": 49_650,
            "missing_spend_cents": 5_000,
            "high_risk_missing_count": 0,
            "coverage_pct": 66.7,
        })
    );
}

#[tokio::test]
async fn missing_receipt_exceptions_severities_ranking_sightings_and_health_score() {
    let Some(app) = TestApp::new().await else { return };
    let today = d(2026, 7, 20);
    app.set_now(ts(2026, 7, 20, 12));
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    let (conn_id, feed_id) = seed_feed(
        &app,
        company,
        Provider::Csv,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 20, 10)),
        None,
    )
    .await;

    // 1. Info-severity missing receipt: $164.00, 10 days old (< $250 and < 14 days)
    let info_txn = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(10),
        Some("NORTHWIND DEPOT 102"),
        None,
        -16_400,
    )
    .await;

    // First verify an info-only documentation gap lowers health score by 1 (not 15 like a critical error).
    // (Note: pending_bank_txn also adds 1 info item for the feed account, so 2 info items -> score 98.)
    let snap_info = TestApp::ok(app.run(&owner, company, "health_snapshot.capture", empty()).await);
    assert_eq!(snap_info["snapshot"]["critical_count"], 0);
    assert_eq!(snap_info["snapshot"]["warning_count"], 0);
    assert_eq!(snap_info["snapshot"]["info_count"], 2); // 1 missing_receipt_backup + 1 pending_bank_txn
    assert_eq!(snap_info["snapshot"]["health_score"], 98);
    assert_eq!(snap_info["snapshot"]["category_counts"]["missing_receipt_backup"], 1);

    // 2. Large missing receipt: $950.00, 10 days old -> warning, NEVER critical
    let large_txn = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(10),
        Some("BIG TIMBER SUPPLY"),
        None,
        -95_000,
    )
    .await;

    // 3. Aged missing receipt: $120.00, 14 days old -> warning, NEVER critical
    let aged_txn = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(14),
        Some("METRO PEST SERVICES"),
        None,
        -12_000,
    )
    .await;

    // 4. Excluded payment line must not produce an exception
    seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(4),
        Some("Online Payment 55443322 To PACIFIC CARD SERVICES 07/16"),
        None,
        -48_500,
    )
    .await;

    // 5. Broken feed connection -> critical; must rank strictly above all missing receipts
    let _broken = seed_feed(
        &app,
        company,
        Provider::StripeBalance,
        ConnectionStatus::Error,
        Some(ts(2026, 7, 10, 12)),
        Some("provider sync error"),
    )
    .await;

    let report = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let items = report["items"].as_array().unwrap();

    let feed_pos = items
        .iter()
        .position(|i| i["category"] == "disconnected_feed")
        .expect("broken feed exception");
    let receipt_items: Vec<(usize, &Value)> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| i["category"] == "missing_receipt_backup")
        .collect();
    assert_eq!(receipt_items.len(), 3);

    for (pos, item) in &receipt_items {
        assert!(
            feed_pos < *pos,
            "broken feed (pos {feed_pos}) must rank above missing_receipt_backup (pos {pos})"
        );
        assert_ne!(item["severity"], "critical", "missing receipt must never be critical");
        assert_eq!(item["resource_type"], "imported_transaction");
        assert!(!item["why"].as_str().unwrap().is_empty());
        assert!(!item["next_step"].as_str().unwrap().is_empty());
        assert!(!item["suggested_actions"].as_array().unwrap().is_empty());
    }

    let find = |id: Uuid| -> &Value {
        receipt_items
            .iter()
            .find(|(_, i)| i["resource_id"] == id.to_string())
            .expect("expected missing_receipt_backup item")
            .1
    };

    let info_item = find(info_txn);
    assert_eq!(info_item["severity"], "info");
    assert_eq!(info_item["amount_cents"], 16_400);
    assert_eq!(info_item["age_days"], 10);
    assert_eq!(info_item["due_date"], "2026-07-10");
    assert_eq!(info_item["title"], "Receipt missing for NORTHWIND DEPOT 102");
    // Sighting was captured earlier on 2026-07-20 -> first_seen_at is populated
    assert!(info_item["first_seen_at"].is_string());
    assert_eq!(info_item["exception_age_days"], 0);

    let large_item = find(large_txn);
    assert_eq!(large_item["severity"], "warning");
    assert_eq!(large_item["amount_cents"], 95_000);

    let aged_item = find(aged_txn);
    assert_eq!(aged_item["severity"], "warning");
    assert_eq!(aged_item["age_days"], 14);
    assert_eq!(aged_item["amount_cents"], 12_000);

    // Advance 3 days and capture snapshot again: sighting age increases cleanly
    app.set_now(ts(2026, 7, 23, 12));
    let snap2 = TestApp::ok(app.run(&owner, company, "health_snapshot.capture", empty()).await);
    // 1 critical (broken feed = -15), 2 warning (large + aged receipts = -10), 2 info (info receipt + pending_bank_txn = -2)
    // Wait: on 2026-07-23, info_txn (posted 2026-07-10) is 13 days old (still < 14 -> still info)!
    assert_eq!(snap2["snapshot"]["critical_count"], 1);
    assert_eq!(snap2["snapshot"]["warning_count"], 2);
    assert_eq!(snap2["snapshot"]["info_count"], 2);
    assert_eq!(snap2["snapshot"]["health_score"], 73);

    let report_day3 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let info_day3 = report_day3["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["resource_id"] == info_txn.to_string())
        .unwrap();
    assert_eq!(info_day3["exception_age_days"], 3);
}

#[tokio::test]
async fn missing_receipt_dismissals_and_snoozes_work_like_other_categories() {
    let Some(app) = TestApp::new().await else { return };
    let today = d(2026, 7, 20);
    app.set_now(ts(2026, 7, 20, 12));
    let owner = app.person("Owner").await;
    let company = app.company(&owner).await;

    let (conn_id, feed_id) = seed_feed(
        &app,
        company,
        Provider::Csv,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 20, 10)),
        None,
    )
    .await;

    let txn_a = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(2),
        Some("SUMMIT HARDWARE"),
        None,
        -30_000,
    )
    .await;
    let txn_b = seed_txn(
        &app,
        company,
        conn_id,
        feed_id,
        today - Duration::days(3),
        Some("VALLEY FUEL CO"),
        None,
        -10_000,
    )
    .await;

    // Snooze txn_a through 2026-07-22
    TestApp::ok(
        app.run(
            &owner,
            company,
            "exception_dismissal.create",
            json!({
                "category": "missing_receipt_backup",
                "action": "snoozed",
                "resource_type": "imported_transaction",
                "resource_id": txn_a,
                "snooze_until": "2026-07-22",
            }),
        )
        .await,
    );

    let r1 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let ids1: Vec<&str> = r1["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "missing_receipt_backup")
        .map(|i| i["resource_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids1, vec![txn_b.to_string().as_str()]);

    // After snooze expires (2026-07-23), txn_a reappears
    app.set_now(ts(2026, 7, 23, 12));
    let r2 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let ids2: Vec<&str> = r2["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "missing_receipt_backup")
        .map(|i| i["resource_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids2.len(), 2);

    // Permanently dismissing txn_a works without a mandatory reason (documentation gap)
    TestApp::ok(
        app.run(
            &owner,
            company,
            "exception_dismissal.create",
            json!({
                "category": "missing_receipt_backup",
                "action": "dismissed",
                "resource_type": "imported_transaction",
                "resource_id": txn_a,
            }),
        )
        .await,
    );
    let r3 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let ids3: Vec<&str> = r3["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "missing_receipt_backup")
        .map(|i| i["resource_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids3, vec![txn_b.to_string().as_str()]);

    // Category-wide dismissal hides all remaining missing_receipt_backup items but keeps pending_bank_txn
    let cat_dismissal = TestApp::ok(
        app.run(
            &owner,
            company,
            "exception_dismissal.create",
            json!({
                "category": "missing_receipt_backup",
                "action": "dismissed",
            }),
        )
        .await,
    );
    let cat_id = cat_dismissal["dismissal"]["id"].as_str().unwrap();

    let r4 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let items4 = r4["items"].as_array().unwrap();
    assert!(items4.iter().all(|i| i["category"] != "missing_receipt_backup"));
    assert!(items4.iter().any(|i| i["category"] == "pending_bank_txn"));

    // Deleting the category-wide dismissal restores txn_b (while txn_a remains individually dismissed)
    TestApp::ok(
        app.run(&owner, company, "exception_dismissal.delete", json!({ "id": cat_id }))
            .await,
    );
    let r5 = TestApp::ok(app.run(&owner, company, "report.exceptions", empty()).await);
    let ids5: Vec<&str> = r5["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "missing_receipt_backup")
        .map(|i| i["resource_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids5, vec![txn_b.to_string().as_str()]);
}

#[tokio::test]
async fn per_company_exclusion_patterns_override_validation_and_isolation() {
    let Some(app) = TestApp::new().await else { return };
    let today = d(2026, 7, 20);
    app.set_now(ts(2026, 7, 20, 12));
    let owner = app.person("Owner").await;
    let company_a = app.company(&owner).await;
    let company_b = app.company(&owner).await;

    let (conn_a, feed_a) = seed_feed(
        &app,
        company_a,
        Provider::Csv,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 20, 10)),
        None,
    )
    .await;
    let (conn_b, feed_b) = seed_feed(
        &app,
        company_b,
        Provider::Csv,
        ConnectionStatus::Active,
        Some(ts(2026, 7, 20, 10)),
        None,
    )
    .await;

    // Seed identical rows in both companies: one custom software vendor + one check row.
    seed_txn(
        &app,
        company_a,
        conn_a,
        feed_a,
        today - Duration::days(2),
        Some("CLOUD LEDGER SUBSCRIPTION"),
        None,
        -15_000,
    )
    .await;
    seed_txn(
        &app,
        company_a,
        conn_a,
        feed_a,
        today - Duration::days(2),
        Some("CHECK # 4102"),
        None,
        -22_000,
    )
    .await;
    seed_txn(
        &app,
        company_b,
        conn_b,
        feed_b,
        today - Duration::days(2),
        Some("CLOUD LEDGER SUBSCRIPTION"),
        None,
        -15_000,
    )
    .await;
    seed_txn(
        &app,
        company_b,
        conn_b,
        feed_b,
        today - Duration::days(2),
        Some("CHECK # 4102"),
        None,
        -22_000,
    )
    .await;

    // Before override: built-in generic defaults exclude "CHECK # 4102" and keep "CLOUD LEDGER SUBSCRIPTION".
    let before_a = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(before_a["stats"]["coverage"]["candidate_transaction_count"], 1);
    assert_eq!(before_a["stats"]["coverage"]["missing_spend_cents"], 15_000);

    // Validation refuses invalid regexes, blank patterns, overlong patterns, too many patterns, and NFA bombs.
    let too_long = "a".repeat(MAX_EXCLUSION_PATTERN_LEN + 1);
    let too_many: Vec<String> = (0..=MAX_EXCLUSION_PATTERNS).map(|i| format!("pat{i}")).collect();
    for bad in [
        json!({ "receipt_coverage_exclusion_patterns": ["[unclosed"] }),
        json!({ "receipt_coverage_exclusion_patterns": [""] }),
        json!({ "receipt_coverage_exclusion_patterns": ["   "] }),
        json!({ "receipt_coverage_exclusion_patterns": [too_long] }),
        json!({ "receipt_coverage_exclusion_patterns": too_many }),
        json!({ "receipt_coverage_exclusion_patterns": ["a{1000}{1000}"] }),
    ] {
        assert_eq!(
            code(app.run(&owner, company_a, "settings.update", bad).await),
            "invalid_input"
        );
    }

    // Override company A to exclude "cloud ledger" case-insensitively (trims whitespace on save).
    let updated = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "receipt_coverage_exclusion_patterns": ["  \\bcloud ledger\\b  "] }),
        )
        .await,
    );
    assert_eq!(
        updated["settings"]["receipt_coverage_exclusion_patterns"],
        json!(["\\bcloud ledger\\b"])
    );

    // Company A now excludes "CLOUD LEDGER SUBSCRIPTION" and includes "CHECK # 4102" ($220.00).
    let after_a = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(after_a["stats"]["coverage"]["candidate_transaction_count"], 1);
    assert_eq!(after_a["stats"]["coverage"]["missing_spend_cents"], 22_000);
    let exc_a = TestApp::ok(app.run(&owner, company_a, "report.exceptions", empty()).await);
    let titles_a: Vec<&str> = exc_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["category"] == "missing_receipt_backup")
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles_a, vec!["Receipt missing for CHECK # 4102"]);

    // Company B is completely unaffected (still using built-in defaults).
    let after_b = TestApp::ok(app.run(&owner, company_b, "receipt.list", empty()).await);
    assert_eq!(after_b["stats"]["coverage"]["candidate_transaction_count"], 1);
    assert_eq!(after_b["stats"]["coverage"]["missing_spend_cents"], 15_000);

    // Empty override array disables all exclusions for Company A -> both rows become candidates ($370.00).
    TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "receipt_coverage_exclusion_patterns": [] }),
        )
        .await,
    );
    let none_excluded = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(none_excluded["stats"]["coverage"]["candidate_transaction_count"], 2);
    assert_eq!(none_excluded["stats"]["coverage"]["missing_spend_cents"], 37_000);

    // Passing null restores built-in generic defaults.
    let reset = TestApp::ok(
        app.run(
            &owner,
            company_a,
            "settings.update",
            json!({ "receipt_coverage_exclusion_patterns": null }),
        )
        .await,
    );
    assert!(reset["settings"]["receipt_coverage_exclusion_patterns"].is_null());
    let restored = TestApp::ok(app.run(&owner, company_a, "receipt.list", empty()).await);
    assert_eq!(restored["stats"]["coverage"]["candidate_transaction_count"], 1);
    assert_eq!(restored["stats"]["coverage"]["missing_spend_cents"], 15_000);
}
