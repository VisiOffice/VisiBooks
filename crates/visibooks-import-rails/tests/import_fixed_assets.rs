//! Integration tests for importing Rails `books_fixed_assets` and their posted
//! depreciation history (`books_scheduled_entries`) via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::fixed_asset::{
    AcquisitionSource, AssetCategory, AssetEventType, AssetStatus, DepreciationMethod,
};
use visibooks_import_rails::importers::fixed_assets::{
    RAILS_TABLE_ASSET_EVENTS, RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS, RAILS_TABLE_FIXED_ASSETS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, fixed_assets, import, settings as store_settings};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_fa_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            role integer NOT NULL,
            books_role varchar,
            books_scopes text[],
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
        "CREATE TABLE IF NOT EXISTS rails.books_contacts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            contact_type integer NOT NULL DEFAULT 0,
            email varchar,
            email_recipients text[] DEFAULT '{}'::text[],
            phone varchar,
            billing_address jsonb DEFAULT '{}'::jsonb,
            tax_id text,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            external_source varchar,
            external_id varchar,
            archived_at timestamp,
            vendor_settings jsonb NOT NULL DEFAULT '{}'::jsonb,
            ap_owner varchar NOT NULL DEFAULT 'visibooks',
            insurance_required boolean NOT NULL DEFAULT false,
            insurance_status integer NOT NULL DEFAULT 0,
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
            csv_upload_id bigint,
            created_by_user_id bigint,
            reversal_of_id bigint,
            reversed_by_id bigint,
            adjusts_entry_id bigint,
            adjustment_reason text,
            edit_revision bigint NOT NULL DEFAULT 0,
            posted_at timestamp,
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
            position integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_loans (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            lender_name varchar,
            direction integer NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 0,
            day_count_convention integer NOT NULL DEFAULT 0,
            principal_minor bigint NOT NULL,
            annual_rate_bps integer NOT NULL,
            term_months integer NOT NULL,
            interest_only_months integer NOT NULL DEFAULT 0,
            amortization_months integer,
            origination_date date NOT NULL,
            first_payment_date date NOT NULL,
            payment_minor bigint,
            original_amount_minor bigint,
            stub_interest_minor bigint,
            stub_interest_date date,
            payment_override_minor bigint,
            checkpoint_date date,
            monthly_escrow_minor bigint,
            escrow_checkpoint_minor bigint,
            liability_account_id bigint NOT NULL,
            interest_account_id bigint NOT NULL,
            cash_account_id bigint NOT NULL,
            escrow_account_id bigint,
            notes text,
            activated_at timestamp,
            schedule_generated_at timestamp,
            schedule_version integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_recurring_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            created_by_user_id bigint,
            name varchar NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            frequency integer NOT NULL DEFAULT 0,
            posting_day integer NOT NULL DEFAULT 1,
            start_date date NOT NULL,
            end_date date,
            entry_type varchar NOT NULL DEFAULT 'standard',
            schedule_horizon_months integer NOT NULL DEFAULT 12,
            source varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_scheduled_entries (
            id bigint PRIMARY KEY,
            recurring_journal_entry_id bigint NOT NULL,
            journal_entry_id bigint,
            rule_version_id bigint,
            scheduled_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_fixed_assets (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            asset_number varchar NOT NULL,
            name varchar NOT NULL,
            description text,
            status integer NOT NULL DEFAULT 0,
            category integer NOT NULL DEFAULT 0,
            acquisition_source integer NOT NULL DEFAULT 0,
            cost_minor bigint NOT NULL,
            salvage_value_minor bigint NOT NULL DEFAULT 0,
            life_months integer,
            depreciation_method integer NOT NULL DEFAULT 0,
            placed_in_service_date date,
            depreciation_start_date date,
            depreciation_end_date date,
            last_depreciation_posted_on date,
            asset_account_id bigint NOT NULL,
            accum_depr_account_id bigint,
            expense_account_id bigint,
            gain_loss_account_id bigint,
            in_service_journal_entry_id bigint,
            disposal_journal_entry_id bigint,
            recurring_journal_entry_id bigint,
            disposal_date date,
            disposal_method integer,
            disposal_proceeds_minor bigint,
            opening_accum_depreciation_minor bigint,
            opening_date date,
            capitalization_confirmed_at timestamp,
            activated_at timestamp,
            serial_number varchar,
            location varchar,
            assigned_to varchar,
            vendor_contact_id bigint,
            warranty_start date,
            warranty_end date,
            insurance_policy_number varchar,
            loan_id bigint,
            parent_asset_id bigint,
            purchase_bill_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_asset_events (
            id bigint PRIMARY KEY,
            fixed_asset_id bigint NOT NULL,
            event_type integer NOT NULL,
            event_date date NOT NULL,
            cost_minor bigint,
            vendor_contact_id bigint,
            journal_entry_id bigint,
            location varchar,
            notes text,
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
            default_gain_loss_account_id bigint,
            inbox_token text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

async fn insert_account(
    pool: &PgPool,
    team_id: i64,
    number: &str,
    name: &str,
    account_type: i32,
    sub_type: Option<&str>,
    normal_balance: i32,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(team_id)
    .bind(number)
    .bind(name)
    .bind(account_type)
    .bind(sub_type)
    .bind(normal_balance)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn imports_fixed_assets_depreciation_history_parent_order_flags_and_idempotency() {
    let Some(db) = setup_db().await else {
        return;
    };
    let team_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $4)")
        .bind(team_id)
        .bind("FA Import Co")
        .bind(format!("fa-import-{team_id}"))
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();

    // Accounts
    let cash_id = insert_account(&db.pool, team_id, "1010", "Cash", 0, Some("bank"), 0).await;
    let fa_acct_id = insert_account(&db.pool, team_id, "1510", "Equipment", 0, Some("fixed_asset"), 0).await;
    let accum_acct_id = insert_account(&db.pool, team_id, "1590", "Accum Depr", 0, Some("contra_asset"), 1).await;
    let exp_acct_id = insert_account(&db.pool, team_id, "5710", "Depr Exp", 4, Some("other_expense"), 0).await;
    let liab_acct_id = insert_account(&db.pool, team_id, "2510", "Loan Payable", 1, Some("long_term_loan"), 1).await;
    let int_acct_id = insert_account(&db.pool, team_id, "5910", "Interest", 4, Some("interest"), 0).await;

    // Vendor contact
    let vendor_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Equipment Supply Co', 1, $3, $3)",
    )
    .bind(vendor_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Loan
    let loan_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, origination_date, first_payment_date,
             liability_account_id, interest_account_id, cash_account_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Machine Note', 0, 1, 0, 100000, 5000, 12, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(loan_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(liab_acct_id)
    .bind(int_acct_id)
    .bind(cash_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Period + posted JEs (1 capitalization + 2 monthly depreciation entries)
    let period_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Q1 2026', $3, $4, 0, $5, $5)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 3, 31))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let cap_je_id = next_id();
    let dep1_je_id = next_id();
    let dep2_je_id = next_id();
    for (je_id, dt, dr_acct, cr_acct, amt) in [
        (cap_je_id, d(2026, 1, 1), fa_acct_id, cash_id, 120_000i64),
        (dep1_je_id, d(2026, 1, 31), exp_acct_id, accum_acct_id, 10_000i64),
        (dep2_je_id, d(2026, 2, 28), exp_acct_id, accum_acct_id, 10_000i64),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_journal_entries
                 (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, posted_at, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, 'Imported JE', 1, 0, 0, 'normal', $5, $5, $5)",
        )
        .bind(je_id)
        .bind(team_id)
        .bind(period_id)
        .bind(dt)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO rails.books_journal_lines
                 (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 0, 1, $5, $5), ($6, $2, $7, 0, $4, 2, $5, $5)",
        )
        .bind(next_id())
        .bind(je_id)
        .bind(dr_acct)
        .bind(amt)
        .bind(ts)
        .bind(next_id())
        .bind(cr_acct)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Recurring JE + 2 posted scheduled entries + 1 pending scheduled entry (should not be imported as posted depreciation).
    let rje_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_recurring_journal_entries
             (id, owner_type, owner_id, name, status, frequency, posting_day, start_date, source, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Depreciation: Main Mill', 0, 0, 1, $3, 'fixed_asset', $4, $4)",
    )
    .bind(rje_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    for (dt, status, je_opt) in [
        (d(2026, 1, 31), 1i32, Some(dep1_je_id)),
        (d(2026, 2, 28), 1i32, Some(dep2_je_id)),
        (d(2026, 3, 31), 0i32, None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_scheduled_entries
                 (id, recurring_journal_entry_id, journal_entry_id, scheduled_date, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6)",
        )
        .bind(next_id())
        .bind(rje_id)
        .bind(je_opt)
        .bind(dt)
        .bind(status)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Child asset has a LOWER Rails ID than parent AND is disposed (immutable!) to verify topological parent-first ordering!
    let child_fa_id = next_id();
    let parent_fa_id = next_id();
    let bad_fa_id = next_id();

    // Parent asset (active, linked to loan, vendor, cap JE, recurring JE, and a deferred purchase_bill_id)
    sqlx::query(
        "INSERT INTO rails.books_fixed_assets (
             id, owner_type, owner_id, asset_number, name, status, category, acquisition_source,
             cost_minor, salvage_value_minor, life_months, depreciation_method,
             placed_in_service_date, depreciation_start_date, depreciation_end_date,
             asset_account_id, accum_depr_account_id, expense_account_id,
             in_service_journal_entry_id, recurring_journal_entry_id,
             vendor_contact_id, loan_id, purchase_bill_id,
             activated_at, capitalization_confirmed_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'FA-0001', 'Main Mill', 1, 0, 2,
             120000, 0, 12, 0,
             $3, $3, $4,
             $5, $6, $7,
             $8, $9,
             $10, $11, 999999,
             $12, $12, $12, $12
         )",
    )
    .bind(parent_fa_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 12, 31))
    .bind(fa_acct_id)
    .bind(accum_acct_id)
    .bind(exp_acct_id)
    .bind(cap_je_id)
    .bind(rje_id)
    .bind(vendor_id)
    .bind(loan_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Disposed child referencing parent_fa_id (higher id!)
    sqlx::query(
        "INSERT INTO rails.books_fixed_assets (
             id, owner_type, owner_id, asset_number, name, status, category, acquisition_source,
             cost_minor, salvage_value_minor, life_months, depreciation_method,
             placed_in_service_date, asset_account_id, parent_asset_id,
             disposal_date, disposal_method, disposal_proceeds_minor,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'FA-0002', 'Spindle Attachment', 2, 0, 0,
             15000, 0, 12, 0,
             $3, $4, $5,
             $6, 0, 5000,
             $7, $7
         )",
    )
    .bind(child_fa_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(fa_acct_id)
    .bind(parent_fa_id)
    .bind(d(2026, 6, 1))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bad row (land with straight_line) -> flagged and skipped without aborting.
    sqlx::query(
        "INSERT INTO rails.books_fixed_assets (
             id, owner_type, owner_id, asset_number, name, status, category, acquisition_source,
             cost_minor, salvage_value_minor, life_months, depreciation_method,
             asset_account_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'FA-0003', 'Bad Land', 0, 3, 0,
             500000, 0, 120, 0,
             $3, $4, $4
         )",
    )
    .bind(bad_fa_id)
    .bind(team_id)
    .bind(fa_acct_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Dry run rolls back everything.
    let dry = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            dry_run: true,
            issuer: DEFAULT_ISSUER.to_owned(),
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let dry_fa = dry.table(RAILS_TABLE_FIXED_ASSETS).unwrap();
    assert_eq!(dry_fa.imported, 2);
    assert_eq!(dry_fa.skipped, 1);

    // 2. Real import commits valid rows + depreciation history.
    let run1 = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            dry_run: false,
            issuer: DEFAULT_ISSUER.to_owned(),
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();

    let company_id = run1.company_id;
    let t_fa = run1.table(RAILS_TABLE_FIXED_ASSETS).unwrap();
    assert_eq!(t_fa.imported, 2);
    assert_eq!(t_fa.skipped, 1);
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_FIXED_ASSETS && f.code == "invalid_fixed_asset")
    );
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_FIXED_ASSETS && f.code == "purchase_bill_deferred")
    );

    let t_dep = run1.table(RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS).unwrap();
    assert_eq!(t_dep.imported, 2);
    assert_eq!(t_dep.skipped, 0);

    // Inspect imported rows in target database.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let parent_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FIXED_ASSETS, parent_fa_id)
        .await
        .unwrap()
        .unwrap();
    let child_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FIXED_ASSETS, child_fa_id)
        .await
        .unwrap()
        .unwrap();

    let parent_row = fixed_assets::get(&mut tx, parent_uuid).await.unwrap().unwrap();
    assert_eq!(parent_row.asset_number, "FA-0001");
    assert_eq!(parent_row.status, AssetStatus::Active);
    assert_eq!(parent_row.category, AssetCategory::Equipment);
    assert_eq!(parent_row.acquisition_source, AcquisitionSource::LoanFinanced);
    assert_eq!(parent_row.depreciation_method, DepreciationMethod::StraightLine);
    assert_eq!(parent_row.cost_minor, Cents(120_000));
    assert!(parent_row.loan_id.is_some());
    assert!(parent_row.vendor_contact_id.is_some());
    assert!(parent_row.in_service_journal_entry_id.is_some());
    assert!(parent_row.purchase_bill_id.is_none());

    let child_row = fixed_assets::get(&mut tx, child_uuid).await.unwrap().unwrap();
    assert_eq!(child_row.status, AssetStatus::Disposed);
    assert_eq!(child_row.parent_asset_id, Some(parent_uuid));
    assert_eq!(child_row.disposal_proceeds_minor, Some(Cents(5_000)));

    let deps = fixed_assets::list_depreciations(&mut tx, parent_uuid).await.unwrap();
    assert_eq!(deps.len(), 2);
    assert_eq!(deps[0].period_number, 1);
    assert_eq!(deps[0].depreciation_date, d(2026, 1, 31));
    assert_eq!(deps[0].amount_minor, Cents(10_000));
    assert_eq!(deps[1].period_number, 2);
    assert_eq!(deps[1].depreciation_date, d(2026, 2, 28));
    assert_eq!(deps[1].amount_minor, Cents(10_000));
    tx.rollback().await.unwrap();

    // 3. Re-running import is idempotent (all Unchanged).
    let run2 = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            dry_run: false,
            issuer: DEFAULT_ISSUER.to_owned(),
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let t_fa2 = run2.table(RAILS_TABLE_FIXED_ASSETS).unwrap();
    assert_eq!(t_fa2.imported, 0);
    assert_eq!(t_fa2.updated, 0);
    assert_eq!(t_fa2.skipped, 3); // 2 unchanged + 1 invalid row

    let t_dep2 = run2.table(RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS).unwrap();
    assert_eq!(t_dep2.imported, 0);
    assert_eq!(t_dep2.updated, 0);
    assert_eq!(t_dep2.skipped, 2); // 2 unchanged
}

