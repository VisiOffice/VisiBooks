//! Integration tests for importing Rails `books_journal_entries` and
//! `books_journal_lines` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryStatus, EntryType};
use visibooks_import_rails::importers::journal_entries::{
    RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::{Store, import, journal, periods};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(5000);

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
            let name = format!("vbimpje_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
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

#[allow(clippy::too_many_arguments)]
async fn insert_rails_entry(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    period_id: i64,
    entry_date: NaiveDate,
    memo: Option<&str>,
    status: i32,
    entry_type: i32,
    source: i32,
    kind: &str,
    contact_id: Option<i64>,
    created_by_user_id: Option<i64>,
    posted_at: Option<DateTime<Utc>>,
    reversal_of_id: Option<i64>,
    reversed_by_id: Option<i64>,
    adjusts_entry_id: Option<i64>,
    adjustment_reason: Option<&str>,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, contact_id, created_by_user_id,
             posted_at, reversal_of_id, reversed_by_id, adjusts_entry_id, adjustment_reason,
             edit_revision, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, 0, $17, $17)",
    )
    .bind(id)
    .bind(team_id)
    .bind(period_id)
    .bind(entry_date)
    .bind(memo)
    .bind(status)
    .bind(entry_type)
    .bind(source)
    .bind(kind)
    .bind(contact_id)
    .bind(created_by_user_id)
    .bind(posted_at.map(|t| t.naive_utc()))
    .bind(reversal_of_id)
    .bind(reversed_by_id)
    .bind(adjusts_entry_id)
    .bind(adjustment_reason)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_line(
    pool: &PgPool,
    id: i64,
    entry_id: i64,
    account_id: i64,
    debit: i64,
    credit: i64,
    memo: Option<&str>,
    position: Option<i32>,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
             memo, position, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(entry_id)
    .bind(account_id)
    .bind(debit)
    .bind(credit)
    .bind(memo)
    .bind(position)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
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

/// Pre-imports the company and seeds mapped periods & accounts in `import_id_map`
/// (period and account importers live in parallel issues).
async fn bootstrap_company_with_period_and_accounts(db: &TestDb, team_id: i64) -> (Uuid, i64, i64, i64, Uuid, Uuid) {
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

    (
        company_id,
        rails_period_id,
        rails_cash_id,
        rails_rev_id,
        cash.id,
        rev.id,
    )
}

#[tokio::test]
async fn imports_entries_lines_reversals_adjustments_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev, cash_id, rev_id) =
        bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let draft_id = next_id();
    let posted_id = next_id();
    let reversed_orig_id = next_id();
    let reversal_id = next_id();
    let adj_id = next_id();
    let opening_id = next_id();
    let post_ts = Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap();

    // 1. Draft entry
    insert_rails_entry(
        &db.pool,
        draft_id,
        team_id,
        r_period,
        d(2026, 1, 5),
        Some("Draft memo"),
        0,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), draft_id, r_cash, 5_000, 0, Some("d1"), Some(1)).await;
    insert_rails_line(&db.pool, next_id(), draft_id, r_rev, 0, 5_000, Some("d2"), Some(2)).await;

    // 2. Posted entry (imported source)
    insert_rails_entry(
        &db.pool,
        posted_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Posted sale"),
        1,
        0,
        1,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    let posted_line_1 = next_id();
    let posted_line_2 = next_id();
    insert_rails_line(&db.pool, posted_line_1, posted_id, r_cash, 30_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, posted_line_2, posted_id, r_rev, 0, 30_000, None, Some(2)).await;

    // 3. Reversed original + posted reversing pair (mutual links!)
    insert_rails_entry(
        &db.pool,
        reversed_orig_id,
        team_id,
        r_period,
        d(2026, 1, 12),
        Some("Mistaken entry"),
        2,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        Some(reversal_id),
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), reversed_orig_id, r_cash, 7_500, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), reversed_orig_id, r_rev, 0, 7_500, None, Some(2)).await;

    insert_rails_entry(
        &db.pool,
        reversal_id,
        team_id,
        r_period,
        d(2026, 1, 12),
        Some("Reversal of: Mistaken entry"),
        1,
        3,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        Some(reversed_orig_id),
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), reversal_id, r_cash, 0, 7_500, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), reversal_id, r_rev, 7_500, 0, None, Some(2)).await;

    // 4. Linked adjustment referencing posted_id
    insert_rails_entry(
        &db.pool,
        adj_id,
        team_id,
        r_period,
        d(2026, 1, 15),
        Some("Reclass"),
        1,
        1,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        Some(posted_id),
        Some("Adjusting sale"),
    )
    .await;
    insert_rails_line(&db.pool, next_id(), adj_id, r_cash, 2_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), adj_id, r_rev, 0, 2_000, None, Some(2)).await;

    // 5. Opening entry
    insert_rails_entry(
        &db.pool,
        opening_id,
        team_id,
        r_period,
        d(2026, 1, 1),
        Some("Opening balance"),
        1,
        0,
        0,
        "opening",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), opening_id, r_cash, 100_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), opening_id, r_rev, 0, 100_000, None, Some(2)).await;

    // Dry-run commits nothing.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_je = dry.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(dry_je.imported, 6);
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        assert_eq!(journal::list(&mut tx, Default::default()).await.unwrap().len(), 0);
    }

    // Real import commits all 6 entries cleanly with zero flags.
    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let je_table = report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(je_table.imported, 6);
    assert_eq!(je_table.skipped, 0);
    assert!(
        report.flagged.iter().all(|f| f.table != RAILS_TABLE_JOURNAL_ENTRIES),
        "unexpected flags: {:?}",
        report.flagged
    );

    // Inspect imported entries, links, lines, id maps, and balances.
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let posted_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, posted_id)
            .await
            .unwrap()
            .unwrap();
        let reversed_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, reversed_orig_id)
            .await
            .unwrap()
            .unwrap();
        let reversal_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, reversal_id)
            .await
            .unwrap()
            .unwrap();
        let adj_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, adj_id)
            .await
            .unwrap()
            .unwrap();
        let opening_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, opening_id)
            .await
            .unwrap()
            .unwrap();

        // Line IDs are recorded in import_id_map for issue #12 (line segments).
        assert!(
            import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_LINES, posted_line_1)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_LINES, posted_line_2)
                .await
                .unwrap()
                .is_some()
        );

        let p = journal::get(&mut tx, posted_uuid).await.unwrap().unwrap();
        assert_eq!(p.status, EntryStatus::Posted);
        assert_eq!(p.source, EntrySource::Import);
        assert_eq!(p.posted_at, Some(post_ts));

        let orig = journal::get(&mut tx, reversed_uuid).await.unwrap().unwrap();
        assert_eq!(orig.status, EntryStatus::Reversed);
        assert_eq!(orig.reversed_by_id, Some(reversal_uuid));

        let rev_e = journal::get(&mut tx, reversal_uuid).await.unwrap().unwrap();
        assert_eq!(rev_e.status, EntryStatus::Posted);
        assert_eq!(rev_e.entry_type, EntryType::Reversing);
        assert_eq!(rev_e.reversal_of_id, Some(reversed_uuid));

        let adj = journal::get(&mut tx, adj_uuid).await.unwrap().unwrap();
        assert_eq!(adj.entry_type, EntryType::Adjusting);
        assert_eq!(adj.adjusts_entry_id, Some(posted_uuid));
        assert_eq!(adj.adjustment_reason.as_deref(), Some("Adjusting sale"));

        let open = journal::get(&mut tx, opening_uuid).await.unwrap().unwrap();
        assert_eq!(open.kind, EntryKind::Opening);

        // Balances: opening (100_000) + posted (30_000) + adj (2_000) + reversed (+7_500) + reversal (-7_500) = 132_000.
        // Draft (5_000) is excluded.
        let balances = journal::account_balances(&mut tx, None).await.unwrap();
        assert_eq!(balances[&cash_id].net_debit(), Cents(132_000));
        assert_eq!(balances[&rev_id].net_credit(), Cents(132_000));
    }

    // Re-running is idempotent: 0 imported, 0 updated, 6 skipped (unchanged).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun_je = rerun.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(rerun_je.imported, 0);
    assert_eq!(rerun_je.updated, 0);
    assert_eq!(rerun_je.skipped, 6);

    // Updating the Rails draft and posting it updates the imported entry cleanly.
    sqlx::query("UPDATE rails.books_journal_entries SET memo = 'Now posted', status = 1, posted_at = $2 WHERE id = $1")
        .bind(draft_id)
        .bind(post_ts.naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();

    let rerun2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun2_je = rerun2.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(rerun2_je.updated, 1);
    assert_eq!(rerun2_je.skipped, 5);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let draft_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, draft_id)
        .await
        .unwrap()
        .unwrap();
    let after = journal::get(&mut tx, draft_uuid).await.unwrap().unwrap();
    assert_eq!(after.status, EntryStatus::Posted);
    assert_eq!(after.memo.as_deref(), Some("Now posted"));
}

