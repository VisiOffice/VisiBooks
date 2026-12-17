//! Integration tests for importing Rails `books_feed_overlap_decisions` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::feed_overlap::OverlapDecisionKind;
use visibooks_import_rails::importers::feed_overlap_decisions::RAILS_TABLE_FEED_OVERLAP_DECISIONS;
use visibooks_import_rails::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, feed_overlaps, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
}

struct TestDb {
    url: String,
    store: Store,
    pool: PgPool,
}

#[allow(clippy::await_holding_lock)]
async fn setup_db() -> Option<TestDb> {
    let base = match std::env::var("TEST_DATABASE_URL") {
        Ok(v) => v,
        Err(_) => {
            println!("skipping: TEST_DATABASE_URL is not set");
            return None;
        }
    };

    let url = DB_URL
        .get_or_init(|| {
            let name = format!("vbimpovlp_{}_{}", std::process::id(), Utc::now().timestamp_millis());
            let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
            Some(format!("{prefix}/{name}"))
        })
        .clone()?;

    {
        let mut init = INITIALIZED.lock().unwrap_or_else(|e| e.into_inner());
        if !*init {
            let name = url.rsplit_once('/').unwrap().1;
            let admin = PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .expect("create test database");
            admin.close().await;

            let store = Store::connect(&url).await.expect("migrate target database");
            create_fake_rails_schema(store.pool()).await;
            *init = true;
        }
    }

    let store = Store::connect(&url).await.expect("connect test database");
    let pool = PgPool::connect(&url).await.expect("connect rails pool");
    Some(TestDb { url, store, pool })
}

