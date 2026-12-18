//! Integration tests for cutover verification (`verify-import`) against a real
//! Postgres database with a Rails-shaped `rails` schema imported into VisiBooks.

use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryStatus, EntryType, Side};
use visibooks_import_rails::{
    DEFAULT_ISSUER, DifferenceClassification, ExplanationRule, ImportOptions, VerifyOptions, VerifyReport,
    default_importers, run_import_on_pools, run_verify_on_pools, write_verify_outputs,
};
use visibooks_store::{Store, new_id};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(9000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap()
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
            let name = format!("vbverify_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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

async fn seed_company(pool: &PgPool, name: &str) -> (i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(name)
    .bind(format!("co-{team_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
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

async fn insert_rails_account(
    pool: &PgPool,
    team_id: i64,
    number: &str,
    name: &str,
    account_type: i32,
    normal_balance: i32,
    active: bool,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_accounts (
             id, owner_type, owner_id, number, name, account_type, normal_balance, active,
             created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(team_id)
    .bind(number)
    .bind(name)
    .bind(account_type)
    .bind(normal_balance)
    .bind(active)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_rails_period(
    pool: &PgPool,
    team_id: i64,
    name: &str,
    start_date: NaiveDate,
    end_date: NaiveDate,
    status: i32,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_periods (
             id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(team_id)
    .bind(name)
    .bind(start_date)
    .bind(end_date)
    .bind(status)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_entry(
    pool: &PgPool,
    team_id: i64,
    period_id: i64,
    entry_date: NaiveDate,
    memo: &str,
    status: i32,
    entry_type: i32,
    kind: &str,
    user_id: i64,
    reversal_of_id: Option<i64>,
    reversed_by_id: Option<i64>,
    lines: &[(i64, i64, i64)],
) -> i64 {
    let entry_id = next_id();
    let ts = fixed_now().naive_utc();
    let posted_at = if status == 0 { None } else { Some(ts) };
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, created_by_user_id, posted_at,
             reversal_of_id, reversed_by_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, 0, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(entry_id)
    .bind(team_id)
    .bind(period_id)
    .bind(entry_date)
    .bind(memo)
    .bind(status)
    .bind(entry_type)
    .bind(kind)
    .bind(user_id)
    .bind(posted_at)
    .bind(reversal_of_id)
    .bind(reversed_by_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    for (idx, &(account_id, debit, credit)) in lines.iter().enumerate() {
        let line_id = next_id();
        sqlx::query(
            "INSERT INTO rails.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(line_id)
        .bind(entry_id)
        .bind(account_id)
        .bind(debit)
        .bind(credit)
        .bind((idx + 1) as i32)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
    }

    entry_id
}

async fn import_company(db: &TestDb, team_id: i64) -> Uuid {
    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import company");
    assert!(
        report.flagged.is_empty(),
        "expected clean import with no flagged rows, got: {:?}",
        report.flagged
    );
    report.company_id
}

async fn verify_company(db: &TestDb, team_id: i64) -> VerifyReport {
    let opts = VerifyOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".into()),
        now: fixed_now(),
    };
    run_verify_on_pools(&db.pool, &db.store, &opts)
        .await
        .expect("verify company")
}

/// Inserts a rogue posted journal entry directly into VisiBooks to simulate
/// post-import tampering or drift.
async fn insert_tampered_rust_entry(
    store: &Store,
    company_id: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    debit_account: Uuid,
    credit_account: Uuid,
    amount: Cents,
) {
    let mut tx = store.begin(company_id).await.unwrap();
    let entry_id = new_id();
    let now = fixed_now();

    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo, status, entry_type, source, kind,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, 'Tampered entry', $5, $6, $7, $8, $9, $9)",
    )
    .bind(entry_id)
    .bind(company_id)
    .bind(period_id)
    .bind(entry_date)
    .bind(EntryStatus::Draft.as_str())
    .bind(EntryType::Standard.as_str())
    .bind(EntrySource::Manual.as_str())
    .bind(EntryKind::Normal.as_str())
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();

    for (pos, (acct_id, side)) in [(1, (debit_account, Side::Debit)), (2, (credit_account, Side::Credit))] {
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id, side, amount_cents, position,
                 created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(new_id())
        .bind(company_id)
        .bind(entry_id)
        .bind(acct_id)
        .bind(side.as_str())
        .bind(amount.0)
        .bind(pos)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
    }

    sqlx::query("UPDATE journal_entries SET status = 'posted', posted_at = $2 WHERE id = $1")
        .bind(entry_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();

    tx.commit().await.unwrap();
}

#[tokio::test]
async fn imported_company_verifies_pass_to_the_cent() {
    let Some(db) = setup_db().await else { return };
    let (team_id, user_id) = seed_company(&db.pool, "Northwind Test Co").await;

    let cash = insert_rails_account(&db.pool, team_id, "1000", "Cash", 0, 0, true).await;
    let equity = insert_rails_account(&db.pool, team_id, "3000", "Owner Equity", 2, 1, true).await;
    let revenue = insert_rails_account(&db.pool, team_id, "4000", "Consulting Revenue", 3, 1, true).await;
    let rent = insert_rails_account(&db.pool, team_id, "5100", "Office Rent", 4, 0, true).await;

    let p_jan = insert_rails_period(&db.pool, team_id, "2026-01", d(2026, 1, 1), d(2026, 1, 31), 1).await;
    let p_feb = insert_rails_period(&db.pool, team_id, "2026-02", d(2026, 2, 1), d(2026, 2, 28), 0).await;

    // Opening balance on Jan 1
    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 1),
        "Opening balances",
        1,
        0,
        "opening",
        user_id,
        None,
        None,
        &[(cash, 100_000, 0), (equity, 0, 100_000)],
    )
    .await;

    // Jan revenue + rent expense
    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 15),
        "Client invoice",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 250_050, 0), (revenue, 0, 250_050)],
    )
    .await;
    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 20),
        "Jan rent",
        1,
        1, // adjusting
        "normal",
        user_id,
        None,
        None,
        &[(rent, 75_025, 0), (cash, 0, 75_025)],
    )
    .await;

    // Feb revenue + a draft entry (drafts must be ignored by both sides)
    insert_rails_entry(
        &db.pool,
        team_id,
        p_feb,
        d(2026, 2, 10),
        "Feb milestone",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 180_000, 0), (revenue, 0, 180_000)],
    )
    .await;
    insert_rails_entry(
        &db.pool,
        team_id,
        p_feb,
        d(2026, 2, 20),
        "Unposted draft",
        0, // draft
        0,
        "normal",
        user_id,
        None,
        None,
        &[(rent, 99_999, 0), (cash, 0, 99_999)],
    )
    .await;

    let company_id = import_company(&db, team_id).await;
    let report = verify_company(&db, team_id).await;

    assert!(report.passed, "expected PASS, got:\n{}", report.to_text_summary());
    assert_eq!(report.company_id, company_id);
    assert_eq!(report.rails_company_id, team_id);
    assert_eq!(report.summary.periods_checked, 2);
    assert_eq!(report.summary.accounts_checked, 4);
    assert_eq!(report.summary.explained_differences, 0);
    assert_eq!(report.summary.unexplained_differences, 0);
    assert!(report.mapping_differences.is_empty());

    // Jan TB totals: 1000.00 + 2500.50 + 750.25 = 4250.75
    assert_eq!(report.periods[0].period_name, "2026-01");
    assert_eq!(report.periods[0].trial_balance.rust_totals.total_debits, Cents(425_075));
    assert_eq!(
        report.periods[0].trial_balance.rust_totals.total_credits,
        Cents(425_075)
    );
    assert!(report.periods[0].trial_balance.rust_totals.in_balance);

    // Feb TB totals: 4250.75 + 1800.00 = 6050.75 (draft excluded)
    assert_eq!(report.periods[1].period_name, "2026-02");
    assert_eq!(report.periods[1].trial_balance.rust_totals.total_debits, Cents(605_075));
    assert_eq!(
        report.periods[1].trial_balance.rust_totals.total_credits,
        Cents(605_075)
    );

    // Remaining Phase 2 areas must be explicitly reported as not_checked
    let not_checked_areas: Vec<&str> = report.not_checked.iter().map(|n| n.area.as_str()).collect();
    assert_eq!(not_checked_areas, vec!["ap_aging", "open_items", "bank_balances"]);
    for item in &report.not_checked {
        assert_eq!(item.status, "not_checked");
        assert!(!item.reason.is_empty());
    }

    // Write JSON + text outputs and verify round-trip
    let tmp_base = std::env::temp_dir().join(format!("vb-verify-pass-{team_id}"));
    let (json_path, text_path) = write_verify_outputs(&report, &tmp_base, None).unwrap();
    let json_raw = std::fs::read_to_string(&json_path).unwrap();
    let parsed: VerifyReport = serde_json::from_str(&json_raw).unwrap();
    assert_eq!(parsed, report);

    let text_raw = std::fs::read_to_string(&text_path).unwrap();
    assert!(text_raw.contains("Result:        PASS"));
    assert!(text_raw.contains("Northwind Test Co"));
    assert!(text_raw.contains("AR Aging (as of 2026-06-15)"));
    assert!(text_raw.contains("ap_aging [not_checked]"));

    let _ = std::fs::remove_file(&json_path);
    let _ = std::fs::remove_file(&text_path);
}