#[tokio::test]
async fn flags_bad_rows_without_aborting_import() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev, _, _) = bootstrap_company_with_period_and_accounts(&db, team_id).await;
    let post_ts = Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap();

    // 1. Valid posted entry with missing creator, unmapped contact, and null posted_at -> imported with 3 flags!
    let soft_flagged_id = next_id();
    insert_rails_entry(
        &db.pool,
        soft_flagged_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Valid with soft flags"),
        1,
        0,
        0,
        "normal",
        Some(999_001),
        Some(999_002),
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), soft_flagged_id, r_cash, 10_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), soft_flagged_id, r_rev, 0, 10_000, None, Some(2)).await;

    // 2. Missing period -> skipped + flagged.
    let bad_period_id = next_id();
    insert_rails_entry(
        &db.pool,
        bad_period_id,
        team_id,
        999_999,
        d(2026, 1, 10),
        Some("Bad period"),
        1,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), bad_period_id, r_cash, 1_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), bad_period_id, r_rev, 0, 1_000, None, Some(2)).await;

    // 3. Missing account on a line -> skipped + flagged.
    let bad_acct_id = next_id();
    insert_rails_entry(
        &db.pool,
        bad_acct_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Bad account"),
        1,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), bad_acct_id, 888_888, 1_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), bad_acct_id, r_rev, 0, 1_000, None, Some(2)).await;

    // 4. Unbalanced posted entry -> skipped + flagged.
    let unbalanced_id = next_id();
    insert_rails_entry(
        &db.pool,
        unbalanced_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Unbalanced"),
        1,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), unbalanced_id, r_cash, 5_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), unbalanced_id, r_rev, 0, 4_000, None, Some(2)).await;

    // 5. Line with both debit and credit -> skipped + flagged.
    let both_sides_id = next_id();
    insert_rails_entry(
        &db.pool,
        both_sides_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Both sides"),
        0,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), both_sides_id, r_cash, 500, 500, None, Some(1)).await;

    // 6. Unknown status -> skipped + flagged.
    let bad_status_id = next_id();
    insert_rails_entry(
        &db.pool,
        bad_status_id,
        team_id,
        r_period,
        d(2026, 1, 10),
        Some("Unknown status"),
        99,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await;

    // 7. Reversed entry whose reversed_by_id does not exist -> imported as posted + flagged missing_reversed_by.
    let dangling_rev_id = next_id();
    insert_rails_entry(
        &db.pool,
        dangling_rev_id,
        team_id,
        r_period,
        d(2026, 1, 12),
        Some("Dangling reversal"),
        2,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        Some(777_777),
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), dangling_rev_id, r_cash, 2_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), dangling_rev_id, r_rev, 0, 2_000, None, Some(2)).await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let je_table = report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(je_table.imported, 2);
    assert_eq!(je_table.skipped, 5);

    let flag_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_JOURNAL_ENTRIES)
        .map(|f| f.code.as_str())
        .collect();
    for expected in [
        "missing_creator",
        "unmapped_contact",
        "missing_posted_at",
        "missing_period",
        "missing_account",
        "unbalanced",
        "invalid_line_amount",
        "unknown_status",
        "missing_reversed_by",
    ] {
        assert!(
            flag_codes.contains(&expected),
            "missing expected flag {expected}; got {flag_codes:?}"
        );
    }

    // Dangling reversed entry was left as posted so DB invariants remain intact.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let dang_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, dangling_rev_id)
        .await
        .unwrap()
        .unwrap();
    let dang = journal::get(&mut tx, dang_uuid).await.unwrap().unwrap();
    assert_eq!(dang.status, EntryStatus::Posted);
}

