//! Integration tests for importing Rails opening balances (start date,
//! opening journal entry, and all opening balance versions) via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::ledger::EntryKind;
use visibooks_domain::opening_balance::{OpeningBalanceSource, VersionLifecycleStatus};
use visibooks_import_rails::importers::journal_entries::{
    RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::importers::opening_balance_versions::RAILS_TABLE_OPENING_BALANCE_VERSIONS;
use visibooks_import_rails::importers::settings::RAILS_TABLE_BOOKS_SETTINGS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::{Store, import, opening_balances, periods, settings};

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
            let name = format!("vbimpob_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_settings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            default_basis varchar NOT NULL DEFAULT 'accrual',
            books_kept_elsewhere boolean NOT NULL DEFAULT false,
            ai_enabled boolean NOT NULL DEFAULT false,
            ai_categorization_enabled boolean NOT NULL DEFAULT false,
            ai_narratives_enabled boolean NOT NULL DEFAULT false,
            agents_paused_at timestamp,
            agents_paused_by_id bigint,
            segmentation_enabled boolean NOT NULL DEFAULT false,
            require_full_classification boolean NOT NULL DEFAULT false,
            ledger_start_date date,
            inbox_token text,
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
        "CREATE TABLE IF NOT EXISTS rails.books_opening_balance_versions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            version_number integer NOT NULL,
            ledger_start_date date NOT NULL,
            journal_entry_reference_id bigint,
            source varchar NOT NULL,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_user_id bigint,
            ended_by_user_id bigint,
            ended_at timestamp,
            end_reason varchar,
            supersedes_id bigint,
            snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL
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

async fn bootstrap_company_with_period_and_accounts(db: &TestDb, team_id: i64) -> (Uuid, i64, i64, i64, Uuid, Uuid) {
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = first.company_id;

    let rails_period_id = next_id();
    let rails_cash_id = next_id();
    let rails_oe_id = next_id();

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
            number: "1010",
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
    let oe = accounts::create(
        &mut tx,
        company_id,
        NewAccount {
            number: "3010",
            name: "Opening Equity",
            account_type: AccountType::Equity,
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
        rails_oe_id,
        oe.id,
        fixed_now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    (company_id, rails_period_id, rails_cash_id, rails_oe_id, cash.id, oe.id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_version(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    version_number: i32,
    ledger_start_date: NaiveDate,
    entry_ref_id: Option<i64>,
    source: &str,
    lifecycle_status: i32,
    created_by: Option<i64>,
    ended_by: Option<i64>,
    ended_at: Option<DateTime<Utc>>,
    end_reason: Option<&str>,
    supersedes_id: Option<i64>,
    snapshot: Value,
    evidence: Value,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_opening_balance_versions (
             id, owner_type, owner_id, version_number, ledger_start_date,
             journal_entry_reference_id, source, lifecycle_status,
             created_by_user_id, ended_by_user_id, ended_at, end_reason,
             supersedes_id, snapshot, evidence, created_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(id)
    .bind(team_id)
    .bind(version_number)
    .bind(ledger_start_date)
    .bind(entry_ref_id)
    .bind(source)
    .bind(lifecycle_status)
    .bind(created_by)
    .bind(ended_by)
    .bind(ended_at.map(|t| t.naive_utc()))
    .bind(end_reason)
    .bind(supersedes_id)
    .bind(snapshot)
    .bind(evidence)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn imports_start_date_opening_entry_and_all_versions_idempotently() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_oe, cash_id, oe_id) =
        bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let ts = fixed_now().naive_utc();
    let t1 = Utc.with_ymd_and_hms(2026, 1, 2, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();

    // 1. Settings with ledger_start_date.
    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, ledger_start_date, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Posted opening journal entry and lines.
    let opening_id = next_id();
    let cash_line_id = next_id();
    let oe_line_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Opening balances as of 2026-01-01', 1, 0, 0, 'opening', $5, $6, $6, $6)",
    )
    .bind(opening_id)
    .bind(team_id)
    .bind(r_period)
    .bind(d(2026, 1, 1))
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES ($1, $2, $3, 50000, 0, 1, $4, $4), ($5, $2, $6, 0, 50000, 2, $4, $4)",
    )
    .bind(cash_line_id)
    .bind(opening_id)
    .bind(r_cash)
    .bind(ts)
    .bind(oe_line_id)
    .bind(r_oe)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Three versions: v1 (qbo_cutover, reset), v2 (csv_import, superseded), v3 (manual, active).
    let v1_rails_id = next_id();
    let v2_rails_id = next_id();
    let v3_rails_id = next_id();

    insert_rails_version(
        &db.pool,
        v1_rails_id,
        team_id,
        1,
        d(2025, 1, 1),
        None,
        "qbo_cutover",
        2, // reset
        Some(user_id),
        Some(user_id),
        Some(t1),
        Some("qbo_cutover_reset"),
        None,
        json!({ "lines": [] }),
        json!({ "cutover_batch": "b1" }),
    )
    .await;

    insert_rails_version(
        &db.pool,
        v2_rails_id,
        team_id,
        2,
        d(2026, 1, 1),
        Some(opening_id),
        "csv_import",
        1, // superseded
        Some(user_id),
        Some(user_id),
        Some(t2),
        Some("opening_balance_replaced"),
        Some(v1_rails_id),
        json!({
            "lines": [
                { "account_id": r_cash, "account_number": "1010", "account_name": "Cash", "debit_amount_minor": 40000, "credit_amount_minor": 0, "position": 1 }
            ]
        }),
        json!({}),
    )
    .await;

    insert_rails_version(
        &db.pool,
        v3_rails_id,
        team_id,
        3,
        d(2026, 1, 1),
        Some(opening_id),
        "manual",
        0, // active
        Some(user_id),
        None,
        None,
        None,
        Some(v2_rails_id),
        json!({
            "lines": [
                { "journal_line_reference_id": cash_line_id, "account_id": r_cash, "account_number": "1010", "account_name": "Cash", "debit_amount_minor": 50000, "credit_amount_minor": 0, "position": 1 },
                { "journal_line_reference_id": oe_line_id, "account_id": r_oe, "account_number": "3010", "account_name": "Opening Equity", "debit_amount_minor": 0, "credit_amount_minor": 50000, "position": 2 }
            ]
        }),
        json!({ "source_doc": "trial_balance.pdf" }),
    )
    .await;

    // Dry-run commits nothing.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert_eq!(dry.table(RAILS_TABLE_OPENING_BALANCE_VERSIONS).unwrap().imported, 3);
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        assert!(opening_balances::list_versions(&mut tx).await.unwrap().is_empty());
    }

    // Real import commits start date, opening entry, and all 3 versions cleanly.
    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    assert_eq!(report.table(RAILS_TABLE_BOOKS_SETTINGS).unwrap().imported, 1);
    assert_eq!(report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap().imported, 1);
    assert_eq!(report.table(RAILS_TABLE_OPENING_BALANCE_VERSIONS).unwrap().imported, 3);
    assert!(report.flagged.is_empty(), "unexpected flags: {:?}", report.flagged);

    // Inspect target database state.
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let st = settings::get(&mut tx, company_id).await.unwrap().unwrap();
        assert_eq!(st.ledger_start_date, Some(d(2026, 1, 1)));

        let entry = opening_balances::get_opening_entry(&mut tx).await.unwrap().unwrap();
        assert_eq!(entry.kind, EntryKind::Opening);
        assert_eq!(entry.entry_date, d(2026, 1, 1));

        let cash_line_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_LINES, cash_line_id)
            .await
            .unwrap()
            .unwrap();
        let oe_line_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_LINES, oe_line_id)
            .await
            .unwrap()
            .unwrap();

        let versions = opening_balances::list_versions(&mut tx).await.unwrap();
        assert_eq!(versions.len(), 3);

        // Newest first: v3, v2, v1.
        let v3 = &versions[0];
        let v2 = &versions[1];
        let v1 = &versions[2];

        assert_eq!(v1.version_number, 1);
        assert_eq!(v1.source, OpeningBalanceSource::QboCutover);
        assert_eq!(v1.lifecycle_status, VersionLifecycleStatus::Reset);
        assert_eq!(v1.end_reason.as_deref(), Some("qbo_cutover_reset"));
        assert!(v1.supersedes_id.is_none());

        assert_eq!(v2.version_number, 2);
        assert_eq!(v2.source, OpeningBalanceSource::CsvImport);
        assert_eq!(v2.lifecycle_status, VersionLifecycleStatus::Superseded);
        assert_eq!(v2.supersedes_id, Some(v1.id));
        assert_eq!(v2.journal_entry_reference_id, Some(entry.id));

        assert_eq!(v3.version_number, 3);
        assert_eq!(v3.source, OpeningBalanceSource::Manual);
        assert_eq!(v3.lifecycle_status, VersionLifecycleStatus::Active);
        assert_eq!(v3.supersedes_id, Some(v2.id));
        assert_eq!(v3.journal_entry_reference_id, Some(entry.id));
        assert_eq!(v3.evidence, json!({ "source_doc": "trial_balance.pdf" }));

        // Snapshot IDs were remapped to VisiBooks UUIDs.
        let snap_lines = v3.snapshot["lines"].as_array().unwrap();
        assert_eq!(snap_lines[0]["account_id"], cash_id.to_string());
        assert_eq!(snap_lines[0]["journal_line_reference_id"], cash_line_uuid.to_string());
        assert_eq!(snap_lines[1]["account_id"], oe_id.to_string());
        assert_eq!(snap_lines[1]["journal_line_reference_id"], oe_line_uuid.to_string());
    }

    // Re-running is idempotent: 0 imported, 0 updated, 3 skipped.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun_v = rerun.table(RAILS_TABLE_OPENING_BALANCE_VERSIONS).unwrap();
    assert_eq!(rerun_v.imported, 0);
    assert_eq!(rerun_v.updated, 0);
    assert_eq!(rerun_v.skipped, 3);

    // Incremental update: v3 becomes superseded in Rails and v4 becomes active.
    let t3 = Utc.with_ymd_and_hms(2026, 1, 10, 10, 0, 0).unwrap();
    sqlx::query(
        "UPDATE rails.books_opening_balance_versions
         SET lifecycle_status = 1, ended_at = $2, ended_by_user_id = $3, end_reason = 'opening_balance_replaced'
         WHERE id = $1",
    )
    .bind(v3_rails_id)
    .bind(t3.naive_utc())
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();
    insert_rails_version(
        &db.pool,
        next_id(),
        team_id,
        4,
        d(2026, 1, 1),
        None,
        "manual",
        0,
        Some(user_id),
        None,
        None,
        None,
        Some(v3_rails_id),
        json!({ "lines": [] }),
        json!({}),
    )
    .await;

    let rerun2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun2_v = rerun2.table(RAILS_TABLE_OPENING_BALANCE_VERSIONS).unwrap();
    assert_eq!(rerun2_v.imported, 1);
    assert_eq!(rerun2_v.updated, 1);
    assert_eq!(rerun2_v.skipped, 2);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let active = opening_balances::get_active_version(&mut tx).await.unwrap().unwrap();
    assert_eq!(active.version_number, 4);
}

#[tokio::test]
async fn flags_bad_version_rows_without_aborting_import() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, _, _, _, _, _) = bootstrap_company_with_period_and_accounts(&db, team_id).await;

    // 1. Unknown source -> skipped + flagged.
    insert_rails_version(
        &db.pool,
        next_id(),
        team_id,
        1,
        d(2026, 1, 1),
        None,
        "magic_import",
        0,
        Some(user_id),
        None,
        None,
        None,
        None,
        json!({ "lines": [] }),
        json!({}),
    )
    .await;

    // 2. Unknown lifecycle_status -> skipped + flagged.
    insert_rails_version(
        &db.pool,
        next_id(),
        team_id,
        2,
        d(2026, 1, 1),
        None,
        "manual",
        99,
        Some(user_id),
        None,
        None,
        None,
        None,
        json!({ "lines": [] }),
        json!({}),
    )
    .await;

    // 3. Valid active version with missing creator and unmapped entry ref -> imported with soft flags.
    insert_rails_version(
        &db.pool,
        next_id(),
        team_id,
        3,
        d(2026, 1, 1),
        Some(999_999),
        "legacy",
        0,
        Some(888_888),
        None,
        None,
        None,
        None,
        json!({ "lines": [] }),
        json!({}),
    )
    .await;

    // 4. Duplicate active version -> DB unique index caught in savepoint, skipped + flagged without aborting!
    insert_rails_version(
        &db.pool,
        next_id(),
        team_id,
        4,
        d(2026, 1, 1),
        None,
        "manual",
        0,
        Some(user_id),
        None,
        None,
        None,
        None,
        json!({ "lines": [] }),
        json!({}),
    )
    .await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl = report.table(RAILS_TABLE_OPENING_BALANCE_VERSIONS).unwrap();
    assert_eq!(tbl.imported, 1);
    assert_eq!(tbl.skipped, 3);

    let flag_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_OPENING_BALANCE_VERSIONS)
        .map(|f| f.code.as_str())
        .collect();
    assert!(flag_codes.contains(&"unknown_source"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"unknown_lifecycle_status"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"missing_created_by"), "{flag_codes:?}");
    assert!(
        flag_codes.contains(&"unmapped_journal_entry_reference"),
        "{flag_codes:?}"
    );
    assert!(flag_codes.contains(&"insert_failed"), "{flag_codes:?}");

    let mut tx = db.store.begin(company_id).await.unwrap();
    let active = opening_balances::get_active_version(&mut tx).await.unwrap().unwrap();
    assert_eq!(active.version_number, 3);
    assert_eq!(active.source, OpeningBalanceSource::Legacy);
}