#[tokio::test]
async fn tampered_rust_ledger_fails_and_names_account_and_period() {
    let Some(db) = setup_db().await else { return };
    let (team_id, user_id) = seed_company(&db.pool, "Tamper Test Co").await;

    let cash = insert_rails_account(&db.pool, team_id, "1000", "Cash", 0, 0, true).await;
    let revenue = insert_rails_account(&db.pool, team_id, "4000", "Sales Revenue", 3, 1, true).await;

    let p_jan = insert_rails_period(&db.pool, team_id, "2026-01", d(2026, 1, 1), d(2026, 1, 31), 1).await;
    let p_feb = insert_rails_period(&db.pool, team_id, "2026-02", d(2026, 2, 1), d(2026, 2, 28), 0).await;

    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 10),
        "Jan sale",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 50_000, 0), (revenue, 0, 50_000)],
    )
    .await;
    insert_rails_entry(
        &db.pool,
        team_id,
        p_feb,
        d(2026, 2, 12),
        "Feb sale",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 30_000, 0), (revenue, 0, 30_000)],
    )
    .await;

    let company_id = import_company(&db, team_id).await;
    let clean = verify_company(&db, team_id).await;
    assert!(clean.passed);

    // Look up Rust IDs for period 2026-02 and accounts 1000 / 4000, then tamper with Rust ledger.
    let feb_rust_id = clean.periods[1].rust_period_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let rust_cash = visibooks_store::accounts::get_by_number(&mut tx, "1000")
        .await
        .unwrap()
        .unwrap()
        .id;
    let rust_rev = visibooks_store::accounts::get_by_number(&mut tx, "4000")
        .await
        .unwrap()
        .unwrap()
        .id;
    tx.rollback().await.ok();

    insert_tampered_rust_entry(
        &db.store,
        company_id,
        feb_rust_id,
        d(2026, 2, 20),
        rust_cash,
        rust_rev,
        Cents(12_345),
    )
    .await;

    let tampered = verify_company(&db, team_id).await;
    assert!(!tampered.passed, "tampered ledger must fail verification");
    assert!(tampered.summary.unexplained_differences > 0);

    // Jan 2026 is untouched
    assert_eq!(tampered.periods[0].trial_balance.unexplained_differences, 0);
    assert_eq!(tampered.periods[0].general_ledger.unexplained_differences, 0);

    // Feb 2026 flags TB totals + both account rows + both GL accounts with exact +$123.45 delta
    let feb = &tampered.periods[1];
    assert_eq!(feb.period_name, "2026-02");
    let totals_diff = feb.trial_balance.totals_difference.as_ref().expect("TB totals diff");
    assert_eq!(totals_diff.classification, DifferenceClassification::Unexplained);
    assert_eq!(totals_diff.unexplained_debit_delta, Cents(12_345));
    assert_eq!(totals_diff.unexplained_credit_delta, Cents(12_345));

    let cash_tb_diff = feb
        .trial_balance
        .row_differences
        .iter()
        .find(|r| r.account_number == "1000")
        .expect("Cash TB row diff");
    assert_eq!(cash_tb_diff.account_name, "Cash");
    assert_eq!(cash_tb_diff.classification, DifferenceClassification::Unexplained);
    assert_eq!(cash_tb_diff.unexplained_debit_delta, Cents(12_345));
    assert_eq!(cash_tb_diff.unexplained_balance_delta, Cents(12_345));

    let rev_gl_diff = feb
        .general_ledger
        .account_differences
        .iter()
        .find(|r| r.account_number == "4000")
        .expect("Sales Revenue GL diff");
    assert_eq!(rev_gl_diff.account_name, "Sales Revenue");
    assert_eq!(rev_gl_diff.classification, DifferenceClassification::Unexplained);
    assert_eq!(rev_gl_diff.unexplained_credit_delta, Cents(12_345));
    assert_eq!(rev_gl_diff.unexplained_line_count_delta, 1);

    let summary = tampered.to_text_summary();
    assert!(summary.contains("Result:        FAIL"));
    assert!(summary.contains("Period: 2026-02"));
    assert!(summary.contains("Account 1000 Cash"));
    assert!(summary.contains("Account 4000 Sales Revenue"));
    assert!(summary.contains("+123.45"));
}

