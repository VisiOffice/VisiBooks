//! Integration tests for importing Rails `books_accounts` and `books_periods`,
//! plus an end-to-end import using `default_importers()` that imports accounts,
//! periods, and posted journal entries and verifies the resulting trial balance.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, CashFlowCategory, NormalBalance};
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::period::PeriodStatus;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import, run_import_on_pools};
use visibooks_store::{Store, accounts, import, periods, reports};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(7000);

fn next_rails_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 1, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_ap_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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

fn opts(db: &TestDb, rails_company_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id,
        dry_run,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        now: fixed_now(),
    }
}

async fn insert_team(pool: &PgPool, id: i64, name: &str) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(format!("team-{id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_user_with_membership(pool: &PgPool, team_id: i64, email: &str) -> i64 {
    let user_id = next_rails_id();
    let membership_id = next_rails_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Test Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(email)
    .bind(format!("user-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    user_id
}

struct RailsAccountRow<'a> {
    id: i64,
    team_id: i64,
    number: &'a str,
    name: &'a str,
    account_type: i32,
    sub_type: Option<&'a str>,
    normal_balance: i32,
    active: bool,
    cash_flow_category: Option<&'a str>,
    is_1099_reportable: bool,
    parent_id: Option<i64>,
    counterparty_entity_id: Option<i64>,
    faces_owner: bool,
}

async fn insert_account(pool: &PgPool, a: RailsAccountRow<'_>) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_accounts (
             id, owner_type, owner_id, number, name, account_type, sub_type,
             normal_balance, active, cash_flow_category, is_1099_reportable,
             parent_id, counterparty_entity_id, faces_owner, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, $4, $5, $6,
             $7, $8, $9, $10,
             $11, $12, $13, $14, $14
         )",
    )
    .bind(a.id)
    .bind(a.team_id)
    .bind(a.number)
    .bind(a.name)
    .bind(a.account_type)
    .bind(a.sub_type)
    .bind(a.normal_balance)
    .bind(a.active)
    .bind(a.cash_flow_category)
    .bind(a.is_1099_reportable)
    .bind(a.parent_id)
    .bind(a.counterparty_entity_id)
    .bind(a.faces_owner)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_period(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    name: &str,
    start: NaiveDate,
    end: NaiveDate,
    status: i32,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_periods (
             id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(team_id)
    .bind(name)
    .bind(start)
    .bind(end)
    .bind(status)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_journal_entry(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    period_id: i64,
    entry_date: NaiveDate,
    memo: &str,
    status: i32,
    created_by: Option<i64>,
) {
    let ts = fixed_now().naive_utc();
    let posted_at = (status != 0).then_some(ts);
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status,
             entry_type, source, kind, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, 0, 0, 'normal', $7, $8, $9, $9)",
    )
    .bind(id)
    .bind(team_id)
    .bind(period_id)
    .bind(entry_date)
    .bind(memo)
    .bind(status)
    .bind(created_by)
    .bind(posted_at)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_journal_line(
    pool: &PgPool,
    id: i64,
    entry_id: i64,
    account_id: i64,
    debit: i64,
    credit: i64,
    position: i32,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
             position, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(entry_id)
    .bind(account_id)
    .bind(debit)
    .bind(credit)
    .bind(position)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn accounts_importer_imports_all_columns_child_before_parent_tags_and_reruns() {
    let Some(db) = setup_db().await else { return };

    // Import a sibling counterparty company first so counterparty_entity_id resolves.
    let sibling_team_id = next_rails_id();
    insert_team(&db.pool, sibling_team_id, "Sibling Holdings LLC").await;
    insert_user_with_membership(&db.pool, sibling_team_id, "sibling@example.test").await;
    let sibling_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db, sibling_team_id, false),
        default_importers(),
    )
    .await
    .unwrap();

    // A second counterparty company not imported yet.
    let later_team_id = next_rails_id();
    insert_team(&db.pool, later_team_id, "Later Subsidiary LLC").await;
    insert_user_with_membership(&db.pool, later_team_id, "later@example.test").await;

    let team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Operating Co").await;
    insert_user_with_membership(&db.pool, team_id, "ops@example.test").await;

    // Deliberately assign LOWER Rails IDs to children than their parents so
    // `ORDER BY id` reads child -> parent -> grandparent.
    let child_bank_id = next_rails_id();
    let parent_cash_id = next_rails_id();
    let grand_assets_id = next_rails_id();
    let contra_asset_id = next_rails_id();
    let ap_id = next_rails_id();
    let draws_id = next_rails_id();
    let revenue_id = next_rails_id();
    let contractor_1099_id = next_rails_id();
    let ic_sibling_id = next_rails_id();
    let ic_later_id = next_rails_id();
    let faces_owner_id = next_rails_id();

    assert!(child_bank_id < parent_cash_id && parent_cash_id < grand_assets_id);

    // Child before parent before grandparent
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: child_bank_id,
            team_id,
            number: "1010",
            name: "Operating Checking",
            account_type: 0, // asset
            sub_type: Some("bank"),
            normal_balance: 0, // debit
            active: true,
            cash_flow_category: Some("operating"),
            is_1099_reportable: false,
            parent_id: Some(parent_cash_id),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: parent_cash_id,
            team_id,
            number: "1005",
            name: "Cash & Bank",
            account_type: 0,
            sub_type: Some("cash"),
            normal_balance: 0,
            active: true,
            cash_flow_category: Some(""), // blank normalizes to None without flag
            is_1099_reportable: false,
            parent_id: Some(grand_assets_id),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: grand_assets_id,
            team_id,
            number: "1000",
            name: "Current Assets",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Contra asset: asset with explicit credit normal_balance, inactive, investing cash flow
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: contra_asset_id,
            team_id,
            number: "1590",
            name: "Accumulated Depreciation",
            account_type: 0, // asset
            sub_type: Some("contra_asset"),
            normal_balance: 1, // credit override preserved
            active: false,
            cash_flow_category: Some("investing"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Liability (AP control account)
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: ap_id,
            team_id,
            number: "2000",
            name: "Accounts Payable",
            account_type: 1, // liability
            sub_type: Some("accounts_payable"),
            normal_balance: 1, // credit
            active: true,
            cash_flow_category: Some("operating"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Equity with debit normal_balance override (owner draws) + financing cash flow
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: draws_id,
            team_id,
            number: "3200",
            name: "Owner Draws",
            account_type: 2, // equity
            sub_type: Some("draws"),
            normal_balance: 0, // debit override preserved
            active: true,
            cash_flow_category: Some("financing"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Revenue
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: revenue_id,
            team_id,
            number: "4000",
            name: "Service Revenue",
            account_type: 3, // revenue
            sub_type: Some("income"),
            normal_balance: 1, // credit
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Expense with 1099 reportable tag
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: contractor_1099_id,
            team_id,
            number: "5100",
            name: "Contractors",
            account_type: 4, // expense
            sub_type: Some("professional_fees"),
            normal_balance: 0, // debit
            active: true,
            cash_flow_category: Some("operating"),
            is_1099_reportable: true,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Intercompany facing already-imported sibling company
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: ic_sibling_id,
            team_id,
            number: "1310",
            name: "Due from Sibling Holdings",
            account_type: 0,
            sub_type: Some("other_asset"),
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: Some(sibling_team_id),
            faces_owner: false,
        },
    )
    .await;
    // Intercompany facing not-yet-imported company (flagged on first run, resolves on rerun)
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: ic_later_id,
            team_id,
            number: "1320",
            name: "Due from Later Subsidiary",
            account_type: 0,
            sub_type: Some("other_asset"),
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: Some(later_team_id),
            faces_owner: false,
        },
    )
    .await;
    // Intercompany facing owner personally
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: faces_owner_id,
            team_id,
            number: "2400",
            name: "Due to Owner",
            account_type: 1,
            sub_type: Some("other_liability"),
            normal_balance: 1,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: true,
        },
    )
    .await;

    // Dry run rolls back cleanly.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert_eq!(dry.table("books_accounts").unwrap().imported, 11);

    // Real import.
    let first = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let acct_table = first.table("books_accounts").unwrap();
    assert_eq!(acct_table.imported, 11);
    assert_eq!(acct_table.updated, 0);
    assert_eq!(acct_table.skipped, 0);
    assert_eq!(acct_table.flagged, 1);
    assert!(
        first.flagged.iter().any(|f| f.table == "books_accounts"
            && f.rails_id == ic_later_id
            && f.code == "unmapped_counterparty_company"),
        "expected unmapped_counterparty_company flag, got {:?}",
        first.flagged
    );

    // Inspect target DB rows.
    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let child_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", child_bank_id)
        .await
        .unwrap()
        .unwrap();
    let parent_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", parent_cash_id)
        .await
        .unwrap()
        .unwrap();
    let grand_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", grand_assets_id)
        .await
        .unwrap()
        .unwrap();
    let contra_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", contra_asset_id)
        .await
        .unwrap()
        .unwrap();
    let draws_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", draws_id)
        .await
        .unwrap()
        .unwrap();
    let contractor_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", contractor_1099_id)
        .await
        .unwrap()
        .unwrap();
    let ic_sibling_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", ic_sibling_id)
        .await
        .unwrap()
        .unwrap();
    let ic_later_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", ic_later_id)
        .await
        .unwrap()
        .unwrap();
    let faces_owner_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", faces_owner_id)
        .await
        .unwrap()
        .unwrap();

    let child = accounts::get_by_id(&mut tx, child_uuid).await.unwrap().unwrap();
    assert_eq!(child.number, "1010");
    assert_eq!(child.name, "Operating Checking");
    assert_eq!(child.account_type, AccountType::Asset);
    assert_eq!(child.sub_type, Some(AccountSubType::Bank));
    assert_eq!(child.normal_balance, NormalBalance::Debit);
    assert!(child.active);
    assert_eq!(child.cash_flow_category, Some(CashFlowCategory::Operating));
    assert_eq!(child.parent_id, Some(parent_uuid));

    let parent = accounts::get_by_id(&mut tx, parent_uuid).await.unwrap().unwrap();
    assert_eq!(parent.parent_id, Some(grand_uuid));
    assert_eq!(parent.cash_flow_category, None);

    let contra = accounts::get_by_id(&mut tx, contra_uuid).await.unwrap().unwrap();
    assert_eq!(contra.account_type, AccountType::Asset);
    assert_eq!(contra.sub_type, Some(AccountSubType::ContraAsset));
    assert_eq!(contra.normal_balance, NormalBalance::Credit);
    assert!(!contra.active);
    assert_eq!(contra.cash_flow_category, Some(CashFlowCategory::Investing));

    let draws = accounts::get_by_id(&mut tx, draws_uuid).await.unwrap().unwrap();
    assert_eq!(draws.account_type, AccountType::Equity);
    assert_eq!(draws.normal_balance, NormalBalance::Debit);
    assert_eq!(draws.cash_flow_category, Some(CashFlowCategory::Financing));

    let contractor = accounts::get_by_id(&mut tx, contractor_uuid).await.unwrap().unwrap();
    assert!(contractor.is_1099_reportable);
    assert_eq!(contractor.sub_type, Some(AccountSubType::ProfessionalFees));

    let ic_sibling = accounts::get_by_id(&mut tx, ic_sibling_uuid).await.unwrap().unwrap();
    assert_eq!(ic_sibling.counterparty_company_id, Some(sibling_report.company_id));
    assert!(!ic_sibling.faces_owner);

    let ic_later = accounts::get_by_id(&mut tx, ic_later_uuid).await.unwrap().unwrap();
    assert_eq!(ic_later.counterparty_company_id, None);

    let faces_owner = accounts::get_by_id(&mut tx, faces_owner_uuid).await.unwrap().unwrap();
    assert!(faces_owner.faces_owner);
    assert_eq!(faces_owner.counterparty_company_id, None);
    tx.rollback().await.unwrap();

    // Unchanged rerun is completely idempotent.
    let second = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t2 = second.table("books_accounts").unwrap();
    assert_eq!(t2.imported, 0);
    assert_eq!(t2.updated, 0);
    assert_eq!(t2.skipped, 11);

    // Import the second counterparty company, reparent child_bank directly to
    // grand_assets, and rename contractor account; rerun updates in place.
    let later_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db, later_team_id, false),
        default_importers(),
    )
    .await
    .unwrap();

    sqlx::query("UPDATE rails.books_accounts SET parent_id = $2 WHERE id = $1")
        .bind(child_bank_id)
        .bind(grand_assets_id)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.books_accounts SET name = 'Independent Contractors' WHERE id = $1")
        .bind(contractor_1099_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t3 = third.table("books_accounts").unwrap();
    assert_eq!(t3.imported, 0);
    assert_eq!(t3.updated, 3); // child_bank reparented, contractor renamed, ic_later linked
    assert_eq!(t3.skipped, 8);
    assert_eq!(t3.flagged, 0);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    assert_eq!(
        accounts::get_by_id(&mut tx, child_uuid)
            .await
            .unwrap()
            .unwrap()
            .parent_id,
        Some(grand_uuid)
    );
    assert_eq!(
        accounts::get_by_id(&mut tx, contractor_uuid)
            .await
            .unwrap()
            .unwrap()
            .name,
        "Independent Contractors"
    );
    assert_eq!(
        accounts::get_by_id(&mut tx, ic_later_uuid)
            .await
            .unwrap()
            .unwrap()
            .counterparty_company_id,
        Some(later_report.company_id)
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn accounts_importer_flags_unmappable_and_invalid_rows_without_aborting() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Messy Chart Co").await;
    insert_user_with_membership(&db.pool, team_id, "messy@example.test").await;

    // Valid AP control account so a second AP triggers duplicate_accounts_payable.
    let valid_ap = next_rails_id();
    let dup_ap = next_rails_id();
    let dup_number = next_rails_id();
    let bad_type = next_rails_id();
    let bad_normal = next_rails_id();
    let blank_num = next_rails_id();
    let blank_name = next_rails_id();
    let bad_sub_type = next_rails_id();
    let mismatched_sub_type = next_rails_id();
    let bad_cash_flow = next_rails_id();
    let ic_conflict = next_rails_id();
    let ic_self = next_rails_id();
    let self_parent = next_rails_id();
    let missing_parent = next_rails_id();
    let cyc_a = next_rails_id();
    let cyc_b = next_rails_id();
    let cyc_tail = next_rails_id();

    insert_account(
        &db.pool,
        RailsAccountRow {
            id: valid_ap,
            team_id,
            number: "2000",
            name: "Accounts Payable",
            account_type: 1,
            sub_type: Some("accounts_payable"),
            normal_balance: 1,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: dup_ap,
            team_id,
            number: "2001",
            name: "Second AP",
            account_type: 1,
            sub_type: Some("accounts_payable"),
            normal_balance: 1,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: dup_number,
            team_id,
            number: "2000",
            name: "Duplicate Number",
            account_type: 1,
            sub_type: None,
            normal_balance: 1,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: bad_type,
            team_id,
            number: "9001",
            name: "Unknown Type",
            account_type: 99,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: bad_normal,
            team_id,
            number: "9002",
            name: "Unknown Normal Balance",
            account_type: 0,
            sub_type: None,
            normal_balance: 42,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: blank_num,
            team_id,
            number: "   ",
            name: "Blank Number",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: blank_name,
            team_id,
            number: "9003",
            name: "   ",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: bad_sub_type,
            team_id,
            number: "1010",
            name: "Unknown Sub Type",
            account_type: 0,
            sub_type: Some("crypto_vault"),
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: mismatched_sub_type,
            team_id,
            number: "1020",
            name: "Mismatched Sub Type",
            account_type: 0,        // asset
            sub_type: Some("cogs"), // expense-only sub_type
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: bad_cash_flow,
            team_id,
            number: "1030",
            name: "Bad Cash Flow",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: Some("speculative"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: ic_conflict,
            team_id,
            number: "1040",
            name: "Intercompany Conflict",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: Some(999_999),
            faces_owner: true,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: ic_self,
            team_id,
            number: "1050",
            name: "Intercompany Self",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: Some(team_id),
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: self_parent,
            team_id,
            number: "1060",
            name: "Self Parent",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: Some(self_parent),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: missing_parent,
            team_id,
            number: "1070",
            name: "Missing Parent",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: Some(bad_type), // points to a skipped row
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    // Parent cycle: cyc_a -> cyc_b -> cyc_a, with cyc_tail -> cyc_a
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: cyc_a,
            team_id,
            number: "1080",
            name: "Cycle A",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: Some(cyc_b),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: cyc_b,
            team_id,
            number: "1081",
            name: "Cycle B",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: Some(cyc_a),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: cyc_tail,
            team_id,
            number: "1082",
            name: "Cycle Tail",
            account_type: 0,
            sub_type: None,
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: Some(cyc_a),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();

    // 6 skipped (dup_ap, dup_number, bad_type, bad_normal, blank_num, blank_name), 11 imported.
    let tbl = report.table("books_accounts").unwrap();
    assert_eq!(tbl.imported, 11);
    assert_eq!(tbl.skipped, 6);

    let flag_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == "books_accounts")
        .map(|f| f.code.as_str())
        .collect();
    for expected in [
        "duplicate_accounts_payable",
        "duplicate_number",
        "unknown_account_type",
        "unknown_normal_balance",
        "invalid_number",
        "invalid_name",
        "unknown_sub_type",
        "invalid_sub_type",
        "unknown_cash_flow_category",
        "intercompany_conflict",
        "intercompany_self",
        "self_parent",
        "missing_parent",
        "parent_cycle",
    ] {
        assert!(
            flag_codes.contains(&expected),
            "missing flag {expected:?} in {flag_codes:?}"
        );
    }

    // Verify cycle nodes were cleared while cyc_tail remains attached to cyc_a.
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let cyc_a_uuid = import::lookup_id(&mut tx, report.company_id, "books_accounts", cyc_a)
        .await
        .unwrap()
        .unwrap();
    let cyc_b_uuid = import::lookup_id(&mut tx, report.company_id, "books_accounts", cyc_b)
        .await
        .unwrap()
        .unwrap();
    let cyc_tail_uuid = import::lookup_id(&mut tx, report.company_id, "books_accounts", cyc_tail)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        accounts::get_by_id(&mut tx, cyc_a_uuid)
            .await
            .unwrap()
            .unwrap()
            .parent_id,
        None
    );
    assert_eq!(
        accounts::get_by_id(&mut tx, cyc_b_uuid)
            .await
            .unwrap()
            .unwrap()
            .parent_id,
        None
    );
    assert_eq!(
        accounts::get_by_id(&mut tx, cyc_tail_uuid)
            .await
            .unwrap()
            .unwrap()
            .parent_id,
        Some(cyc_a_uuid)
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn periods_importer_handles_open_closed_locked_reruns_and_flags_bad_rows() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Periods Test Co").await;
    insert_user_with_membership(&db.pool, team_id, "periods@example.test").await;

    let locked_jan = next_rails_id();
    let closed_feb = next_rails_id();
    let open_mar = next_rails_id();
    let bad_status = next_rails_id();
    let bad_name = next_rails_id();
    let bad_range = next_rails_id();
    let overlapping = next_rails_id();

    insert_period(
        &db.pool,
        locked_jan,
        team_id,
        "January 2026",
        d(2026, 1, 1),
        d(2026, 1, 31),
        2,
    )
    .await;
    insert_period(
        &db.pool,
        closed_feb,
        team_id,
        "February 2026",
        d(2026, 2, 1),
        d(2026, 2, 28),
        1,
    )
    .await;
    insert_period(
        &db.pool,
        open_mar,
        team_id,
        "March 2026",
        d(2026, 3, 1),
        d(2026, 3, 31),
        0,
    )
    .await;
    insert_period(
        &db.pool,
        bad_status,
        team_id,
        "April 2026",
        d(2026, 4, 1),
        d(2026, 4, 30),
        99,
    )
    .await;
    insert_period(&db.pool, bad_name, team_id, "   ", d(2026, 5, 1), d(2026, 5, 31), 0).await;
    insert_period(
        &db.pool,
        bad_range,
        team_id,
        "Inverted",
        d(2026, 6, 30),
        d(2026, 6, 1),
        0,
    )
    .await;
    // Overlaps March 2026
    insert_period(
        &db.pool,
        overlapping,
        team_id,
        "Mid March",
        d(2026, 3, 15),
        d(2026, 4, 15),
        0,
    )
    .await;

    // Dry run does not persist.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert_eq!(dry.table("books_periods").unwrap().imported, 3);

    // Real import.
    let first = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl = first.table("books_periods").unwrap();
    assert_eq!(tbl.imported, 3);
    assert_eq!(tbl.updated, 0);
    assert_eq!(tbl.skipped, 4);

    let flag_codes: Vec<&str> = first
        .flagged
        .iter()
        .filter(|f| f.table == "books_periods")
        .map(|f| f.code.as_str())
        .collect();
    for expected in [
        "locked_status_mapped_to_closed",
        "unknown_status",
        "invalid_name",
        "invalid_date_range",
        "overlapping_period",
    ] {
        assert!(
            flag_codes.contains(&expected),
            "missing flag {expected:?} in {flag_codes:?}"
        );
    }

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let imported = periods::list(&mut tx, None).await.unwrap();
    assert_eq!(imported.len(), 3);
    assert_eq!(imported[0].name, "January 2026");
    assert_eq!(imported[0].status, PeriodStatus::Closed);
    assert_eq!(imported[1].name, "February 2026");
    assert_eq!(imported[1].status, PeriodStatus::Closed);
    assert_eq!(imported[2].name, "March 2026");
    assert_eq!(imported[2].status, PeriodStatus::Open);

    let mar_uuid = import::lookup_id(&mut tx, first.company_id, "books_periods", open_mar)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mar_uuid, imported[2].id);
    tx.rollback().await.unwrap();

    // Rerun is idempotent.
    let second = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t2 = second.table("books_periods").unwrap();
    assert_eq!(t2.imported, 0);
    assert_eq!(t2.updated, 0);
    assert_eq!(t2.skipped, 7); // 3 unchanged + 4 bad rows

    // Mutate March 2026 -> closed + renamed, rerun updates in place preserving UUID.
    sqlx::query("UPDATE rails.books_periods SET name = 'Mar 2026 (Closed)', status = 1 WHERE id = $1")
        .bind(open_mar)
        .execute(&db.pool)
        .await
        .unwrap();
    let third = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    assert_eq!(third.table("books_periods").unwrap().updated, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let mar_after = periods::get(&mut tx, mar_uuid).await.unwrap().unwrap();
    assert_eq!(mar_after.name, "Mar 2026 (Closed)");
    assert_eq!(mar_after.status, PeriodStatus::Closed);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn end_to_end_default_importers_imports_ledger_and_trial_balance_ties() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Full Ledger Co").await;
    let owner_uid = insert_user_with_membership(&db.pool, team_id, "owner@full-ledger.test").await;

    // Accounts (with child checking account inserted with lower id than its parent).
    let checking_id = next_rails_id();
    let cash_parent_id = next_rails_id();
    let equity_id = next_rails_id();
    let revenue_id = next_rails_id();
    let rent_inactive_id = next_rails_id();

    insert_account(
        &db.pool,
        RailsAccountRow {
            id: checking_id,
            team_id,
            number: "1010",
            name: "Main Checking",
            account_type: 0, // asset
            sub_type: Some("bank"),
            normal_balance: 0, // debit
            active: true,
            cash_flow_category: Some("operating"),
            is_1099_reportable: false,
            parent_id: Some(cash_parent_id),
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: cash_parent_id,
            team_id,
            number: "1000",
            name: "Cash",
            account_type: 0,
            sub_type: Some("cash"),
            normal_balance: 0,
            active: true,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: equity_id,
            team_id,
            number: "3000",
            name: "Owner's Equity",
            account_type: 2, // equity
            sub_type: Some("owners_equity"),
            normal_balance: 1, // credit
            active: true,
            cash_flow_category: Some("financing"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: revenue_id,
            team_id,
            number: "4000",
            name: "Consulting Revenue",
            account_type: 3, // revenue
            sub_type: Some("income"),
            normal_balance: 1, // credit
            active: true,
            cash_flow_category: Some("operating"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;
    insert_account(
        &db.pool,
        RailsAccountRow {
            id: rent_inactive_id,
            team_id,
            number: "5200",
            name: "Legacy Office Rent",
            account_type: 4, // expense
            sub_type: Some("rent"),
            normal_balance: 0, // debit
            active: false,     // inactive account with historical posted activity
            cash_flow_category: Some("operating"),
            is_1099_reportable: false,
            parent_id: None,
            counterparty_entity_id: None,
            faces_owner: false,
        },
    )
    .await;

    // One closed period (Jan 2026) and one open period (Feb 2026).
    let jan_period = next_rails_id();
    let feb_period = next_rails_id();
    insert_period(
        &db.pool,
        jan_period,
        team_id,
        "January 2026",
        d(2026, 1, 1),
        d(2026, 1, 31),
        1,
    )
    .await;
    insert_period(
        &db.pool,
        feb_period,
        team_id,
        "February 2026",
        d(2026, 2, 1),
        d(2026, 2, 28),
        0,
    )
    .await;

    // Posted entry 1 (in closed Jan period): Owner contribution $10,000.00
    let je_funding = next_rails_id();
    insert_journal_entry(
        &db.pool,
        je_funding,
        team_id,
        jan_period,
        d(2026, 1, 5),
        "Initial owner contribution",
        1, // posted
        Some(owner_uid),
    )
    .await;
    insert_journal_line(&db.pool, next_rails_id(), je_funding, checking_id, 1_000_000, 0, 1).await;
    insert_journal_line(&db.pool, next_rails_id(), je_funding, equity_id, 0, 1_000_000, 2).await;

    // Posted entry 2 (in open Feb period): Revenue $2,500.00, Rent $750.00, net cash $1,750.00
    let je_ops = next_rails_id();
    insert_journal_entry(
        &db.pool,
        je_ops,
        team_id,
        feb_period,
        d(2026, 2, 14),
        "Consulting invoice settled net of rent",
        1, // posted
        Some(owner_uid),
    )
    .await;
    insert_journal_line(&db.pool, next_rails_id(), je_ops, checking_id, 175_000, 0, 1).await;
    insert_journal_line(&db.pool, next_rails_id(), je_ops, rent_inactive_id, 75_000, 0, 2).await;
    insert_journal_line(&db.pool, next_rails_id(), je_ops, revenue_id, 0, 250_000, 3).await;

    // Draft entry (must be imported, but excluded from trial balance).
    let je_draft = next_rails_id();
    insert_journal_entry(
        &db.pool,
        je_draft,
        team_id,
        feb_period,
        d(2026, 2, 20),
        "Unposted draft",
        0, // draft
        Some(owner_uid),
    )
    .await;
    insert_journal_line(&db.pool, next_rails_id(), je_draft, checking_id, 50_000, 0, 1).await;
    insert_journal_line(&db.pool, next_rails_id(), je_draft, revenue_id, 0, 50_000, 2).await;

    // Run the real default_importers() pipeline via run_import().
    let report = run_import(&opts(&db, team_id, false)).await.unwrap();

    assert_eq!(report.table("books_accounts").unwrap().imported, 5);
    assert_eq!(report.table("books_periods").unwrap().imported, 2);
    assert_eq!(report.table("books_journal_entries").unwrap().imported, 3);
    assert!(
        report.flagged.is_empty(),
        "expected zero flags in clean end-to-end import, got {:?}",
        report.flagged
    );

    // Compute trial balance over the imported VisiBooks ledger and assert it ties.
    let as_of = d(2026, 2, 28);
    let mut tx = db.store.begin(report.company_id).await.unwrap();

    let imported_accounts = accounts::list(&mut tx, None, None).await.unwrap();
    assert_eq!(imported_accounts.len(), 5);
    let tb_accounts: Vec<TrialBalanceAccount> = imported_accounts
        .iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();

    let posted_lines = reports::posted_lines_as_of(&mut tx, as_of, None).await.unwrap();
    let tb = ledger::trial_balance(&posted_lines, &tb_accounts, as_of).unwrap();

    assert!(tb.in_balance, "trial balance should tie: {tb:?}");
    assert_eq!(tb.difference, Cents::ZERO);
    // $10,000.00 + $2,500.00 = $12,500.00 (1,250,000 cents); draft excluded.
    assert_eq!(tb.total_debits, Cents(1_250_000));
    assert_eq!(tb.total_credits, Cents(1_250_000));
    assert_eq!(tb.accounts.len(), 4); // checking, equity, revenue, inactive rent (cash parent has 0 lines)

    let checking_uuid = import::lookup_id(&mut tx, report.company_id, "books_accounts", checking_id)
        .await
        .unwrap()
        .unwrap();
    let rent_uuid = import::lookup_id(&mut tx, report.company_id, "books_accounts", rent_inactive_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tb.account(checking_uuid).unwrap().debit_total, Cents(1_175_000));
    assert_eq!(tb.account(rent_uuid).unwrap().debit_total, Cents(75_000));
    tx.rollback().await.unwrap();

    // Rerunning the full pipeline is idempotent.
    let rerun = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(rerun.totals.imported, 0);
    assert_eq!(rerun.totals.updated, 0);
    assert!(rerun.flagged.is_empty());
}
