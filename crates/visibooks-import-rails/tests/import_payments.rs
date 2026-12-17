//! Integration tests for importing Rails `books_payments` and
//! `books_payment_applications` (plus `books_settings.payment_clearing_account_id`)
//! via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::payment::{ApplicationStatus, GlStatus, PaymentMethod, PaymentStatus, ReceiptMode};
use visibooks_import_rails::importers::payments::{RAILS_TABLE_PAYMENT_APPLICATIONS, RAILS_TABLE_PAYMENTS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, payments, settings};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(74_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()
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
            let name = format!(
                "vbimp_payments_{}_{}",
                std::process::id(),
                Utc::now().timestamp_millis()
            );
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
        "CREATE TABLE IF NOT EXISTS rails.books_contacts (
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
            payment_clearing_account_id bigint,
            inbox_token varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_invoices (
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
        "CREATE TABLE IF NOT EXISTS rails.books_invoice_lines (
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
        "CREATE TABLE IF NOT EXISTS rails.books_payments (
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
        "CREATE TABLE IF NOT EXISTS rails.books_payment_applications (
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
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_payments_applications_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let ar_id = next_id();
    let clearing_id = next_id();
    let fee_acct_id = next_id();
    let period_id = next_id();
    let contact_id = next_id();
    let je_id = next_id();
    let line1_id = next_id();
    let line2_id = next_id();
    let settings_id = next_id();
    let inv_id = next_id();
    let inv_line_id = next_id();

    let pay_bank_id = next_id();
    let pay_clearing_id = next_id();
    let pay_failed_gl_id = next_id();
    let pay_refund_seam_id = next_id();
    let pay_bad_contact_id = next_id();
    let pay_zero_id = next_id();

    let app_active_id = next_id();
    let app_voided_id = next_id();
    let app_reversed_id = next_id();
    let app_missing_pay_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Pay Import Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("pay-import-{team_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Ada', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("ada-{user_id}@example.test"))
    .bind(format!("ada-{user_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 0, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    for (aid, num, name, atype, stype, nb) in [
        (ar_id, "1100", "Accounts Receivable", 0, "accounts_receivable", 0),
        (clearing_id, "1150", "Undeposited Funds", 0, "cash", 0),
        (fee_acct_id, "6200", "Processing Fees", 4, "other_expense", 0),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(stype)
        .bind(nb)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, ledger_start_date, payment_clearing_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, '2026-01-01', $3, $4, $4)",
    )
    .bind(settings_id)
    .bind(team_id)
    .bind(clearing_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'July 2026', '2026-07-01', '2026-07-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Evergreen Studio', 0, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, contact_id, created_by_user_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-07-10', 'Payment received', 1, 0, 0, 'normal', $4, $5, $6, $6, $6)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(contact_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 10000, 0, 1, $4, $4), ($5, $2, $6, 0, 10000, 2, $4, $4)",
    )
    .bind(line1_id)
    .bind(je_id)
    .bind(clearing_id)
    .bind(now)
    .bind(line2_id)
    .bind(ar_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoices (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date, subtotal_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-00001', 1, '2026-07-01', '2026-07-31', 25000, 25000, 10000, 15000, $4, $4, $4)",
    )
    .bind(inv_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, 'Work', 1.0000, 25000, 25000, $3, $3)",
    )
    .bind(inv_line_id)
    .bind(inv_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let july_10 = Utc.with_ymd_and_hms(2026, 7, 10, 15, 0, 0).unwrap().naive_utc();
    let july_12 = Utc.with_ymd_and_hms(2026, 7, 12, 9, 0, 0).unwrap().naive_utc();

    // 1. Confirmed bank-deposit payment (no JE, no gl_status -> bank_deposit).
    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, payment_reference, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 15000, 'USD', 2, 1, 'ACH-1', 'sync_app', 'ext-pay-1', $5, $5)",
    )
    .bind(pay_bank_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(july_12)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Confirmed clearing payment (has JE + gl_status=posted + fee -> clearing).
    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, gross_amount_cents, fee_cents, fee_account_id, fee_description, processor, processor_id, journal_entry_id, gl_status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 10000, 'USD', 4, 1, 10000, 320, $5, 'Stripe fee', 'stripe', 'ch_123', $6, 'posted', $7, $7)",
    )
    .bind(pay_clearing_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(july_10)
    .bind(fee_acct_id)
    .bind(je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Failed GL clearing payment (gl_status=failed -> clearing).
    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, gl_status, gl_error, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 5000, 'USD', 1, 1, 'failed', 'Period is closed', $5, $5)",
    )
    .bind(pay_failed_gl_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(july_10)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Refunded payment (status=3, SEAM #75) -> flagged and skipped.
    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 4000, 'USD', 4, 3, $5, $5)",
    )
    .bind(pay_refund_seam_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(july_10)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Missing contact & zero amount -> flagged and skipped without aborting.
    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, $3, 4000, 'USD', 0, 1, $4, $4),
                ($5, 'Team', $2, $6, $3, 0, 'USD', 0, 1, $4, $4)",
    )
    .bind(pay_bad_contact_id)
    .bind(team_id)
    .bind(july_10)
    .bind(now)
    .bind(pay_zero_id)
    .bind(contact_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Applications: active, voided, reversed (mapped to voided + flagged), and missing payment.
    sqlx::query(
        "INSERT INTO rails.books_payment_applications (id, owner_type, owner_id, payment_id, invoice_id, amount_cents, lifecycle_status, created_by_user_id, evidence, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 10000, 0, $5, '{\"source\":\"test\"}'::jsonb, $6, $6)",
    )
    .bind(app_active_id)
    .bind(team_id)
    .bind(pay_clearing_id)
    .bind(inv_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_payment_applications (id, owner_type, owner_id, payment_id, invoice_id, amount_cents, lifecycle_status, created_by_user_id, ended_at, ended_by_user_id, end_reason, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 5000, 2, $5, $6, $5, 'payment_voided', $6, $6),
                ($7, 'Team', $2, $3, $4, 2000, 1, $5, $6, $5, NULL, $6, $6),
                ($8, 'Team', $2, 999999999, $4, 1000, 0, $5, NULL, NULL, NULL, $6, $6)",
    )
    .bind(app_voided_id)
    .bind(team_id)
    .bind(pay_bank_id)
    .bind(inv_id)
    .bind(user_id)
    .bind(now)
    .bind(app_reversed_id)
    .bind(app_missing_pay_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        dry_run: false,
        now: fixed_now(),
    };

    // Dry run rolls back everything.
    let dry_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            dry_run: true,
            ..opts.clone()
        },
        default_importers(),
    )
    .await
    .unwrap();
    assert!(dry_report.dry_run);

    // Real run imports valid payments & applications, flags bad rows without aborting.
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let company_id = report.company_id;

    let pay_table = report.table(RAILS_TABLE_PAYMENTS).expect("payments outcome");
    assert_eq!(pay_table.imported, 3);
    assert_eq!(pay_table.skipped, 3);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_PAYMENTS && f.code == "unsupported_refund_status")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_PAYMENTS && f.code == "missing_contact")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_PAYMENTS && f.code == "non_positive_amount")
    );

    let app_table = report
        .table(RAILS_TABLE_PAYMENT_APPLICATIONS)
        .expect("payment_applications outcome");
    assert_eq!(app_table.imported, 3);
    assert_eq!(app_table.skipped, 1);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_PAYMENT_APPLICATIONS && f.code == "reversed_mapped_to_voided")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_PAYMENT_APPLICATIONS && f.code == "missing_payment")
    );

    // Verify imported data & payment_clearing_account_id in target DB.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let cfg = settings::get_or_default(&mut tx, company_id).await.unwrap();
    let mapped_clearing = import::lookup_id(&mut tx, company_id, "books_accounts", clearing_id)
        .await
        .unwrap();
    assert_eq!(cfg.payment_clearing_account_id, mapped_clearing);

    let bank_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENTS, pay_bank_id)
        .await
        .unwrap()
        .unwrap();
    let bank_p = payments::get_by_id(&mut tx, bank_uid).await.unwrap().unwrap().payment;
    assert_eq!(bank_p.receipt_mode, ReceiptMode::BankDeposit);
    assert_eq!(bank_p.method, PaymentMethod::Ach);
    assert_eq!(bank_p.status, PaymentStatus::Confirmed);
    assert_eq!(bank_p.originated_from.as_deref(), Some("sync_app"));
    assert_eq!(bank_p.external_id.as_deref(), Some("ext-pay-1"));

    let clearing_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENTS, pay_clearing_id)
        .await
        .unwrap()
        .unwrap();
    let clearing_p = payments::get_by_id(&mut tx, clearing_uid)
        .await
        .unwrap()
        .unwrap()
        .payment;
    assert_eq!(clearing_p.receipt_mode, ReceiptMode::Clearing);
    assert_eq!(clearing_p.gl_status, Some(GlStatus::Posted));
    assert_eq!(clearing_p.fee_cents, Cents(320));
    assert!(clearing_p.journal_entry_id.is_some());

    let failed_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENTS, pay_failed_gl_id)
        .await
        .unwrap()
        .unwrap();
    let failed_p = payments::get_by_id(&mut tx, failed_uid).await.unwrap().unwrap().payment;
    assert_eq!(failed_p.receipt_mode, ReceiptMode::Clearing);
    assert_eq!(failed_p.gl_status, Some(GlStatus::Failed));
    assert_eq!(failed_p.gl_error.as_deref(), Some("Period is closed"));

    let active_app_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENT_APPLICATIONS, app_active_id)
        .await
        .unwrap()
        .unwrap();
    let active_app = payments::get_application_by_id(&mut tx, active_app_uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active_app.status, ApplicationStatus::Active);
    assert_eq!(active_app.applied_on, NaiveDate::from_ymd_opt(2026, 7, 10).unwrap());
    assert_eq!(active_app.amount_cents, Cents(10_000));

    let voided_app_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENT_APPLICATIONS, app_voided_id)
        .await
        .unwrap()
        .unwrap();
    let voided_app = payments::get_application_by_id(&mut tx, voided_app_uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(voided_app.status, ApplicationStatus::Voided);
    assert_eq!(voided_app.void_reason.as_deref(), Some("payment_voided"));
    assert!(voided_app.voided_by_id.is_some());
    tx.rollback().await.unwrap();

    // Idempotent second run reports zero newly imported/updated rows.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let pay_rerun = rerun.table(RAILS_TABLE_PAYMENTS).unwrap();
    assert_eq!(pay_rerun.imported, 0);
    assert_eq!(pay_rerun.updated, 0);
    assert_eq!(pay_rerun.skipped, 6);

    let app_rerun = rerun.table(RAILS_TABLE_PAYMENT_APPLICATIONS).unwrap();
    assert_eq!(app_rerun.imported, 0);
    assert_eq!(app_rerun.updated, 0);
    assert_eq!(app_rerun.skipped, 4);
}
