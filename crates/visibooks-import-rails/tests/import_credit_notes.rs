//! Integration tests for importing Rails `books_credit_notes`,
//! `books_credit_note_lines`, and `books_credit_applications` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::credit_note::CreditNoteStatus;
use visibooks_domain::payment::ApplicationStatus;
use visibooks_import_rails::importers::credit_notes::{
    RAILS_TABLE_CREDIT_APPLICATIONS, RAILS_TABLE_CREDIT_NOTE_LINES, RAILS_TABLE_CREDIT_NOTES,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, credit_notes, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(73_000);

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
                "vbimp_credit_notes_{}_{}",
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
        "CREATE TABLE IF NOT EXISTS rails.books_tax_rates (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            rate_bps integer NOT NULL,
            kind varchar NOT NULL DEFAULT 'sales',
            recoverable boolean NOT NULL DEFAULT false,
            is_default boolean NOT NULL DEFAULT false,
            collected_account_id bigint,
            reclaimable_account_id bigint,
            archived boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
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
            description varchar NOT NULL,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0,
            unit_price_cents bigint NOT NULL,
            amount_cents bigint NOT NULL,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents integer NOT NULL DEFAULT 0,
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
            method integer NOT NULL DEFAULT 5,
            status integer NOT NULL DEFAULT 1,
            payment_reference varchar,
            notes text,
            gross_amount_cents bigint,
            fee_cents bigint NOT NULL DEFAULT 0,
            fee_account_id bigint,
            fee_description varchar,
            processor varchar,
            processor_id varchar,
            journal_entry_id bigint,
            gl_status varchar,
            gl_error text,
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
            evidence jsonb,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_credit_notes (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            credit_note_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            reason varchar,
            notes text,
            subtotal_cents bigint NOT NULL DEFAULT 0,
            total_cents bigint NOT NULL DEFAULT 0,
            amount_applied_cents bigint NOT NULL DEFAULT 0,
            balance_remaining_cents bigint NOT NULL DEFAULT 0,
            refunded_payment_id bigint,
            journal_entry_id bigint,
            posted_at timestamp,
            voided_at timestamp,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_credit_note_lines (
            id bigint PRIMARY KEY,
            credit_note_id bigint NOT NULL,
            position integer NOT NULL,
            description varchar NOT NULL,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0,
            unit_price_cents bigint NOT NULL,
            amount_cents bigint NOT NULL,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents integer NOT NULL DEFAULT 0,
            revenue_account_id bigint,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_credit_applications (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            credit_note_id bigint NOT NULL,
            invoice_id bigint NOT NULL,
            amount_cents bigint NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_credit_notes_lines_and_applications_idempotently_with_flagging() {
    let Some(db) = setup_db().await else { return };

    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let ar_id = next_id();
    let rev_id = next_id();
    let tax_acct_id = next_id();
    let tax_rate_id = next_id();
    let period_id = next_id();
    let contact_id = next_id();
    let je_id = next_id();
    let jl1_id = next_id();
    let jl2_id = next_id();
    let inv_id = next_id();
    let inv_line_id = next_id();
    let pay_id = next_id();
    let pay_app_id = next_id();

    let cn_draft_id = next_id();
    let cn_draft_line_id = next_id();
    let cn_posted_id = next_id();
    let cn_posted_line_id = next_id();
    let cn_no_je_id = next_id();
    let cn_no_je_line_id = next_id();
    let cn_void_id = next_id();
    let cn_bad_contact_id = next_id();
    let cn_bad_status_id = next_id();

    let ca_valid_id = next_id();
    let ca_over_inv_id = next_id();
    let ca_missing_cn_id = next_id();

    let issue_date = NaiveDate::from_ymd_opt(2026, 7, 15).unwrap();
    let july_10 = NaiveDate::from_ymd_opt(2026, 7, 10)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'CN Corp', $2, $3, $3)")
        .bind(team_id)
        .bind(format!("cn-corp-{team_id}"))
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("owner-{user_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at) VALUES ($1, $2, $3, 2, 2, $4, $4)")
        .bind(membership_id)
        .bind(team_id)
        .bind(user_id)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1200', 'Accounts Receivable', 0, 'accounts_receivable', 0, $3, $3),
                ($4, 'Team', $2, '4000', 'Consulting Revenue', 3, 'income', 1, $3, $3),
                ($5, 'Team', $2, '2200', 'Sales Tax Payable', 1, 'tax_payable', 1, $3, $3)",
    )
    .bind(ar_id)
    .bind(team_id)
    .bind(now)
    .bind(rev_id)
    .bind(tax_acct_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_tax_rates (id, owner_type, owner_id, name, rate_bps, kind, collected_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Sales Tax 10%', 10000, 'sales', $3, $4, $4)",
    )
    .bind(tax_rate_id)
    .bind(team_id)
    .bind(tax_acct_id)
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
         VALUES ($1, 'Team', $2, 'Northwind Customer', 0, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, contact_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'Credit note CN-00001', 1, 0, 0, $5, $6, $6, $6)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(issue_date)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 5500, 0, 1, $5, $5),
                ($4, $2, $6, 0, 5500, 2, $5, $5)",
    )
    .bind(jl1_id)
    .bind(je_id)
    .bind(rev_id)
    .bind(jl2_id)
    .bind(now)
    .bind(ar_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice for $100.00 (10_000 cents) with $60.00 already paid via payment application.
    sqlx::query(
        "INSERT INTO rails.books_invoices (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date, currency, subtotal_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-00001', 1, '2026-07-01', '2026-07-31', 'USD', 10000, 10000, 9000, 1000, $4, $4, $4)",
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
         VALUES ($1, $2, 1, 'Work', 1.0, 10000, 10000, $3, $3)",
    )
    .bind(inv_line_id)
    .bind(inv_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_payments (id, owner_type, owner_id, contact_id, received_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 6000, 'USD', 2, 1, $5, $5)",
    )
    .bind(pay_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(july_10)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_payment_applications (id, owner_type, owner_id, payment_id, invoice_id, amount_cents, lifecycle_status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 6000, 0, $5, $5)",
    )
    .bind(pay_app_id)
    .bind(team_id)
    .bind(pay_id)
    .bind(inv_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Draft credit note
    sqlx::query(
        "INSERT INTO rails.books_credit_notes (id, owner_type, owner_id, contact_id, status, issue_date, currency, reason, subtotal_cents, total_cents, amount_applied_cents, balance_remaining_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 0, $4, 'USD', 'billing_error', 2000, 2000, 0, 2000, $5, $5)",
    )
    .bind(cn_draft_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(issue_date)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_credit_note_lines (id, credit_note_id, position, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, 'Draft adjustment', 1.0, 2000, 2000, $3, $3)",
    )
    .bind(cn_draft_line_id)
    .bind(cn_draft_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Posted credit note with tax, revenue account, JE, and refunded_payment_id ($50 + 10% tax = $55).
    sqlx::query(
        "INSERT INTO rails.books_credit_notes (id, owner_type, owner_id, contact_id, credit_note_number, status, issue_date, currency, reason, notes, subtotal_cents, total_cents, amount_applied_cents, balance_remaining_cents, refunded_payment_id, journal_entry_id, posted_at, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'CN-00001', 1, $4, 'USD', 'return', 'Returned item', 5000, 5500, 3000, 2500, $5, $6, $7, 'sync_app', 'ext-cn-1', $7, $7)",
    )
    .bind(cn_posted_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(issue_date)
    .bind(pay_id)
    .bind(je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_credit_note_lines (id, credit_note_id, position, description, quantity, unit_price_cents, amount_cents, tax_rate_id, tax_rate_bps_snapshot, tax_amount_cents, revenue_account_id, created_at, updated_at)
         VALUES ($1, $2, 1, 'Returned consulting', 2.0, 2500, 5000, $3, 10000, 500, $4, $5, $5)",
    )
    .bind(cn_posted_line_id)
    .bind(cn_posted_id)
    .bind(tax_rate_id)
    .bind(rev_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Posted credit note without journal_entry_id -> imported + flagged without_ledger_entry.
    sqlx::query(
        "INSERT INTO rails.books_credit_notes (id, owner_type, owner_id, contact_id, credit_note_number, status, issue_date, currency, subtotal_cents, total_cents, amount_applied_cents, balance_remaining_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'CN-00002', 1, $4, 'USD', 2000, 2000, 0, 2000, $5, $5, $5)",
    )
    .bind(cn_no_je_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(issue_date)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_credit_note_lines (id, credit_note_id, position, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, 'Legacy credit', 1.0, 2000, 2000, $3, $3)",
    )
    .bind(cn_no_je_line_id)
    .bind(cn_no_je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Void credit note.
    sqlx::query(
        "INSERT INTO rails.books_credit_notes (id, owner_type, owner_id, contact_id, credit_note_number, status, issue_date, currency, subtotal_cents, total_cents, amount_applied_cents, balance_remaining_cents, posted_at, voided_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'CN-00003', 2, $4, 'USD', 1000, 1000, 0, 0, $5, $5, $5, $5)",
    )
    .bind(cn_void_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(issue_date)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Bad credit notes (missing contact, unknown status) -> flagged & skipped.
    sqlx::query(
        "INSERT INTO rails.books_credit_notes (id, owner_type, owner_id, contact_id, status, issue_date, currency, subtotal_cents, total_cents, amount_applied_cents, balance_remaining_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, 0, $3, 'USD', 1000, 1000, 0, 1000, $4, $4),
                ($5, 'Team', $2, $6, 99, $3, 'USD', 1000, 1000, 0, 1000, $4, $4)",
    )
    .bind(cn_bad_contact_id)
    .bind(team_id)
    .bind(issue_date)
    .bind(now)
    .bind(cn_bad_status_id)
    .bind(contact_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Credit applications:
    // - Valid: CN-00001 applies $30.00 to INV-00001 ($60 paid + $30 credited = $90 <= $100).
    // - Over invoice limit: CN-00002 tries to apply $20.00 to INV-00001 ($60 + $30 + $20 = $110 > $100) -> caught by DB invariant & flagged!
    // - Missing credit note -> flagged & skipped.
    sqlx::query(
        "INSERT INTO rails.books_credit_applications (id, owner_type, owner_id, credit_note_id, invoice_id, amount_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 3000, $5, $5),
                ($6, 'Team', $2, $7, $4, 2000, $5, $5),
                ($8, 'Team', $2, 999999999, $4, 500, $5, $5)",
    )
    .bind(ca_valid_id)
    .bind(team_id)
    .bind(cn_posted_id)
    .bind(inv_id)
    .bind(now)
    .bind(ca_over_inv_id)
    .bind(cn_no_je_id)
    .bind(ca_missing_cn_id)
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

    // Dry run succeeds without committing.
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

    // Real import.
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let company_id = report.company_id;

    let cn_table = report.table(RAILS_TABLE_CREDIT_NOTES).expect("credit_notes outcome");
    assert_eq!(cn_table.imported, 4);
    assert_eq!(cn_table.skipped, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CREDIT_NOTES && f.code == "without_ledger_entry")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CREDIT_NOTES && f.code == "missing_contact")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CREDIT_NOTES && f.code == "unknown_status")
    );

    let app_table = report
        .table(RAILS_TABLE_CREDIT_APPLICATIONS)
        .expect("credit_applications outcome");
    assert_eq!(app_table.imported, 1);
    assert_eq!(app_table.skipped, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CREDIT_APPLICATIONS && f.code == "exceeds_invoice_balance")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CREDIT_APPLICATIONS && f.code == "missing_credit_note")
    );

    // Verify imported data in target DB.
    let mut tx = db.store.begin(company_id).await.unwrap();

    let posted_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CREDIT_NOTES, cn_posted_id)
        .await
        .unwrap()
        .unwrap();
    let posted_cn = credit_notes::get_by_id(&mut tx, posted_uid)
        .await
        .unwrap()
        .unwrap()
        .credit_note;
    assert_eq!(posted_cn.status, CreditNoteStatus::Posted);
    assert_eq!(posted_cn.credit_note_number.as_deref(), Some("CN-00001"));
    assert_eq!(posted_cn.subtotal_cents, Cents(5_000));
    assert_eq!(posted_cn.tax_cents, Cents(500));
    assert_eq!(posted_cn.total_cents, Cents(5_500));
    assert_eq!(posted_cn.amount_applied_cents, Cents(3_000));
    assert_eq!(posted_cn.balance_remaining_cents, Cents(2_500));
    assert!(posted_cn.journal_entry_id.is_some());
    assert!(posted_cn.refunded_payment_id.is_some());
    assert_eq!(posted_cn.originated_from.as_deref(), Some("sync_app"));
    assert_eq!(posted_cn.external_id.as_deref(), Some("ext-cn-1"));

    let posted_lines = credit_notes::list_lines(&mut tx, posted_uid).await.unwrap();
    assert_eq!(posted_lines.len(), 1);
    assert_eq!(posted_lines[0].tax_rate_millipercent_snapshot, Some(10_000));
    assert_eq!(posted_lines[0].tax_amount_cents, Cents(500));
    assert!(posted_lines[0].revenue_account_id.is_some());
    assert!(
        import::lookup_id(&mut tx, company_id, RAILS_TABLE_CREDIT_NOTE_LINES, cn_posted_line_id)
            .await
            .unwrap()
            .is_some()
    );

    let void_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CREDIT_NOTES, cn_void_id)
        .await
        .unwrap()
        .unwrap();
    let void_cn = credit_notes::get_by_id(&mut tx, void_uid)
        .await
        .unwrap()
        .unwrap()
        .credit_note;
    assert_eq!(void_cn.status, CreditNoteStatus::Void);
    assert!(void_cn.voided_at.is_some());

    let app_uid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CREDIT_APPLICATIONS, ca_valid_id)
        .await
        .unwrap()
        .unwrap();
    let app = credit_notes::get_application_by_id(&mut tx, app_uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.status, ApplicationStatus::Active);
    assert_eq!(app.amount_cents, Cents(3_000));
    // Dated when the application was made (Rails `created_at`), as cash basis reads it.
    assert_eq!(app.applied_on, now.date());
    tx.rollback().await.unwrap();

    // Idempotent second run reports zero newly imported/updated rows.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let cn_rerun = rerun.table(RAILS_TABLE_CREDIT_NOTES).unwrap();
    assert_eq!(cn_rerun.imported, 0);
    assert_eq!(cn_rerun.updated, 0);
    assert_eq!(cn_rerun.skipped, 6);

    let app_rerun = rerun.table(RAILS_TABLE_CREDIT_APPLICATIONS).unwrap();
    assert_eq!(app_rerun.imported, 0);
    assert_eq!(app_rerun.updated, 0);
    assert_eq!(app_rerun.skipped, 3);
}