#[tokio::test]
async fn reversed_and_void_reversed_entries_are_classified_as_explained() {
    let Some(db) = setup_db().await else { return };
    let (team_id, user_id) = seed_company(&db.pool, "Reversal Test Co").await;

    let cash = insert_rails_account(&db.pool, team_id, "1000", "Cash", 0, 0, true).await;
    let revenue = insert_rails_account(&db.pool, team_id, "4000", "Service Revenue", 3, 1, true).await;

    let p_jan = insert_rails_period(&db.pool, team_id, "2026-01", d(2026, 1, 1), d(2026, 1, 31), 1).await;
    let p_feb = insert_rails_period(&db.pool, team_id, "2026-02", d(2026, 2, 1), d(2026, 2, 28), 0).await;

    // 1. Normal posted entry in Jan: Dr Cash 1000.00, Cr Revenue 1000.00
    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 5),
        "Normal Jan sale",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 100_000, 0), (revenue, 0, 100_000)],
    )
    .await;

    // 2. Same-date reversal in Jan: Dr Cash 200.00, Cr Revenue 200.00 (reversed on Jan 12)
    let same_date_orig = insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 12),
        "Duplicate invoice",
        2, // reversed
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 20_000, 0), (revenue, 0, 20_000)],
    )
    .await;
    let same_date_rev = insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 12),
        "Reversal of: Duplicate invoice",
        1, // posted
        3, // reversing
        "normal",
        user_id,
        Some(same_date_orig),
        None,
        &[(cash, 0, 20_000), (revenue, 20_000, 0)],
    )
    .await;
    sqlx::query("UPDATE rails.books_journal_entries SET reversed_by_id = $2 WHERE id = $1")
        .bind(same_date_orig)
        .bind(same_date_rev)
        .execute(&db.pool)
        .await
        .unwrap();

    // 3. Cross-period void-reversal: original on Jan 25, void-reversed on Feb 4
    let void_orig = insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 25),
        "Later voided sale",
        2, // reversed
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 35_000, 0), (revenue, 0, 35_000)],
    )
    .await;
    let void_rev = insert_rails_entry(
        &db.pool,
        team_id,
        p_feb,
        d(2026, 2, 4),
        "Void reversal of: Later voided sale",
        1, // posted
        3, // reversing
        "normal",
        user_id,
        Some(void_orig),
        None,
        &[(cash, 0, 35_000), (revenue, 35_000, 0)],
    )
    .await;
    sqlx::query("UPDATE rails.books_journal_entries SET reversed_by_id = $2 WHERE id = $1")
        .bind(void_orig)
        .bind(void_rev)
        .execute(&db.pool)
        .await
        .unwrap();

    let company_id = import_company(&db, team_id).await;
    let report = verify_company(&db, team_id).await;

    assert!(
        report.passed,
        "reversed entries should be classified as explained and pass:\n{}",
        report.to_text_summary()
    );
    assert_eq!(report.summary.unexplained_differences, 0);
    assert!(report.summary.explained_differences > 0);

    // Jan 31 TB:
    // Rails legacy sees only 1000.00.
    // Rust (and Rails under rebuild rules) sees 1000.00 + 200.00 (orig) + 200.00 (rev) + 350.00 (void orig) = 1750.00 total debits/credits.
    // Cash balance: legacy = 1000.00, Rust = 1350.00 (because void reversal doesn't happen until Feb 4!).
    let jan = &report.periods[0];
    let jan_totals = jan.trial_balance.totals_difference.as_ref().unwrap();
    assert_eq!(jan_totals.classification, DifferenceClassification::Explained);
    assert_eq!(jan_totals.rules, vec![ExplanationRule::ReversalsOnOwnDate]);
    assert_eq!(jan_totals.rails_legacy.total_debits, Cents(100_000));
    assert_eq!(jan_totals.rust.total_debits, Cents(175_000));

    let jan_cash_tb = jan
        .trial_balance
        .row_differences
        .iter()
        .find(|r| r.account_number == "1000")
        .unwrap();
    assert_eq!(jan_cash_tb.classification, DifferenceClassification::Explained);
    assert_eq!(jan_cash_tb.rules, vec![ExplanationRule::ReversalsOnOwnDate]);
    assert_eq!(jan_cash_tb.rails_legacy.balance, Cents(100_000));
    assert_eq!(jan_cash_tb.rust.balance, Cents(135_000));

    // Feb GL for Cash:
    // Rails legacy: open 1000.00, 0 lines, close 1000.00
    // Rust: open 1350.00, Cr 350.00 (Feb 4 void reversal), 1 line, close 1000.00
    let feb = &report.periods[1];
    let feb_cash_gl = feb
        .general_ledger
        .account_differences
        .iter()
        .find(|r| r.account_number == "1000")
        .unwrap();
    assert_eq!(feb_cash_gl.classification, DifferenceClassification::Explained);
    assert_eq!(feb_cash_gl.rules, vec![ExplanationRule::ReversalsOnOwnDate]);
    assert_eq!(feb_cash_gl.rails_legacy.opening_balance, Cents(100_000));
    assert_eq!(feb_cash_gl.rails_legacy.closing_balance, Cents(100_000));
    assert_eq!(feb_cash_gl.rails_legacy.line_count, 0);
    assert_eq!(feb_cash_gl.rust.opening_balance, Cents(135_000));
    assert_eq!(feb_cash_gl.rust.period_credits, Cents(35_000));
    assert_eq!(feb_cash_gl.rust.closing_balance, Cents(100_000));
    assert_eq!(feb_cash_gl.rust.line_count, 1);

    // Proof that classification is computed (not guessed): tampering by 1 cent
    // on the same account flips it from Explained to Unexplained!
    let mut tx = db.store.begin(company_id).await.unwrap();
    let rust_cash = visibooks_store::accounts::get_by_number(&mut tx, "1000")
        .await
        .unwrap()
        .unwrap()
        .id;
    let rust_rev = visibooks_store::accounts::get_by_number(&mut tx, "4000")
        .await
        .unwrap()
        .unwrap()
        .id;
    tx.rollback().await.ok();

    insert_tampered_rust_entry(
        &db.store,
        company_id,
        feb.rust_period_id,
        d(2026, 2, 15),
        rust_cash,
        rust_rev,
        Cents(1),
    )
    .await;

    let tampered = verify_company(&db, team_id).await;
    assert!(!tampered.passed);
    let feb_cash_after = tampered.periods[1]
        .general_ledger
        .account_differences
        .iter()
        .find(|r| r.account_number == "1000")
        .unwrap();
    assert_eq!(feb_cash_after.classification, DifferenceClassification::Unexplained);
    assert_eq!(feb_cash_after.unexplained_debit_delta, Cents(1));
    assert_eq!(feb_cash_after.unexplained_line_count_delta, 1);
}

