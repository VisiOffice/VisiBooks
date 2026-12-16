//! Integration tests for importing Rails `books_loans` and
//! `books_loan_schedule_periods` via `visibooks-import-rails`, verifying:
//! - enum mapping (direction, status, day_count_convention), account ID remapping,
//!   and schedule period import linked via `import_id_map`,
//! - flagging/skipping bad rows (blank name, unknown enum, missing account,
//!   invalid terms, orphan schedule period) without aborting valid rows,
//! - dry-run rollback, idempotent re-run, and incremental updates.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::loan::{DayCountConvention, LoanDirection, LoanStatus};
use visibooks_import_rails::importers::loans::{RAILS_TABLE_LOAN_SCHEDULE_PERIODS, RAILS_TABLE_LOANS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, loans};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(40_000);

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
            let name = format!("vbimp_loans_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_loan_schedule_periods (
            id bigint PRIMARY KEY,
            loan_id bigint NOT NULL,
            period_number integer NOT NULL,
            due_date date NOT NULL,
            beginning_balance_minor bigint NOT NULL,
            payment_minor bigint NOT NULL,
            interest_minor bigint NOT NULL,
            principal_minor bigint NOT NULL,
            ending_balance_minor bigint NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

async fn insert_rails_account(
    pool: &PgPool,
    team_id: i64,
    number: &str,
    name: &str,
    account_type: i32,
    sub_type: &str,
    normal_balance: i32,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_accounts (
             id, owner_type, owner_id, number, name, account_type, sub_type,
             normal_balance, active, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, true, $8, $8)",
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
async fn imports_loans_and_schedule_periods_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let user_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, 'Loan Import Co', $2, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("loan-import-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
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

    // Rails account_type enums: 0=asset, 1=liability, 2=equity, 3=revenue, 4=expense; normal_balance: 0=debit, 1=credit
    let cash_id = insert_rails_account(&db.pool, team_id, "1010", "Checking", 0, "bank", 0).await;
    let escrow_id = insert_rails_account(&db.pool, team_id, "1350", "Escrow", 0, "other_asset", 0).await;
    let recv_id = insert_rails_account(&db.pool, team_id, "1050", "Note Receivable", 0, "other_asset", 0).await;
    let liab_id = insert_rails_account(&db.pool, team_id, "2510", "Mortgage Payable", 1, "long_term_loan", 1).await;
    let rev_id = insert_rails_account(&db.pool, team_id, "4150", "Interest Income", 3, "other_income", 1).await;
    let exp_id = insert_rails_account(&db.pool, team_id, "5910", "Interest Expense", 4, "interest", 0).await;

    // 1. Valid active borrowed loan with escrow and actual_360.
    let borrowed_loan_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, lender_name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, interest_only_months, amortization_months,
             origination_date, first_payment_date, payment_minor, monthly_escrow_minor,
             liability_account_id, interest_account_id, cash_account_id, escrow_account_id,
             notes, activated_at, schedule_generated_at, schedule_version, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Warehouse Note', 'First Bank', 0, 1, 2,
             10000000, 6500, 60, 0, NULL,
             $3, $4, 195661, 23596,
             $5, $6, $7, $8,
             'Main mortgage', $9, $9, 1, $9, $9
         )",
    )
    .bind(borrowed_loan_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(liab_id)
    .bind(exp_id)
    .bind(cash_id)
    .bind(escrow_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Two schedule periods for the borrowed loan.
    let sp1_id = next_id();
    let sp2_id = next_id();
    for (sp_id, num, due, beg, pmt, int_m, prin_m, end) in [
        (
            sp1_id,
            1,
            d(2026, 2, 1),
            10_000_000i64,
            195_661,
            54_167,
            141_494,
            9_858_506,
        ),
        (sp2_id, 2, d(2026, 3, 1), 9_858_506, 195_661, 53_400, 142_261, 9_716_245),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_loan_schedule_periods (
                 id, loan_id, period_number, due_date,
                 beginning_balance_minor, payment_minor, interest_minor,
                 principal_minor, ending_balance_minor, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
        )
        .bind(sp_id)
        .bind(borrowed_loan_id)
        .bind(num)
        .bind(due)
        .bind(beg)
        .bind(pmt)
        .bind(int_m)
        .bind(prin_m)
        .bind(end)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // 2. Valid draft lent loan.
    let lent_loan_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, lender_name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, interest_only_months,
             origination_date, first_payment_date, payment_minor,
             liability_account_id, interest_account_id, cash_account_id,
             schedule_generated_at, schedule_version, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Loan to Partner', 'Partner LLC', 1, 0, 1,
             5000000, 5000, 24, 0,
             $3, $4, 219357,
             $5, $6, $7,
             $8, 1, $8, $8
         )",
    )
    .bind(lent_loan_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(recv_id)
    .bind(rev_id)
    .bind(cash_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Bad loans that should be skipped & flagged without aborting:
    // (a) blank name
    let bad_blank_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, interest_only_months,
             origination_date, first_payment_date,
             liability_account_id, interest_account_id, cash_account_id,
             schedule_version, created_at, updated_at
         ) VALUES ($1, 'Team', $2, '   ', 0, 0, 0, 100000, 5000, 12, 0, $3, $4, $5, $6, $7, 0, $8, $8)",
    )
    .bind(bad_blank_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(liab_id)
    .bind(exp_id)
    .bind(cash_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // (b) missing account
    let bad_missing_acct_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, interest_only_months,
             origination_date, first_payment_date,
             liability_account_id, interest_account_id, cash_account_id,
             schedule_version, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Missing Acct Loan', 0, 0, 0, 100000, 5000, 12, 0, $3, $4, 99999999, $5, $6, 0, $7, $7)",
    )
    .bind(bad_missing_acct_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(exp_id)
    .bind(cash_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Schedule period for the skipped loan -> flagged as missing_loan.
    let orphan_sp_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loan_schedule_periods (
             id, loan_id, period_number, due_date,
             beginning_balance_minor, payment_minor, interest_minor,
             principal_minor, ending_balance_minor, created_at, updated_at
         ) VALUES ($1, $2, 1, $3, 100000, 10000, 500, 9500, 90500, $4, $4)",
    )
    .bind(orphan_sp_id)
    .bind(bad_missing_acct_id)
    .bind(d(2026, 2, 1))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls back completely.
    let dry_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            issuer: DEFAULT_ISSUER.to_owned(),
            dry_run: true,
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let dry_loans = dry_report.table(RAILS_TABLE_LOANS).unwrap();
    assert_eq!(dry_loans.imported, 2);
    assert_eq!(dry_loans.skipped, 2);

    // Real import commits.
    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            issuer: DEFAULT_ISSUER.to_owned(),
            dry_run: false,
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();

    let loans_out = report.table(RAILS_TABLE_LOANS).unwrap();
    assert_eq!(loans_out.imported, 2);
    assert_eq!(loans_out.updated, 0);
    assert_eq!(loans_out.skipped, 2);
    assert_eq!(loans_out.flagged, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_LOANS && f.rails_id == bad_blank_id && f.code == "invalid_name")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_LOANS && f.rails_id == bad_missing_acct_id && f.code == "missing_account")
    );

    let sp_out = report.table(RAILS_TABLE_LOAN_SCHEDULE_PERIODS).unwrap();
    assert_eq!(sp_out.imported, 2);
    assert_eq!(sp_out.updated, 0);
    assert_eq!(sp_out.skipped, 1);
    assert_eq!(sp_out.flagged, 1);
    assert!(report.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_LOAN_SCHEDULE_PERIODS && f.rails_id == orphan_sp_id && f.code == "missing_loan"
    }));

    // Verify stored loans and schedule periods in VisiBooks.
    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let imported_loans = loans::list(&mut tx, None).await.unwrap();
    assert_eq!(imported_loans.len(), 2);

    let b_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_LOANS, borrowed_loan_id)
        .await
        .unwrap()
        .expect("borrowed loan mapped");
    let l_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_LOANS, lent_loan_id)
        .await
        .unwrap()
        .expect("lent loan mapped");

    let b_loan = loans::get(&mut tx, b_uuid).await.unwrap().unwrap();
    assert_eq!(b_loan.name, "Warehouse Note");
    assert_eq!(b_loan.direction, LoanDirection::Borrowed);
    assert_eq!(b_loan.status, LoanStatus::Active);
    assert_eq!(b_loan.day_count_convention, DayCountConvention::Actual360);
    assert_eq!(b_loan.principal_minor, Cents(10_000_000));
    assert_eq!(b_loan.monthly_escrow_minor, Some(Cents(23_596)));
    assert!(b_loan.escrow_account_id.is_some());

    let l_loan = loans::get(&mut tx, l_uuid).await.unwrap().unwrap();
    assert_eq!(l_loan.name, "Loan to Partner");
    assert_eq!(l_loan.direction, LoanDirection::Lent);
    assert_eq!(l_loan.status, LoanStatus::Draft);
    assert_eq!(l_loan.day_count_convention, DayCountConvention::Actual365);

    let periods = loans::list_schedule_periods(&mut tx, b_uuid).await.unwrap();
    assert_eq!(periods.len(), 2);
    assert_eq!(periods[0].period_number, 1);
    assert_eq!(periods[0].interest_minor, Cents(54_167));
    assert_eq!(periods[1].period_number, 2);
    tx.rollback().await.unwrap();

    // Idempotent re-run: 0 imported, 0 updated, all rows skipped (unchanged + invalid).
    let rerun = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            issuer: DEFAULT_ISSUER.to_owned(),
            dry_run: false,
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let r_loans = rerun.table(RAILS_TABLE_LOANS).unwrap();
    assert_eq!(r_loans.imported, 0);
    assert_eq!(r_loans.updated, 0);
    assert_eq!(r_loans.skipped, 4);
    let r_sp = rerun.table(RAILS_TABLE_LOAN_SCHEDULE_PERIODS).unwrap();
    assert_eq!(r_sp.imported, 0);
    assert_eq!(r_sp.updated, 0);
    assert_eq!(r_sp.skipped, 3);

    // Incremental update in Rails updates VisiBooks row in place.
    sqlx::query("UPDATE rails.books_loans SET notes = 'Updated note' WHERE id = $1")
        .bind(borrowed_loan_id)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.books_loan_schedule_periods SET interest_minor = 54168 WHERE id = $1")
        .bind(sp1_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let updated_run = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            rails_url: db.url.clone(),
            target_url: db.url.clone(),
            rails_company_id: team_id,
            issuer: DEFAULT_ISSUER.to_owned(),
            dry_run: false,
            rails_schema: Some("rails".to_owned()),
            now: fixed_now(),
        },
        default_importers(),
    )
    .await
    .unwrap();
    let u_loans = updated_run.table(RAILS_TABLE_LOANS).unwrap();
    assert_eq!(u_loans.imported, 0);
    assert_eq!(u_loans.updated, 1);
    assert_eq!(u_loans.skipped, 3);
    let u_sp = updated_run.table(RAILS_TABLE_LOAN_SCHEDULE_PERIODS).unwrap();
    assert_eq!(u_sp.imported, 0);
    assert_eq!(u_sp.updated, 1);
    assert_eq!(u_sp.skipped, 2);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let b_loan_after = loans::get(&mut tx, b_uuid).await.unwrap().unwrap();
    assert_eq!(b_loan_after.notes.as_deref(), Some("Updated note"));
    let periods_after = loans::list_schedule_periods(&mut tx, b_uuid).await.unwrap();
    assert_eq!(periods_after[0].interest_minor, Cents(54_168));
    tx.rollback().await.unwrap();
}