#[tokio::test]
async fn imports_asset_events_and_default_gain_loss_setting_idempotently() {
    let Some(db) = setup_db().await else {
        return;
    };

    let ts = fixed_now().naive_utc();
    let team_id = next_id();
    let user_id = next_id();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $4)")
        .bind(team_id)
        .bind("Events Co")
        .bind(format!("events-co-{team_id}"))
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind("Owner")
    .bind(format!("owner-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 0, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let asset_acct_id = insert_account(&db.pool, team_id, "1510", "Machinery", 0, Some("fixed_asset"), 0).await;
    let gl_acct_id = insert_account(
        &db.pool,
        team_id,
        "4910",
        "Gain/Loss on Disposal",
        3,
        Some("other_income"),
        1,
    )
    .await;

    let contact_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Repair Vendor', 1, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // books_settings with default_gain_loss_account_id
    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, default_gain_loss_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(gl_acct_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let fa_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_fixed_assets (
             id, owner_type, owner_id, asset_number, name, status, category,
             acquisition_source, cost_minor, salvage_value_minor, life_months,
             depreciation_method, placed_in_service_date, asset_account_id,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'FA-0001', 'Compressor', 1, 0,
             0, 50000, 0, 60,
             0, '2026-01-01', $3,
             $4, $4
         )",
    )
    .bind(fa_id)
    .bind(team_id)
    .bind(asset_acct_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Valid repair event with vendor & cost.
    let repair_ev_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_asset_events
             (id, fixed_asset_id, event_type, event_date, cost_minor, vendor_contact_id, location, notes, created_at, updated_at)
         VALUES ($1, $2, 2, '2026-04-12', 7500, $3, 'Bay 2', 'Belt replaced', $4, $4)",
    )
    .bind(repair_ev_id)
    .bind(fa_id)
    .bind(contact_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Event with unmapped optional vendor_contact_id (imports with vendor cleared + flagged).
    let cleared_ev_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_asset_events
             (id, fixed_asset_id, event_type, event_date, vendor_contact_id, notes, created_at, updated_at)
         VALUES ($1, $2, 3, '2026-05-01', 999999, 'Annual inspection', $3, $3)",
    )
    .bind(cleared_ev_id)
    .bind(fa_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bad rows: unknown event_type and non-positive cost (flagged & skipped without aborting).
    sqlx::query(
        "INSERT INTO rails.books_asset_events
             (id, fixed_asset_id, event_type, event_date, created_at, updated_at)
         VALUES ($1, $2, 99, '2026-05-02', $3, $3)",
    )
    .bind(next_id())
    .bind(fa_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_asset_events
             (id, fixed_asset_id, event_type, event_date, cost_minor, created_at, updated_at)
         VALUES ($1, $2, 1, '2026-05-03', 0, $3, $3)",
    )
    .bind(next_id())
    .bind(fa_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let run1 = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            dry_run: false,
            issuer: DEFAULT_ISSUER.to_owned(),
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();

    let company_id = run1.company_id;
    let t_ev = run1.table(RAILS_TABLE_ASSET_EVENTS).unwrap();
    assert_eq!(t_ev.imported, 2);
    assert_eq!(t_ev.skipped, 2);
    assert_eq!(t_ev.flagged, 3);
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ASSET_EVENTS && f.code == "missing_contact")
    );
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ASSET_EVENTS && f.code == "invalid_event_type")
    );
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ASSET_EVENTS && f.code == "invalid_event_cost")
    );

    let mut tx = db.store.begin(company_id).await.unwrap();
    let fa_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FIXED_ASSETS, fa_id)
        .await
        .unwrap()
        .unwrap();
    let gl_uuid = import::lookup_id(&mut tx, company_id, "books_accounts", gl_acct_id)
        .await
        .unwrap()
        .unwrap();
    let loaded_settings = store_settings::get_or_default(&mut tx, company_id).await.unwrap();
    assert_eq!(loaded_settings.default_gain_loss_account_id, Some(gl_uuid));

    let events = fixed_assets::list_events(&mut tx, fa_uuid, None).await.unwrap();
    assert_eq!(events.len(), 2);
    // Ordered newest event_date first: inspection (2026-05-01), then repair (2026-04-12).
    assert_eq!(events[0].event_type, AssetEventType::Inspection);
    assert_eq!(events[0].vendor_contact_id, None);
    assert_eq!(events[1].event_type, AssetEventType::Repair);
    assert_eq!(events[1].cost_minor, Some(Cents(7_500)));
    assert!(events[1].vendor_contact_id.is_some());
    assert_eq!(events[1].location.as_deref(), Some("Bay 2"));
    assert_eq!(events[1].notes.as_deref(), Some("Belt replaced"));
    tx.rollback().await.unwrap();

    // Idempotent re-run reports all valid rows unchanged.
    let run2 = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            dry_run: false,
            issuer: DEFAULT_ISSUER.to_owned(),
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let t_ev2 = run2.table(RAILS_TABLE_ASSET_EVENTS).unwrap();
    assert_eq!(t_ev2.imported, 0);
    assert_eq!(t_ev2.updated, 0);
    assert_eq!(t_ev2.skipped, 4); // 2 unchanged + 2 bad rows
}