#[tokio::test]
async fn inactive_account_with_balance_is_explained_on_tb_and_exact_on_gl() {
    let Some(db) = setup_db().await else { return };
    let (team_id, user_id) = seed_company(&db.pool, "Inactive Account Co").await;

    let cash = insert_rails_account(&db.pool, team_id, "1000", "Cash", 0, 0, true).await;
    let retired_rev = insert_rails_account(&db.pool, team_id, "4099", "Retired Product Line", 3, 1, false).await;

    let p_jan = insert_rails_period(&db.pool, team_id, "2026-01", d(2026, 1, 1), d(2026, 1, 31), 1).await;

    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 10),
        "Legacy sale before deactivation",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 40_000, 0), (retired_rev, 0, 40_000)],
    )
    .await;

    import_company(&db, team_id).await;
    let report = verify_company(&db, team_id).await;

    assert!(report.passed, "expected PASS, got:\n{}", report.to_text_summary());
    assert_eq!(report.summary.unexplained_differences, 0);

    let jan = &report.periods[0];
    // Legacy Rails TB dropped the inactive account and went out of balance!
    assert!(!jan.trial_balance.rails_legacy_totals.in_balance);
    assert!(jan.trial_balance.rust_totals.in_balance);

    let td = jan.trial_balance.totals_difference.as_ref().unwrap();
    assert_eq!(td.classification, DifferenceClassification::Explained);
    assert_eq!(td.rules, vec![ExplanationRule::InactiveAccountsRetained]);

    let retired_tb = jan
        .trial_balance
        .row_differences
        .iter()
        .find(|r| r.account_number == "4099")
        .unwrap();
    assert_eq!(retired_tb.classification, DifferenceClassification::Explained);
    assert_eq!(retired_tb.rules, vec![ExplanationRule::InactiveAccountsRetained]);
    assert!(!retired_tb.active);

    // Rails GL includes inactive accounts, so GL has zero differences!
    assert_eq!(jan.general_ledger.explained_differences, 0);
    assert_eq!(jan.general_ledger.unexplained_differences, 0);
    assert!(jan.general_ledger.account_differences.is_empty());
}

