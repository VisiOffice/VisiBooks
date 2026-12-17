//! Integration tests for importing Rails `books_escrow_changes` and
//! `books_loan_payments` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::loan_payment::LoanPaymentLifecycleStatus;
use visibooks_import_rails::importers::loan_payments::{RAILS_TABLE_ESCROW_CHANGES, RAILS_TABLE_LOAN_PAYMENTS};
use visibooks_import_rails::importers::loans::RAILS_TABLE_LOANS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, loan_payments};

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
            let name = format!("vbimp_lp_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            books_role integer,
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
        "CREATE TABLE IF NOT EXISTS rails.books_escrow_changes (
            id bigint PRIMARY KEY,
            loan_id bigint NOT NULL,
            effective_date date NOT NULL,
            monthly_escrow_minor bigint NOT NULL,
            notes text,
            filename varchar,
            sha256 varchar,
            pdf_blob_key varchar,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_loan_payments (
            id bigint PRIMARY KEY,
            loan_id bigint NOT NULL,
            period_number integer,
            payment_date date NOT NULL,
            interest_minor bigint NOT NULL,
            principal_minor bigint NOT NULL,
            extra_principal_minor bigint NOT NULL DEFAULT 0,
            escrow_minor bigint NOT NULL DEFAULT 0,
            total_minor bigint NOT NULL,
            journal_entry_id bigint,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_user_id bigint,
            ended_by_user_id bigint,
            ended_at timestamp,
            end_reason varchar,
            mutation_decision_id bigint,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            notes text,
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
    .expect("insert rails account");
    id
}

#[tokio::test]
async fn imports_escrow_changes_and_loan_payments_with_flagging_and_idempotency() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let user_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Loan Import Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("loan-import-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Bookkeeper', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("bk-{user_id}@example.test"))
    .bind(format!("bk-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 1, NULL, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let cash_acct = insert_rails_account(&db.pool, team_id, "1010", "Checking", 0, "bank", 0).await;
    let escrow_acct = insert_rails_account(&db.pool, team_id, "1205", "Escrow", 0, "other_asset", 0).await;
    let liab_acct = insert_rails_account(&db.pool, team_id, "2401", "Mortgage Payable", 1, "long_term_loan", 1).await;
    let int_acct = insert_rails_account(&db.pool, team_id, "6500", "Interest Expense", 4, "interest", 0).await;

    let loan_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loans (
             id, owner_type, owner_id, name, direction, status, day_count_convention,
             principal_minor, annual_rate_bps, term_months, interest_only_months,
             origination_date, first_payment_date, payment_minor, monthly_escrow_minor,
             liability_account_id, interest_account_id, cash_account_id, escrow_account_id,
             schedule_version, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Mortgage A', 0, 1, 0,
             10000000, 6500, 60, 0,
             '2026-01-01', '2026-02-01', 195661, 24691,
             $3, $4, $5, $6,
             1, $7, $7
         )",
    )
    .bind(loan_id)
    .bind(team_id)
    .bind(liab_acct)
    .bind(int_acct)
    .bind(cash_acct)
    .bind(escrow_acct)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Valid escrow change without PDF + valid escrow change with PDF + bad escrow change (<= 0).
    let ec1_id = next_id();
    let ec2_id = next_id();
    let ec_bad_id = next_id();
    let valid_sha = "a".repeat(64);
    sqlx::query(
        "INSERT INTO rails.books_escrow_changes (
             id, loan_id, effective_date, monthly_escrow_minor, notes, filename, sha256, pdf_blob_key, created_at, updated_at
         ) VALUES
             ($1, $4, '2026-06-01', 32204, 'Annual analysis', NULL, NULL, NULL, $6, $6),
             ($2, $4, '2026-09-01', 35000, 'Tax adjustment', 'notice.pdf', $5, 'books/loan_documents/notice.pdf', $6, $6),
             ($3, $4, '2026-10-01', 0, 'Bad zero', NULL, NULL, NULL, $6, $6)",
    )
    .bind(ec1_id)
    .bind(ec2_id)
    .bind(ec_bad_id)
    .bind(loan_id)
    .bind(&valid_sha)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Valid active payment, principal-only paydown, voided payment on same period,
    // plus bad rows (unbalanced total, unknown lifecycle_status, duplicate active period).
    let lp_active_id = next_id();
    let lp_paydown_id = next_id();
    let lp_voided_id = next_id();
    let lp_bad_total_id = next_id();
    let lp_dup_active_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_loan_payments (
             id, loan_id, period_number, payment_date,
             interest_minor, principal_minor, extra_principal_minor, escrow_minor, total_minor,
             lifecycle_status, created_by_user_id, ended_by_user_id, ended_at, end_reason, notes, created_at, updated_at
         ) VALUES
             ($1, $6, 1, '2026-02-05', 54167, 141494, 0, 24691, 220352, 0, $7, NULL, NULL, NULL, 'First payment', $8, $8),
             ($2, $6, NULL, '2026-02-15', 0, 0, 100000, 0, 100000, 0, $7, NULL, NULL, NULL, 'Paydown', $8, $8),
             ($3, $6, 1, '2026-02-02', 54167, 141494, 0, 24691, 220352, 2, $7, $7, $8, 'loan_payment_voided', 'Voided', $8, $8),
             ($4, $6, 2, '2026-03-05', 50000, 100000, 0, 0, 999999, 0, $7, NULL, NULL, NULL, 'Bad sum', $8, $8),
             ($5, $6, 1, '2026-02-06', 54167, 141494, 0, 24691, 220352, 0, $7, NULL, NULL, NULL, 'Dup active', $8, $8)",
    )
    .bind(lp_active_id)
    .bind(lp_paydown_id)
    .bind(lp_voided_id)
    .bind(lp_bad_total_id)
    .bind(lp_dup_active_id)
    .bind(loan_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Dry-run rolls back cleanly.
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
    .expect("dry-run import");
    let ec_dry = dry_report.table(RAILS_TABLE_ESCROW_CHANGES).unwrap();
    assert_eq!(ec_dry.imported, 2);
    assert_eq!(ec_dry.skipped, 1);

    let lp_dry = dry_report.table(RAILS_TABLE_LOAN_PAYMENTS).unwrap();
    assert_eq!(lp_dry.imported, 3);
    assert_eq!(lp_dry.skipped, 2);

    // 2. Real commit import.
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
    .expect("commit import");

    let company_id = report.company_id;
    let ec_out = report.table(RAILS_TABLE_ESCROW_CHANGES).unwrap();
    assert_eq!(ec_out.imported, 2);
    assert_eq!(ec_out.skipped, 1);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ESCROW_CHANGES && f.code == "invalid_monthly_escrow")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ESCROW_CHANGES && f.code == "blob_copy_unconfigured")
    );

    let lp_out = report.table(RAILS_TABLE_LOAN_PAYMENTS).unwrap();
    assert_eq!(lp_out.imported, 3);
    assert_eq!(lp_out.skipped, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_LOAN_PAYMENTS && f.code == "invalid_payment_amounts")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_LOAN_PAYMENTS && f.code == "duplicate_active_period")
    );

    // Verify target rows via store.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let target_loan_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_LOANS, loan_id)
        .await
        .unwrap()
        .expect("loan mapped");

    let ecs = loan_payments::list_escrow_changes(&mut tx, target_loan_id)
        .await
        .unwrap();
    assert_eq!(ecs.len(), 2);
    assert_eq!(ecs[0].effective_date, d(2026, 6, 1));
    assert_eq!(ecs[0].monthly_escrow_minor, Cents(32_204));
    assert_eq!(ecs[1].effective_date, d(2026, 9, 1));
    assert_eq!(ecs[1].filename.as_deref(), Some("notice.pdf"));
    assert_eq!(ecs[1].sha256.as_deref(), Some(valid_sha.as_str()));

    let active_lps = loan_payments::list_active_payments(&mut tx, target_loan_id)
        .await
        .unwrap();
    assert_eq!(active_lps.len(), 2);
    assert!(
        active_lps
            .iter()
            .any(|p| p.period_number == Some(1) && p.total_minor == Cents(220_352))
    );
    assert!(
        active_lps
            .iter()
            .any(|p| p.period_number.is_none() && p.extra_principal_minor == Cents(100_000))
    );

    let all_lps = loan_payments::list_all_payments(&mut tx, target_loan_id).await.unwrap();
    assert_eq!(all_lps.len(), 3);
    assert!(
        all_lps
            .iter()
            .any(|p| p.lifecycle_status == LoanPaymentLifecycleStatus::Voided)
    );
    tx.rollback().await.unwrap();

    // 3. Re-running import is idempotent (0 inserted, 0 updated).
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
    .expect("idempotent rerun");
    let ec_rerun = rerun.table(RAILS_TABLE_ESCROW_CHANGES).unwrap();
    assert_eq!(ec_rerun.imported, 0);
    assert_eq!(ec_rerun.updated, 0);
    assert_eq!(ec_rerun.skipped, 3);

    let lp_rerun = rerun.table(RAILS_TABLE_LOAN_PAYMENTS).unwrap();
    assert_eq!(lp_rerun.imported, 0);
    assert_eq!(lp_rerun.updated, 0);
    assert_eq!(lp_rerun.skipped, 5);
}
