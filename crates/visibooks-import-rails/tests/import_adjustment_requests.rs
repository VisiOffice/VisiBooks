//! Integration tests for importing Rails `books_adjustment_requests` and linked
//! adjustment metadata on `books_journal_entries` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::ledger::EntryType;
use visibooks_import_rails::importers::adjustment_requests::RAILS_TABLE_ADJUSTMENT_REQUESTS;
use visibooks_import_rails::importers::journal_entries::{
    RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::{Store, import, journal, periods};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(9000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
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
            let name = format!("vbimpadj_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            edit_revision bigint NOT NULL DEFAULT 0,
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
            position integer,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_adjustment_requests (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            key varchar(128) NOT NULL,
            request_digest varchar NOT NULL,
            journal_entry_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
}

async fn seed_team_and_user(pool: &PgPool) -> (i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Company {team_id}"))
    .bind(format!("co-{team_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Alice', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("u-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    (team_id, user_id)
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

async fn bootstrap_company_with_period_and_accounts(db: &TestDb, team_id: i64) -> (Uuid, i64, i64, i64) {
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = first.company_id;

    let rails_period_id = next_id();
    let rails_cash_id = next_id();
    let rails_rev_id = next_id();

    let mut tx = db.store.begin(company_id).await.unwrap();
    let period = periods::create(
        &mut tx,
        company_id,
        "January 2026",
        d(2026, 1, 1),
        d(2026, 1, 31),
        fixed_now(),
    )
    .await
    .unwrap();
    let cash = accounts::create(
        &mut tx,
        company_id,
        NewAccount {
            number: "1000",
            name: "Cash",
            account_type: AccountType::Asset,
            sub_type: None,
            normal_balance: NormalBalance::Debit,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_company_id: None,
            faces_owner: false,
        },
        fixed_now(),
    )
    .await
    .unwrap();
    let rev = accounts::create(
        &mut tx,
        company_id,
        NewAccount {
            number: "4000",
            name: "Revenue",
            account_type: AccountType::Revenue,
            sub_type: None,
            normal_balance: NormalBalance::Credit,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_company_id: None,
            faces_owner: false,
        },
        fixed_now(),
    )
    .await
    .unwrap();

    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_PERIODS,
        rails_period_id,
        period.id,
        fixed_now(),
    )
    .await
    .unwrap();
    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_ACCOUNTS,
        rails_cash_id,
        cash.id,
        fixed_now(),
    )
    .await
    .unwrap();
    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_ACCOUNTS,
        rails_rev_id,
        rev.id,
        fixed_now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    (company_id, rails_period_id, rails_cash_id, rails_rev_id)
}

#[tokio::test]
async fn imports_adjustment_requests_preserves_tombstones_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (other_team_id, _) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev) = bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let ts = fixed_now().naive_utc();
    let src_id = next_id();
    let adj_id = next_id();

    // Seed a posted manual source entry and a linked adjustment entry.
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, created_by_user_id, posted_at,
             created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, '2026-01-10', 'Original entry', 1, 0, 0, 'normal', $4, $5, $5, $5)",
    )
    .bind(src_id)
    .bind(team_id)
    .bind(r_period)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES ($1, $2, $3, 5000, 0, 1, $5, $5), ($4, $2, $6, 0, 5000, 2, $5, $5)",
    )
    .bind(next_id())
    .bind(src_id)
    .bind(r_cash)
    .bind(next_id())
    .bind(ts)
    .bind(r_rev)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, created_by_user_id,
             adjusts_entry_id, adjustment_reason, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, '2026-01-15', 'Adjustment of #src: Reclass', 0, 1, 0, 'normal', $4, $5, 'Reclass', $6, $6)",
    )
    .bind(adj_id)
    .bind(team_id)
    .bind(r_period)
    .bind(user_id)
    .bind(src_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES ($1, $2, $3, 0, 1000, 1, $5, $5), ($4, $2, $6, 1000, 0, 2, $5, $5)",
    )
    .bind(next_id())
    .bind(adj_id)
    .bind(r_cash)
    .bind(next_id())
    .bind(ts)
    .bind(r_rev)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed adjustment_requests rows:
    // 1. Live request pointing to adj_id
    let live_req_id = next_id();
    // 2. Tombstone request (journal_entry_id IS NULL)
    let tombstone_req_id = next_id();
    // 3. Request pointing to a missing journal entry (flagged, imported as tombstone)
    let orphan_req_id = next_id();
    // 4. Invalid key (flagged and skipped)
    let bad_key_req_id = next_id();
    // 5. Blank digest (flagged and skipped)
    let bad_digest_req_id = next_id();
    // 6. Another company's request (must not be imported into team_id)
    let other_req_id = next_id();

    for (id, owner_id, key, digest, entry_id) in [
        (live_req_id, team_id, "key-live-1", "deadbeef01", Some(adj_id)),
        (tombstone_req_id, team_id, "key-tombstone-2", "deadbeef02", None),
        (orphan_req_id, team_id, "key-orphan-3", "deadbeef03", Some(999_999_999)),
        (bad_key_req_id, team_id, "bad key with spaces!", "deadbeef04", None),
        (bad_digest_req_id, team_id, "key-blank-digest", "   ", None),
        (other_req_id, other_team_id, "key-other-company", "deadbeef06", None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_adjustment_requests (
                 id, owner_type, owner_id, key, request_digest, journal_entry_id, created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $6)",
        )
        .bind(id)
        .bind(owner_id)
        .bind(key)
        .bind(digest)
        .bind(entry_id)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_ADJUSTMENT_REQUESTS)
        .expect("adjustment_requests outcome");

    assert_eq!(table.imported, 3, "live + tombstone + orphan-as-tombstone imported");
    assert_eq!(table.updated, 0);
    assert_eq!(table.skipped, 2, "bad key and blank digest skipped");

    assert_eq!(table.flagged, 3);
    let flag_codes: Vec<(i64, &str)> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_ADJUSTMENT_REQUESTS)
        .map(|f| (f.rails_id, f.code.as_str()))
        .collect();
    assert!(flag_codes.contains(&(orphan_req_id, "missing_journal_entry")));
    assert!(flag_codes.contains(&(bad_key_req_id, "invalid_key")));
    assert!(flag_codes.contains(&(bad_digest_req_id, "blank_digest")));

    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let adj_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, adj_id)
            .await
            .unwrap()
            .unwrap();
        let src_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, src_id)
            .await
            .unwrap()
            .unwrap();

        let adj_entry = journal::get(&mut tx, adj_uuid).await.unwrap().unwrap();
        assert_eq!(adj_entry.entry_type, EntryType::Adjusting);
        assert_eq!(adj_entry.adjusts_entry_id, Some(src_uuid));
        assert_eq!(adj_entry.adjustment_reason.as_deref(), Some("Reclass"));

        let live = journal::find_adjustment_request(&mut tx, "key-live-1")
            .await
            .unwrap()
            .expect("live request imported");
        assert_eq!(live.request_digest, "deadbeef01");
        assert_eq!(live.journal_entry_id, Some(adj_uuid));

        let tombstone = journal::find_adjustment_request(&mut tx, "key-tombstone-2")
            .await
            .unwrap()
            .expect("tombstone request imported");
        assert_eq!(tombstone.request_digest, "deadbeef02");
        assert_eq!(tombstone.journal_entry_id, None);

        let orphan = journal::find_adjustment_request(&mut tx, "key-orphan-3")
            .await
            .unwrap()
            .expect("orphan request imported as tombstone");
        assert_eq!(orphan.journal_entry_id, None);

        assert!(
            journal::find_adjustment_request(&mut tx, "key-other-company")
                .await
                .unwrap()
                .is_none(),
            "other company's request must not leak"
        );
    }

    // Re-running is idempotent: 0 imported, 0 updated, 3 unchanged + 2 bad = 5 skipped.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun_table = rerun
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_ADJUSTMENT_REQUESTS)
        .unwrap();
    assert_eq!(rerun_table.imported, 0);
    assert_eq!(rerun_table.updated, 0);
    assert_eq!(rerun_table.skipped, 5);
}