#[tokio::test]
async fn cli_verify_import_exits_0_on_pass_1_on_fail_and_writes_both_outputs() {
    let Some(db) = setup_db().await else { return };
    let (team_id, user_id) = seed_company(&db.pool, "CLI Verify Co").await;

    let cash = insert_rails_account(&db.pool, team_id, "1000", "Cash", 0, 0, true).await;
    let revenue = insert_rails_account(&db.pool, team_id, "4000", "Revenue", 3, 1, true).await;
    let p_jan = insert_rails_period(&db.pool, team_id, "2026-01", d(2026, 1, 1), d(2026, 1, 31), 0).await;

    insert_rails_entry(
        &db.pool,
        team_id,
        p_jan,
        d(2026, 1, 15),
        "Sale",
        1,
        0,
        "normal",
        user_id,
        None,
        None,
        &[(cash, 15_000, 0), (revenue, 0, 15_000)],
    )
    .await;

    let company_id = import_company(&db, team_id).await;
    let bin = env!("CARGO_BIN_EXE_visibooks-import-rails");

    // 1. Clean run via env vars (matching docs/cutover.md) -> exit 0, writes both .json and .txt
    let out_pass = std::env::temp_dir().join(format!("vb-cli-pass-{team_id}.json"));
    let out_pass_txt = out_pass.with_extension("txt");
    let status_pass = Command::new(bin)
        .env("RAILS_DATABASE_URL", &db.url)
        .env("DATABASE_URL", &db.url)
        .args([
            "verify-import",
            "--rails-company",
            &team_id.to_string(),
            "--rails-schema",
            "rails",
            "--output",
            out_pass.to_str().unwrap(),
        ])
        .output()
        .expect("run visibooks-import-rails verify-import");

    assert_eq!(
        status_pass.status.code(),
        Some(0),
        "expected exit 0 on pass, stderr: {}",
        String::from_utf8_lossy(&status_pass.stderr)
    );
    let parsed_pass: VerifyReport =
        serde_json::from_str(&std::fs::read_to_string(&out_pass).unwrap()).expect("valid pass JSON");
    assert!(parsed_pass.passed);
    let txt_pass = std::fs::read_to_string(&out_pass_txt).unwrap();
    assert!(txt_pass.contains("Result:        PASS"));

    // 2. Tamper with Rust ledger -> exit 1, JSON passed=false, text names account & period
    let period_rust_id = parsed_pass.periods[0].rust_period_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let rust_cash = visibooks_store::accounts::get_by_number(&mut tx, "1000")
        .await
        .unwrap()
        .unwrap()
        .id;
    let rust_rev = visibooks_store::accounts::get_by_number(&mut tx, "4000")
        .await
        .unwrap()
        .unwrap()
        .id;
    tx.rollback().await.ok();

    insert_tampered_rust_entry(
        &db.store,
        company_id,
        period_rust_id,
        d(2026, 1, 20),
        rust_cash,
        rust_rev,
        Cents(500),
    )
    .await;

    let out_fail = std::env::temp_dir().join(format!("vb-cli-fail-{team_id}.json"));
    let out_fail_txt = out_fail.with_extension("txt");
    let status_fail = Command::new(bin)
        .args([
            "verify-import",
            "--rails-url",
            &db.url,
            "--target-url",
            &db.url,
            "--rails-company",
            &team_id.to_string(),
            "--rails-schema",
            "rails",
            "--output",
            out_fail.to_str().unwrap(),
        ])
        .output()
        .expect("run visibooks-import-rails verify-import (fail case)");

    assert_eq!(
        status_fail.status.code(),
        Some(1),
        "expected exit 1 on fail, stderr: {}",
        String::from_utf8_lossy(&status_fail.stderr)
    );
    let parsed_fail: VerifyReport =
        serde_json::from_str(&std::fs::read_to_string(&out_fail).unwrap()).expect("valid fail JSON");
    assert!(!parsed_fail.passed);
    let txt_fail = std::fs::read_to_string(&out_fail_txt).unwrap();
    assert!(txt_fail.contains("Result:        FAIL"));
    assert!(txt_fail.contains("Period: 2026-01"));
    assert!(txt_fail.contains("Account 1000 Cash"));

    let _ = std::fs::remove_file(&out_pass);
    let _ = std::fs::remove_file(&out_pass_txt);
    let _ = std::fs::remove_file(&out_fail);
    let _ = std::fs::remove_file(&out_fail_txt);
}

