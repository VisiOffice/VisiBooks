//! Integration tests for importing Rails `books_transaction_matches` (transfer
//! type) via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::transfer::{MatchStatus, MatchType};
use visibooks_import_rails::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use visibooks_import_rails::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use visibooks_import_rails::importers::transaction_matches::RAILS_TABLE_TRANSACTION_MATCHES;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, transfers};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(40_000);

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
            let name = format!("vbimpmatch_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            closed_at timestamp,
            closed_by_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            period_id bigint NOT NULL,
            entry_date date NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            entry_type integer NOT NULL DEFAULT 0,
            source integer NOT NULL DEFAULT 0,
            kind varchar NOT NULL DEFAULT 'normal',
            contact_id bigint,
            created_by_user_id bigint,
            posted_at timestamp,
            reversal_of_id bigint,
            reversed_by_id bigint,
            adjusts_entry_id bigint,
            adjustment_reason text,
            csv_upload_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_lines (
            id bigint PRIMARY KEY,
            journal_entry_id bigint NOT NULL,
            account_id bigint NOT NULL,
            debit_amount_minor bigint NOT NULL DEFAULT 0,
            credit_amount_minor bigint NOT NULL DEFAULT 0,
            memo text,
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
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
        "CREATE TABLE IF NOT EXISTS rails.books_transaction_matches (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            left_transaction_id bigint NOT NULL,
            right_transaction_id bigint NOT NULL,
            match_type integer NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 0,
            matched_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_transfer_matches_resolves_journal_entry_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let ts = fixed_now().naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let checking_acct_id = next_id();
    let savings_acct_id = next_id();
    let period_id = next_id();
    let je_id = next_id();
    let conn_id = next_id();
    let feed_a_id = next_id();
    let feed_b_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'Transfer Co', $2, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("transfer-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Pat Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("pat-{user_id}@example.test"))
    .bind(format!("pat-{user_id}"))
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

    for (id, num, name) in [
        (checking_acct_id, "1010", "Checking"),
        (savings_acct_id, "1020", "Savings"),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, 0, 'bank', 0, true, $5, $5)",
        )
        .bind(id)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'January 2026', '2026-01-01', '2026-01-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Posted transfer journal entry for the confirmed match.
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-01-10', 'Transfer: Checking → Savings', 1, 0, 1, 'normal', $4, $4, $4)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 50000, 0, 1, $4, $4), ($5, $2, $6, 0, 50000, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(je_id)
    .bind(savings_acct_id)
    .bind(ts)
    .bind(next_id())
    .bind(checking_acct_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, name, provider, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'CSV', 2, 0, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    for (fid, acct_id, ext, name) in [
        (feed_a_id, checking_acct_id, "fa_chk", "Checking Feed"),
        (feed_b_id, savings_acct_id, "fa_sav", "Savings Feed"),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_feed_accounts (id, connection_id, account_id, external_account_id, name, kind, currency, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 0, 'USD', $6, $6)",
        )
        .bind(fid)
        .bind(conn_id)
        .bind(acct_id)
        .bind(ext)
        .bind(name)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // 6 imported transactions: 2 confirmed (matched to je_id), 2 suggested (pending), 2 rejected (pending).
    let t_conf_l = next_id();
    let t_conf_r = next_id();
    let t_sug_l = next_id();
    let t_sug_r = next_id();
    let t_rej_l = next_id();
    let t_rej_r = next_id();

    for (tid, fid, ext, amt, status, je_opt) in [
        (t_conf_l, feed_a_id, "c_l", -50_000i64, 2i32, Some(je_id)),
        (t_conf_r, feed_b_id, "c_r", 50_000i64, 2i32, Some(je_id)),
        (t_sug_l, feed_a_id, "s_l", -10_000i64, 0i32, None),
        (t_sug_r, feed_b_id, "s_r", 10_000i64, 0i32, None),
        (t_rej_l, feed_a_id, "r_l", -7_500i64, 0i32, None),
        (t_rej_r, feed_b_id, "r_r", 7_500i64, 0i32, None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_imported_transactions
             (id, owner_type, owner_id, connection_id, feed_account_id, external_id, posted_on, description, amount_minor, currency, journal_entry_id, status, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, '2026-01-10', 'Transfer', $6, 'USD', $7, $8, $9, $9)",
        )
        .bind(tid)
        .bind(team_id)
        .bind(conn_id)
        .bind(fid)
        .bind(ext)
        .bind(amt)
        .bind(je_opt)
        .bind(status)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Valid matches: confirmed, suggested, rejected.
    let m_conf = next_id();
    let m_sug = next_id();
    let m_rej = next_id();
    // Dirty rows: missing txn, unknown match_type, unknown status, overlapping active match.
    let m_bad_missing = next_id();
    let m_bad_type = next_id();
    let m_bad_status = next_id();
    let m_bad_overlap = next_id();

    for (mid, l, r, mtype, st, matched_at) in [
        (m_conf, t_conf_l, t_conf_r, 0i32, 1i32, Some(ts)),
        (m_sug, t_sug_l, t_sug_r, 0i32, 0i32, None),
        (m_rej, t_rej_l, t_rej_r, 0i32, 2i32, None),
        (m_bad_missing, t_rej_l, 999_999_999i64, 0i32, 0i32, None),
        (m_bad_type, t_rej_l, t_rej_r, 99i32, 0i32, None),
        (m_bad_status, t_rej_l, t_rej_r, 0i32, 99i32, None),
        // Overlaps active suggested match `t_sug_l` with `t_rej_r` — must be flagged & skipped!
        (m_bad_overlap, t_sug_l, t_rej_r, 0i32, 0i32, None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_transaction_matches
             (id, owner_type, owner_id, left_transaction_id, right_transaction_id, match_type, status, matched_at, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(mid)
        .bind(team_id)
        .bind(l)
        .bind(r)
        .bind(mtype)
        .bind(st)
        .bind(matched_at)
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

    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import run 1");

    let company_id = report.company_id;
    let table_rep = report
        .table(RAILS_TABLE_TRANSACTION_MATCHES)
        .expect("transaction_matches outcome");

    assert_eq!(table_rep.imported, 3, "table_rep={table_rep:?}");
    assert_eq!(table_rep.skipped, 4, "table_rep={table_rep:?}");

    let match_flags: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_TRANSACTION_MATCHES)
        .map(|f| f.code.as_str())
        .collect();
    assert_eq!(match_flags.len(), 4, "match_flags={match_flags:?}");
    assert!(
        match_flags.contains(&"imported_transaction_not_imported"),
        "{match_flags:?}"
    );
    assert!(match_flags.contains(&"unknown_match_type"), "{match_flags:?}");
    assert!(match_flags.contains(&"unknown_status"), "{match_flags:?}");
    assert!(match_flags.contains(&"transaction_already_matched"), "{match_flags:?}");

    // Verify stored rows in VisiBooks.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let je_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, je_id)
        .await
        .unwrap()
        .unwrap();
    let conf_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_TRANSACTION_MATCHES, m_conf)
        .await
        .unwrap()
        .unwrap();
    let sug_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_TRANSACTION_MATCHES, m_sug)
        .await
        .unwrap()
        .unwrap();
    let rej_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_TRANSACTION_MATCHES, m_rej)
        .await
        .unwrap()
        .unwrap();
    let conf_l_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, t_conf_l)
        .await
        .unwrap()
        .unwrap();
    let conf_r_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, t_conf_r)
        .await
        .unwrap()
        .unwrap();

    let conf = transfers::get(&mut tx, conf_uuid).await.unwrap().unwrap();
    assert_eq!(conf.match_type, MatchType::Transfer);
    assert_eq!(conf.status, MatchStatus::Confirmed);
    assert_eq!(conf.journal_entry_id, Some(je_uuid));
    assert_eq!(conf.matched_at, Some(fixed_now()));
    assert!(conf.left_transaction.id < conf.right_transaction.id);
    let expected_pair = if conf_l_uuid < conf_r_uuid {
        (conf_l_uuid, conf_r_uuid)
    } else {
        (conf_r_uuid, conf_l_uuid)
    };
    assert_eq!((conf.left_transaction.id, conf.right_transaction.id), expected_pair);

    let sug = transfers::get(&mut tx, sug_uuid).await.unwrap().unwrap();
    assert_eq!(sug.status, MatchStatus::Suggested);
    assert_eq!(sug.journal_entry_id, None);
    assert_eq!(sug.matched_at, None);

    let rej = transfers::get(&mut tx, rej_uuid).await.unwrap().unwrap();
    assert_eq!(rej.status, MatchStatus::Rejected);
    assert_eq!(rej.journal_entry_id, None);
    tx.rollback().await.unwrap();

    // Re-running import is completely idempotent (0 imported, 0 updated, all 7 skipped/unchanged).
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import run 2");
    let table_rep2 = report2
        .table(RAILS_TABLE_TRANSACTION_MATCHES)
        .expect("transaction_matches outcome 2");
    assert_eq!(table_rep2.imported, 0);
    assert_eq!(table_rep2.updated, 0);
    assert_eq!(table_rep2.skipped, 7);
}