#[tokio::test]
async fn imports_void_reversal_chains_incremental_reversals_and_flags_dangling_reversal_of() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_jan, r_cash, r_rev, cash_id, rev_id) =
        bootstrap_company_with_period_and_accounts(&db, team_id).await;

    // Close January and add an open March period for void reversals.
    let r_mar = next_id();
    let (jan_uuid, mar_uuid) = {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let jan_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PERIODS, r_jan)
            .await
            .unwrap()
            .unwrap();
        periods::set_status(
            &mut tx,
            jan_uuid,
            visibooks_domain::period::PeriodStatus::Closed,
            fixed_now(),
        )
        .await
        .unwrap();
        let mar = periods::create(
            &mut tx,
            company_id,
            "March 2026",
            d(2026, 3, 1),
            d(2026, 3, 31),
            fixed_now(),
        )
        .await
        .unwrap();
        import::record_id(&mut tx, company_id, RAILS_TABLE_PERIODS, r_mar, mar.id, fixed_now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (jan_uuid, mar.id)
    };

    let post_ts = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
    let void_ts = Utc.with_ymd_and_hms(2026, 3, 2, 12, 0, 0).unwrap();

    // 1. Void-reversal pair: original in closed Jan, void reversal in open Mar (with reversal ID < original ID to verify order independence).
    let void_rev_id = next_id();
    let closed_orig_id = next_id();
    insert_rails_entry(
        &db.pool,
        void_rev_id,
        team_id,
        r_mar,
        d(2026, 3, 2),
        Some("Void reversal of: Jan bill"),
        1,
        3,
        0,
        "normal",
        None,
        Some(user_id),
        Some(void_ts),
        Some(closed_orig_id),
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), void_rev_id, r_cash, 0, 40_000, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), void_rev_id, r_rev, 40_000, 0, None, Some(2)).await;

    insert_rails_entry(
        &db.pool,
        closed_orig_id,
        team_id,
        r_jan,
        d(2026, 1, 15),
        Some("Jan bill"),
        2,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(post_ts),
        None,
        Some(void_rev_id),
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), closed_orig_id, r_cash, 40_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), closed_orig_id, r_rev, 0, 40_000, None, Some(2)).await;

    // 2. Entry initially posted; will be reversed in Rails before the second import run.
    let later_reversed_id = next_id();
    insert_rails_entry(
        &db.pool,
        later_reversed_id,
        team_id,
        r_mar,
        d(2026, 3, 10),
        Some("Later reversed"),
        1,
        0,
        0,
        "normal",
        None,
        Some(user_id),
        Some(void_ts),
        None,
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), later_reversed_id, r_cash, 15_000, 0, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), later_reversed_id, r_rev, 0, 15_000, None, Some(2)).await;

    // 3. Reversing entry whose reversal_of_id does not exist -> imported with reversal_of_id = NULL + missing_reversal_of flag.
    let orphan_rev_id = next_id();
    insert_rails_entry(
        &db.pool,
        orphan_rev_id,
        team_id,
        r_mar,
        d(2026, 3, 12),
        Some("Reversal of: Missing"),
        1,
        3,
        0,
        "normal",
        None,
        Some(user_id),
        Some(void_ts),
        Some(666_666),
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), orphan_rev_id, r_cash, 0, 1_000, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), orphan_rev_id, r_rev, 1_000, 0, None, Some(2)).await;

    let r1 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t1 = r1.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(t1.imported, 4);
    assert!(
        r1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_JOURNAL_ENTRIES && f.code == "missing_reversal_of")
    );

    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let orig_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, closed_orig_id)
            .await
            .unwrap()
            .unwrap();
        let void_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, void_rev_id)
            .await
            .unwrap()
            .unwrap();
        let orphan_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, orphan_rev_id)
            .await
            .unwrap()
            .unwrap();

        let orig = journal::get(&mut tx, orig_uuid).await.unwrap().unwrap();
        assert_eq!(orig.status, EntryStatus::Reversed);
        assert_eq!(orig.period_id, jan_uuid);
        assert_eq!(orig.reversed_by_id, Some(void_uuid));

        let void_e = journal::get(&mut tx, void_uuid).await.unwrap().unwrap();
        assert_eq!(void_e.status, EntryStatus::Posted);
        assert_eq!(void_e.entry_type, EntryType::Reversing);
        assert_eq!(void_e.period_id, mar_uuid);
        assert_eq!(void_e.reversal_of_id, Some(orig_uuid));

        let orphan = journal::get(&mut tx, orphan_uuid).await.unwrap().unwrap();
        assert_eq!(orphan.status, EntryStatus::Posted);
        assert_eq!(orphan.reversal_of_id, None);

        // Closed Jan 31 balance still shows the Jan bill ($400); Mar 2 nets the void pair to zero.
        let jan_bal = journal::account_balances(&mut tx, Some(d(2026, 1, 31))).await.unwrap();
        assert_eq!(jan_bal[&cash_id].net_debit(), Cents(40_000));
        assert_eq!(jan_bal[&rev_id].net_credit(), Cents(40_000));

        let mar2_bal = journal::account_balances(&mut tx, Some(d(2026, 3, 2))).await.unwrap();
        assert_eq!(mar2_bal[&cash_id].net_debit(), Cents::ZERO);
        assert_eq!(mar2_bal[&rev_id].net_credit(), Cents::ZERO);
    }

    // Now reverse `later_reversed_id` in Rails and re-run import: incremental transition posted -> reversed.
    let later_rev_id = next_id();
    insert_rails_entry(
        &db.pool,
        later_rev_id,
        team_id,
        r_mar,
        d(2026, 3, 10),
        Some("Reversal of: Later reversed"),
        1,
        3,
        0,
        "normal",
        None,
        Some(user_id),
        Some(void_ts),
        Some(later_reversed_id),
        None,
        None,
        None,
    )
    .await;
    insert_rails_line(&db.pool, next_id(), later_rev_id, r_cash, 0, 15_000, None, Some(1)).await;
    insert_rails_line(&db.pool, next_id(), later_rev_id, r_rev, 15_000, 0, None, Some(2)).await;
    sqlx::query("UPDATE rails.books_journal_entries SET status = 2, reversed_by_id = $2 WHERE id = $1")
        .bind(later_reversed_id)
        .bind(later_rev_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let r2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t2 = r2.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap();
    assert_eq!(t2.imported, 1);
    assert_eq!(t2.updated, 1);
    assert_eq!(t2.skipped, 3);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let orig2_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, later_reversed_id)
        .await
        .unwrap()
        .unwrap();
    let rev2_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, later_rev_id)
        .await
        .unwrap()
        .unwrap();
    let orig2 = journal::get(&mut tx, orig2_uuid).await.unwrap().unwrap();
    let rev2 = journal::get(&mut tx, rev2_uuid).await.unwrap().unwrap();
    assert_eq!(orig2.status, EntryStatus::Reversed);
    assert_eq!(orig2.reversed_by_id, Some(rev2_uuid));
    assert_eq!(rev2.status, EntryStatus::Posted);
    assert_eq!(rev2.reversal_of_id, Some(orig2_uuid));
}