#[tokio::test]
async fn ar_aging_verification_checks_exact_explained_and_tampered() {
    let Some(db) = setup_db().await else { return };

    // Create a dedicated Rails schema including AR tables so other tests stay isolated.
    let ddl = [
        "CREATE SCHEMA IF NOT EXISTS rails_ar",
        "CREATE TABLE IF NOT EXISTS rails_ar.teams (LIKE rails.teams INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.users (LIKE rails.users INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.memberships (LIKE rails.memberships INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_accounts (LIKE rails.books_accounts INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_periods (LIKE rails.books_periods INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_journal_entries (LIKE rails.books_journal_entries INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_journal_lines (LIKE rails.books_journal_lines INCLUDING ALL)",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_contacts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            contact_type integer NOT NULL DEFAULT 0,
            email varchar,
            email_recipients text[] NOT NULL DEFAULT '{}',
            phone varchar,
            billing_address jsonb NOT NULL DEFAULT '{}'::jsonb,
            tax_id varchar,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            external_source varchar,
            external_id varchar,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_invoices (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            invoice_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            due_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            subtotal_cents bigint NOT NULL DEFAULT 0,
            discount_cents bigint NOT NULL DEFAULT 0,
            tax_cents bigint NOT NULL DEFAULT 0,
            tax_rate_bps integer,
            total_cents bigint NOT NULL DEFAULT 0,
            amount_paid_cents bigint NOT NULL DEFAULT 0,
            balance_due_cents bigint NOT NULL DEFAULT 0,
            notes text,
            journal_entry_id bigint,
            posted_at timestamp,
            voided_at timestamp,
            last_sent_at timestamp,
            payment_token varchar,
            reminders_paused boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_invoice_lines (
            id bigint PRIMARY KEY,
            invoice_id bigint NOT NULL,
            position integer NOT NULL DEFAULT 0,
            description text,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0000,
            unit_price_cents bigint NOT NULL DEFAULT 0,
            amount_cents bigint NOT NULL DEFAULT 0,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents bigint NOT NULL DEFAULT 0,
            service_id bigint,
            revenue_account_id bigint,
            segment_id bigint,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_payments (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            received_at timestamp NOT NULL,
            amount_cents bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            method integer NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 0,
            payment_reference varchar,
            notes text,
            gross_amount_cents bigint,
            fee_cents bigint DEFAULT 0,
            fee_account_id bigint,
            fee_description varchar,
            processor varchar,
            processor_id varchar,
            journal_entry_id bigint,
            gl_status varchar,
            gl_error varchar,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails_ar.books_payment_applications (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            payment_id bigint NOT NULL,
            invoice_id bigint NOT NULL,
            amount_cents bigint NOT NULL,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_user_id bigint,
            ended_at timestamp,
            ended_by_user_id bigint,
            end_reason varchar,
            mutation_decision_id bigint,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(&db.pool).await.unwrap();
    }

    let ts = fixed_now().naive_utc();
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let ar_acct = next_id();
    let cash_acct = next_id();
    let rev_acct = next_id();
    let p_feb = next_id();
    let contact_id = next_id();
    let inv_je = next_id();
    let pmt_je = next_id();
    let inv_id = next_id();
    let inv_line_id = next_id();
    let pmt_id = next_id();
    let app_id = next_id();

    sqlx::query(
        "INSERT INTO rails_ar.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'AR Verify Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("ar-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails_ar.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("ar-owner-{user_id}@example.test"))
    .bind(format!("aru-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails_ar.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    for (id, num, name, atype, stype, nb) in [
        (cash_acct, "1000", "Cash", 0, Some("cash"), 0),
        (
            ar_acct,
            "1100",
            "Accounts Receivable",
            0,
            Some("accounts_receivable"),
            0,
        ),
        (rev_acct, "4000", "Revenue", 3, Some("income"), 1),
    ] {
        sqlx::query(
            "INSERT INTO rails_ar.books_accounts (
                 id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active,
                 created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, true, $8, $8)",
        )
        .bind(id)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(stype)
        .bind(nb)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails_ar.books_periods (
             id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, '2026-02', $3, $4, 0, $5, $5)",
    )
    .bind(p_feb)
    .bind(team_id)
    .bind(d(2026, 2, 1))
    .bind(d(2026, 2, 28))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails_ar.books_contacts (
             id, owner_type, owner_id, name, contact_type, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Customer One', 0, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice JE: Dr AR 1000.00, Cr Revenue 1000.00 on 2026-02-01.
    sqlx::query(
        "INSERT INTO rails_ar.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind,
             contact_id, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'INV-00001', 1, 0, 0, 'normal', $5, $6, $7, $7, $7)",
    )
    .bind(inv_je)
    .bind(team_id)
    .bind(p_feb)
    .bind(d(2026, 2, 1))
    .bind(contact_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    for (pos, (acct, dr, cr)) in [(1, (ar_acct, 100_000, 0)), (2, (rev_acct, 0, 100_000))] {
        sqlx::query(
            "INSERT INTO rails_ar.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(inv_je)
        .bind(acct)
        .bind(dr)
        .bind(cr)
        .bind(pos)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Payment JE: Dr Cash 600.00, Cr AR 600.00 on 2026-02-15 ($400 applied + $200 unapplied).
    sqlx::query(
        "INSERT INTO rails_ar.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind,
             contact_id, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Payment receipt', 1, 0, 0, 'normal', $5, $6, $7, $7, $7)",
    )
    .bind(pmt_je)
    .bind(team_id)
    .bind(p_feb)
    .bind(d(2026, 2, 15))
    .bind(contact_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    for (pos, (acct, dr, cr)) in [(1, (cash_acct, 60_000, 0)), (2, (ar_acct, 0, 60_000))] {
        sqlx::query(
            "INSERT INTO rails_ar.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(pmt_je)
        .bind(acct)
        .bind(dr)
        .bind(cr)
        .bind(pos)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Invoice $1000, $400 applied -> $600 open.
    sqlx::query(
        "INSERT INTO rails_ar.books_invoices (
             id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date,
             currency, subtotal_cents, discount_cents, tax_cents, total_cents, amount_paid_cents,
             balance_due_cents, journal_entry_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, 'INV-00001', 1, $4, $5, 'USD', 100000, 0, 0, 100000, 40000, 60000, $6, $7, $7, $7)",
    )
    .bind(inv_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(d(2026, 2, 1))
    .bind(d(2026, 3, 1))
    .bind(inv_je)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails_ar.books_invoice_lines (
             id, invoice_id, position, description, quantity, unit_price_cents, amount_cents,
             tax_amount_cents, created_at, updated_at
         ) VALUES ($1, $2, 1, 'Consulting', 1.0000, 100000, 100000, 0, $3, $3)",
    )
    .bind(inv_line_id)
    .bind(inv_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Confirmed payment $600 received 2026-02-15; $400 applied -> $200 unapplied.
    let pmt_ts = d(2026, 2, 15).and_hms_opt(12, 0, 0).unwrap();
    sqlx::query(
        "INSERT INTO rails_ar.books_payments (
             id, owner_type, owner_id, contact_id, received_at, amount_cents, currency,
             method, status, payment_reference, journal_entry_id, gl_status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 60000, 'USD', 2, 1, 'ACH-100', $5, 'posted', $6, $6)",
    )
    .bind(pmt_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(pmt_ts)
    .bind(pmt_je)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails_ar.books_payment_applications (
             id, owner_type, owner_id, payment_id, invoice_id, amount_cents, lifecycle_status,
             created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 40000, 0, $5, $5)",
    )
    .bind(app_id)
    .bind(team_id)
    .bind(pmt_id)
    .bind(inv_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let import_opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails_ar".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };
    let import_report = run_import_on_pools(&db.pool, &db.store, &import_opts, default_importers())
        .await
        .expect("import rails_ar company");
    assert!(import_report.flagged.is_empty(), "flagged: {:?}", import_report.flagged);
    let company_id = import_report.company_id;

    let verify_opts = VerifyOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails_ar".into()),
        now: fixed_now(),
    };
    let report = run_verify_on_pools(&db.pool, &db.store, &verify_opts)
        .await
        .expect("verify rails_ar company");
    assert!(report.passed, "expected PASS, got:\n{}", report.to_text_summary());
    assert_eq!(report.ar_aging.currencies_compared, 1);
    // Legacy Rails omitted the $200 unapplied payment; rebuild rules explain it.
    assert_eq!(report.ar_aging.explained_differences, 1);
    assert_eq!(report.ar_aging.unexplained_differences, 0);
    let diff = &report.ar_aging.currency_differences[0];
    assert_eq!(diff.currency, "USD");
    assert_eq!(diff.classification, DifferenceClassification::Explained);
    assert_eq!(diff.rules, vec![ExplanationRule::ArAgingAsOfAndUnapplied]);
    assert_eq!(diff.rust.gross_balance_due_cents, Cents(60_000));
    assert_eq!(diff.rust.unapplied_payments_cents, Cents(20_000));
    assert_eq!(diff.rust.net_balance_cents, Cents(40_000));

    // A/R control account balance (100k Dr - 60k Cr = 40k) ties to subledger net (60k - 20k = 40k)!
    let tie = report.ar_aging.rust_control_tie_out.as_ref().expect("control tie-out");
    assert!(tie.ties);
    assert_eq!(tie.control_balance_cents, Cents(40_000));
    assert_eq!(tie.subledger_net_cents, Cents(40_000));
    assert_eq!(tie.difference_cents, Cents::ZERO);

    // Tampering with Rust payments (adding an extra unapplied payment) causes an unexplained failure.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let rust_contact: Uuid = sqlx::query_scalar("SELECT id FROM contacts LIMIT 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO payments (
             id, company_id, contact_id, received_at, amount_cents, currency,
             method, status, receipt_mode, fee_cents, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, 5000, 'USD', 'ach', 'confirmed', 'bank_deposit', 0, $5, $5)",
    )
    .bind(new_id())
    .bind(company_id)
    .bind(rust_contact)
    .bind(fixed_now())
    .bind(fixed_now())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let tampered = run_verify_on_pools(&db.pool, &db.store, &verify_opts)
        .await
        .expect("verify tampered AR");
    assert!(!tampered.passed);
    assert_eq!(tampered.ar_aging.unexplained_differences, 1);
    let udiff = &tampered.ar_aging.currency_differences[0];
    assert_eq!(udiff.classification, DifferenceClassification::Unexplained);
    assert_eq!(udiff.unexplained_unapplied_payments_delta, Cents(5_000));
    assert_eq!(udiff.unexplained_net_delta, Cents(-5_000));
}