async fn create_fake_rails_schema(pool: &PgPool) {
    let ddl = [
        "CREATE SCHEMA IF NOT EXISTS rails",
        "CREATE TABLE IF NOT EXISTS rails.teams (
            id bigint PRIMARY KEY,
            name varchar NOT NULL,
            slug varchar NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            fiscal_year_start_month integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.users (
            id bigint PRIMARY KEY,
            email varchar NOT NULL,
            name varchar,
            slug varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.memberships (
            id bigint PRIMARY KEY,
            team_id bigint NOT NULL,
            user_id bigint NOT NULL,
            role integer NOT NULL DEFAULT 0,
            books_role integer,
            books_scopes varchar[],
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_accounts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            number varchar NOT NULL,
            name varchar NOT NULL,
            account_type integer NOT NULL,
            sub_type varchar,
            normal_balance integer NOT NULL,
            active boolean NOT NULL DEFAULT true,
            cash_flow_category varchar,
            is_1099_reportable boolean NOT NULL DEFAULT false,
            parent_id bigint,
            counterparty_entity_id bigint,
            faces_owner boolean NOT NULL DEFAULT false,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_connections (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            provider integer NOT NULL,
            status integer NOT NULL DEFAULT 0,
            external_ref varchar,
            last_synced_at timestamp,
            last_error text,
            features jsonb DEFAULT '{}'::jsonb,
            credentials text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_feed_accounts (
            id bigint PRIMARY KEY,
            connection_id bigint NOT NULL,
            account_id bigint,
            external_account_id varchar NOT NULL,
            name varchar,
            kind integer NOT NULL DEFAULT 0,
            mask varchar,
            currency varchar NOT NULL DEFAULT 'USD',
            balance_minor bigint,
            balance_as_of timestamp,
            balance_error text,
            reconnected_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_imported_transactions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            connection_id bigint,
            feed_account_id bigint,
            external_id varchar NOT NULL,
            posted_on date NOT NULL,
            description text,
            amount_minor bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            raw_payload jsonb DEFAULT '{}'::jsonb,
            memo varchar,
            contact_id bigint,
            journal_entry_id bigint,
            batch_ref varchar,
            status integer NOT NULL DEFAULT 0,
            resolution_type varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_feed_overlap_decisions (
            id bigint PRIMARY KEY,
            incoming_transaction_id bigint NOT NULL,
            original_transaction_id bigint,
            actor_id bigint,
            decision varchar NOT NULL,
            snapshot_digest varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_feed_overlap_decisions_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let ts = fixed_now().naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let acct_id = next_id();
    let csv_conn_id = next_id();
    let live_conn_id = next_id();
    let csv_feed_id = next_id();
    let live_feed_id = next_id();

    let orig_1 = next_id();
    let live_exclude = next_id();
    let live_keep = next_id();
    let live_null_orig = next_id();
    let live_bad_decision = next_id();
    let live_bad_digest = next_id();
    let live_dup_orig = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'Overlap Import Co', $2, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("overlap-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Morgan Reviewer', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("morgan-{user_id}@example.test"))
    .bind(format!("morgan-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at) VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1010', 'Checking', 0, 'cash', 0, true, $3, $3)",
    )
    .bind(acct_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // provider 3 = csv, 4 = mercury
    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, name, provider, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'CSV Imports', 3, 0, $3, $3),
                ($4, 'Team', $2, 'Live Bank', 4, 0, $3, $3)",
    )
    .bind(csv_conn_id)
    .bind(team_id)
    .bind(ts)
    .bind(live_conn_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts (id, connection_id, account_id, external_account_id, name, kind, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'CSV Checking', 0, $5, $5),
                ($6, $7, $3, $8, 'Live Checking', 0, $5, $5)",
    )
    .bind(csv_feed_id)
    .bind(csv_conn_id)
    .bind(acct_id)
    .bind(format!("csv-acct-{csv_feed_id}"))
    .bind(ts)
    .bind(live_feed_id)
    .bind(live_conn_id)
    .bind(format!("live-acct-{live_feed_id}"))
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed transactions: 1 CSV original + 6 live rows.
    for (id, conn, feed, ext, status, res_type) in [
        (orig_1, csv_conn_id, csv_feed_id, "csv-1", 0, None),
        (
            live_exclude,
            live_conn_id,
            live_feed_id,
            "live-excl",
            3,
            Some("feed_overlap_duplicate"),
        ),
        (live_keep, live_conn_id, live_feed_id, "live-keep", 0, None),
        (
            live_null_orig,
            live_conn_id,
            live_feed_id,
            "live-null-orig",
            3,
            Some("feed_overlap_duplicate"),
        ),
        (live_bad_decision, live_conn_id, live_feed_id, "live-bad-dec", 0, None),
        (live_bad_digest, live_conn_id, live_feed_id, "live-bad-dig", 0, None),
        (live_dup_orig, live_conn_id, live_feed_id, "live-dup-orig", 0, None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_imported_transactions (
                 id, owner_type, owner_id, connection_id, feed_account_id, external_id,
                 posted_on, description, amount_minor, currency, status, resolution_type, created_at, updated_at
             )
             VALUES ($1, 'Team', $2, $3, $4, $5, '2026-02-10', 'Coffee Shop', -1500, 'USD', $6, $7, $8, $8)",
        )
        .bind(id)
        .bind(team_id)
        .bind(conn)
        .bind(feed)
        .bind(ext)
        .bind(status)
        .bind(res_type)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let d1 = "a".repeat(64);
    let d2 = "b".repeat(64);
    let d3 = "c".repeat(64);
    let d4 = "d".repeat(64);

    let dec_exclude_id = next_id();
    let dec_keep_id = next_id();
    let dec_null_orig_id = next_id();
    let dec_bad_decision_id = next_id();
    let dec_bad_digest_id = next_id();
    let dec_dup_orig_id = next_id();

    for (id, inc, orig, actor, decision, digest) in [
        (
            dec_exclude_id,
            live_exclude,
            Some(orig_1),
            Some(user_id),
            "exclude",
            d1.as_str(),
        ),
        (dec_keep_id, live_keep, None, Some(user_id), "keep", d2.as_str()),
        // Exclude whose original was deleted in Rails (NULL original) + deleted actor (NULL actor).
        (dec_null_orig_id, live_null_orig, None, None, "exclude", d3.as_str()),
        // Invalid decision -> flagged & skipped.
        (
            dec_bad_decision_id,
            live_bad_decision,
            None,
            Some(user_id),
            "bogus",
            d4.as_str(),
        ),
        // Invalid digest -> flagged & skipped.
        (
            dec_bad_digest_id,
            live_bad_digest,
            None,
            Some(user_id),
            "keep",
            "not-a-sha256",
        ),
        // Conflicting second exclusion claiming orig_1 -> flagged & skipped.
        (
            dec_dup_orig_id,
            live_dup_orig,
            Some(orig_1),
            Some(user_id),
            "exclude",
            d4.as_str(),
        ),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_feed_overlap_decisions (
                 id, incoming_transaction_id, original_transaction_id, actor_id,
                 decision, snapshot_digest, created_at, updated_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(id)
        .bind(inc)
        .bind(orig)
        .bind(actor)
        .bind(decision)
        .bind(digest)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        issuer: DEFAULT_ISSUER.to_owned(),
        rails_schema: Some("rails".to_owned()),
        dry_run: false,
        now: fixed_now(),
    };

    let report1 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("first import");
    let company_id = report1.company_id;

    let tbl1 = report1
        .table(RAILS_TABLE_FEED_OVERLAP_DECISIONS)
        .expect("feed_overlap_decisions outcome");
    assert_eq!(tbl1.imported, 3, "tbl1={tbl1:?}");
    assert_eq!(tbl1.skipped, 3, "tbl1={tbl1:?}");
    let flag_codes: Vec<&str> = report1
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_FEED_OVERLAP_DECISIONS)
        .map(|f| f.code.as_str())
        .collect();
    assert!(flag_codes.contains(&"unknown_decision"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"invalid_snapshot_digest"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"duplicate_original_exclusion"), "{flag_codes:?}");

    // Verify imported decisions in VisiBooks store.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let orig_1_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, orig_1)
        .await
        .unwrap()
        .unwrap();
    let live_exclude_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, live_exclude)
        .await
        .unwrap()
        .unwrap();
    let live_keep_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, live_keep)
        .await
        .unwrap()
        .unwrap();
    let live_null_orig_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, live_null_orig)
        .await
        .unwrap()
        .unwrap();
    let user_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_USERS, user_id)
        .await
        .unwrap()
        .unwrap();

    let got_excl = feed_overlaps::find_decision_for_incoming(&mut tx, live_exclude_uuid)
        .await
        .unwrap()
        .expect("exclude decision");
    assert_eq!(got_excl.decision, OverlapDecisionKind::Exclude);
    assert_eq!(got_excl.original_transaction_id, Some(orig_1_uuid));
    assert_eq!(got_excl.actor_id, Some(user_uuid));
    assert_eq!(got_excl.snapshot_digest, d1);

    let got_keep = feed_overlaps::find_decision_for_incoming(&mut tx, live_keep_uuid)
        .await
        .unwrap()
        .expect("keep decision");
    assert_eq!(got_keep.decision, OverlapDecisionKind::Keep);
    assert_eq!(got_keep.original_transaction_id, None);
    assert_eq!(got_keep.actor_id, Some(user_uuid));
    assert_eq!(got_keep.snapshot_digest, d2);

    let got_null = feed_overlaps::find_decision_for_incoming(&mut tx, live_null_orig_uuid)
        .await
        .unwrap()
        .expect("null-orig exclude decision");
    assert_eq!(got_null.decision, OverlapDecisionKind::Exclude);
    assert_eq!(got_null.original_transaction_id, None);
    assert_eq!(got_null.actor_id, None);
    assert_eq!(got_null.snapshot_digest, d3);
    tx.rollback().await.unwrap();

    // Idempotent second run.
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("second import");
    let tbl2 = report2
        .table(RAILS_TABLE_FEED_OVERLAP_DECISIONS)
        .expect("feed_overlap_decisions outcome");
    assert_eq!(tbl2.imported, 0);
    assert_eq!(tbl2.updated, 0);
    assert_eq!(tbl2.skipped, 6);
}
