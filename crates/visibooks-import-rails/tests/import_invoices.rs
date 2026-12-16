//! Integration tests for importing Rails `books_invoices` and
//! `books_invoice_lines` via `visibooks-import-rails`, verifying:
//! - importing draft, posted (with and without journal entry), and void
//!   invoices together with nested lines while respecting DB immutability
//!   triggers,
//! - preserving Rails millipercent `tax_rate_bps_snapshot` (`8875` = 8.875%),
//! - flagging posted invoices with no `journal_entry_id` (`without_ledger_entry`),
//! - flagging invoices whose stored totals differ from recomputed per-line
//!   totals (e.g. Rails line-tax truncation or legacy invoice-level `tax_rate_bps`)
//!   WITHOUT silently rewriting stored figures,
//! - flagging & clearing bad optional FKs without aborting,
//! - flagging & skipping bad/colliding rows without aborting,
//! - dry-run rollback, idempotent re-run, mutable posted updates, and flagging
//!   immutable changes on re-import.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::invoice::InvoiceStatus;
use visibooks_import_rails::importers::invoices::{RAILS_TABLE_INVOICE_LINES, RAILS_TABLE_INVOICES};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, invoices};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(70_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap()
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
                "vbimp_invoices_{}_{}",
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
        "CREATE TABLE IF NOT EXISTS rails.books_tax_rates (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            rate_bps integer NOT NULL,
            kind varchar NOT NULL DEFAULT 'sales',
            recoverable boolean NOT NULL DEFAULT false,
            collected_account_id bigint,
            reclaimable_account_id bigint,
            is_default boolean NOT NULL DEFAULT false,
            archived boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_services (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            description text,
            default_unit_price_cents bigint,
            revenue_account_id bigint,
            default_tax_rate_id bigint,
            archived boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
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
        "CREATE TABLE IF NOT EXISTS rails.books_segment_types (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            code varchar NOT NULL,
            position integer NOT NULL DEFAULT 0,
            active boolean NOT NULL DEFAULT true,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_segments (
            id bigint PRIMARY KEY,
            segment_type_id bigint NOT NULL,
            parent_id bigint,
            name varchar NOT NULL,
            code varchar NOT NULL,
            active boolean NOT NULL DEFAULT true,
            status integer NOT NULL DEFAULT 0,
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
            reminder_policy_id bigint,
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
    ];
    for stmt in ddl {
        sqlx::query(sqlx::AssertSqlSafe(stmt))
            .execute(pool)
            .await
            .expect("create rails table");
    }
}

fn opts(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        dry_run,
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_invoices_lines_flags_mismatches_and_missing_journal_entries_idempotently() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();

    // Seed team, owner, accounts, contact, tax rate, service, segment, period, and one posted JE.
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Invoice Import Co', $2, 'USD', 1, $3, $3),
                ($4, 'Other Co', $5, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("inv-co-{team_id}"))
    .bind(now)
    .bind(other_team_id)
    .bind(format!("other-co-{other_team_id}"))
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
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 2, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let ar_acct = next_id();
    let rev_acct = next_id();
    sqlx::query(
        "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, name, number, account_type, sub_type, normal_balance, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Accounts Receivable', '1100', 0, 'accounts_receivable', 0, $3, $3),
                ($4, 'Team', $2, 'Service Revenue', '4000', 3, 'income', 1, $3, $3)",
    )
    .bind(ar_acct)
    .bind(team_id)
    .bind(now)
    .bind(rev_acct)
    .execute(&db.pool)
    .await
    .unwrap();

    let contact_id = next_id();
    let other_contact_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Customer One', 0, $3, $3),
                ($4, 'Team', $5, 'Other Customer', 0, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(now)
    .bind(other_contact_id)
    .bind(other_team_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Two sales tax rates: 8.25% (8250) and 8.875% (8875).
    let tax_825 = next_id();
    let tax_8875 = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (id, owner_type, owner_id, name, rate_bps, kind, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'TX 8.25%', 8250, 'sales', $3, $3),
                ($4, 'Team', $2, 'NY 8.875%', 8875, 'sales', $3, $3)",
    )
    .bind(tax_825)
    .bind(team_id)
    .bind(now)
    .bind(tax_8875)
    .execute(&db.pool)
    .await
    .unwrap();

    let service_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
             (id, owner_type, owner_id, name, default_unit_price_cents, revenue_account_id, default_tax_rate_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Consulting', 10000, $3, $4, $5, $5)",
    )
    .bind(service_id)
    .bind(team_id)
    .bind(rev_acct)
    .bind(tax_8875)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let seg_type_id = next_id();
    let seg_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_segment_types (id, owner_type, owner_id, name, code, position, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Location', 'location', 0, $3, $3)",
    )
    .bind(seg_type_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_segments (id, segment_type_id, name, code, status, created_at, updated_at)
         VALUES ($1, $2, 'West', 'west', 1, $3, $3)",
    )
    .bind(seg_id)
    .bind(seg_type_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let period_id = next_id();
    let je_id = next_id();
    let jl1_id = next_id();
    let jl2_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Jan 2026', '2026-01-01', '2026-01-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries
             (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, contact_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-01-15', 'INV-00001', 1, 0, 0, 'normal', $4, $5, $5, $5)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines
             (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 1089, 0, 0, $4, $4),
                ($5, $2, $6, 0, 1089, 1, $4, $4)",
    )
    .bind(jl1_id)
    .bind(je_id)
    .bind(ar_acct)
    .bind(now)
    .bind(jl2_id)
    .bind(rev_acct)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 1: clean posted invoice WITH journal_entry_id, exact matching totals (1000 @ 8.875% = 89 tax, total 1089).
    let inv_clean = next_id();
    let line_clean = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date,
              subtotal_cents, discount_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents,
              journal_entry_id, posted_at, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-00001', 1, '2026-01-15', '2026-02-15',
                 1000, 0, 89, 1089, 0, 1089,
                 $4, $5, 'sync', 'ext-1', $5, $5)",
    )
    .bind(inv_clean)
    .bind(team_id)
    .bind(contact_id)
    .bind(je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines
             (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents,
              tax_rate_id, tax_rate_bps_snapshot, tax_amount_cents, service_id, revenue_account_id, segment_id,
              created_at, updated_at)
         VALUES ($1, $2, 0, 'Advisory', 1.0000, 1000, 1000,
                 $3, 8875, 89, $4, $5, $6, $7, $7)",
    )
    .bind(line_clean)
    .bind(inv_clean)
    .bind(tax_8875)
    .bind(service_id)
    .bind(rev_acct)
    .bind(seg_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 2: posted invoice WITHOUT journal_entry_id AND with Rails truncated line tax
    // ($2.00 @ 8.25% -> Rails stored 16c, VisiBooks recomputes 17c).
    let inv_truncated = next_id();
    let line_truncated = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date,
              subtotal_cents, discount_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents,
              journal_entry_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-00002', 1, '2026-01-16', '2026-02-16',
                 200, 0, 16, 216, 0, 216,
                 NULL, $4, $4, $4)",
    )
    .bind(inv_truncated)
    .bind(team_id)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines
             (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents,
              tax_rate_id, tax_rate_bps_snapshot, tax_amount_cents, created_at, updated_at)
         VALUES ($1, $2, 0, 'Small item', 1.0000, 200, 200, $3, 8250, 16, $4, $4)",
    )
    .bind(line_truncated)
    .bind(inv_truncated)
    .bind(tax_825)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 3: draft invoice using legacy invoice-level `tax_rate_bps` (no line tax rate) ->
    // resolves default_tax_rate_id, preserves stored tax_cents=89, and flags `totals_mismatch`.
    let inv_legacy_header_tax = next_id();
    let line_legacy_header_tax = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, status, issue_date, due_date,
              subtotal_cents, discount_cents, tax_cents, tax_rate_bps, total_cents, amount_paid_cents, balance_due_cents,
              created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 0, '2026-01-17', '2026-02-17',
                 1000, 0, 89, 8875, 1089, 0, 1089,
                 $4, $4)",
    )
    .bind(inv_legacy_header_tax)
    .bind(team_id)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines
             (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents,
              tax_amount_cents, created_at, updated_at)
         VALUES ($1, $2, 0, 'Untaxed line with header tax', 1.0000, 1000, 1000, 0, $3, $3)",
    )
    .bind(line_legacy_header_tax)
    .bind(inv_legacy_header_tax)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 4: void invoice (balance_due = 0).
    let inv_void = next_id();
    let line_void = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date,
              subtotal_cents, discount_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents,
              posted_at, voided_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-00004', 2, '2026-01-18', '2026-02-18',
                 5000, 0, 0, 5000, 0, 0,
                 $4, $4, $4, $4)",
    )
    .bind(inv_void)
    .bind(team_id)
    .bind(contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines
             (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents,
              tax_amount_cents, created_at, updated_at)
         VALUES ($1, $2, 0, 'Cancelled', 1.0000, 5000, 5000, 0, $3, $3)",
    )
    .bind(line_void)
    .bind(inv_void)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 5: bad row (missing contact) -> skipped & flagged without aborting.
    let inv_bad_contact = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, status, issue_date, due_date, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, 0, '2026-01-19', '2026-02-19', $3, $3)",
    )
    .bind(inv_bad_contact)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Invoice 6: belongs to another team -> ignored completely.
    let inv_other_team = next_id();
    sqlx::query(
        "INSERT INTO rails.books_invoices
             (id, owner_type, owner_id, contact_id, status, issue_date, due_date, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 0, '2026-01-19', '2026-02-19', $4, $4)",
    )
    .bind(inv_other_team)
    .bind(other_team_id)
    .bind(other_contact_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run first: rolls everything back.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, true), default_importers())
        .await
        .expect("dry run succeeds");
    assert!(dry.dry_run);
    let dry_inv = dry.table(RAILS_TABLE_INVOICES).unwrap();
    assert_eq!(dry_inv.imported, 4);
    assert_eq!(dry_inv.skipped, 1);

    // Real import.
    let rep = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .expect("import succeeds");
    let company_id = rep.company_id;
    let inv_out = rep.table(RAILS_TABLE_INVOICES).unwrap();
    assert_eq!(inv_out.imported, 4);
    assert_eq!(inv_out.skipped, 1);

    // Verify expected flags:
    // - inv_bad_contact: missing_contact
    // - inv_truncated: without_ledger_entry AND totals_mismatch
    // - inv_legacy_header_tax: totals_mismatch
    // - inv_clean and inv_void: NO flags!
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_bad_contact && f.code == "missing_contact")
    );
    assert!(rep.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_truncated && f.code == "without_ledger_entry"
    }));
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_truncated && f.code == "totals_mismatch")
    );
    assert!(rep.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_legacy_header_tax && f.code == "totals_mismatch"
    }));
    assert!(
        !rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_clean),
        "clean invoice should have no flags: {:?}",
        rep.flagged
    );
    assert!(
        !rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_void),
        "void invoice should have no flags: {:?}",
        rep.flagged
    );

    // Verify stored rows in VisiBooks.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let clean_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICES, inv_clean)
        .await
        .unwrap()
        .unwrap();
    let trunc_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICES, inv_truncated)
        .await
        .unwrap()
        .unwrap();
    let legacy_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICES, inv_legacy_header_tax)
        .await
        .unwrap()
        .unwrap();
    let void_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICES, inv_void)
        .await
        .unwrap()
        .unwrap();
    assert!(
        import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICES, inv_other_team)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICE_LINES, line_clean)
            .await
            .unwrap()
            .is_some()
    );

    // Clean posted invoice preserves all FKs and 8875 snapshot.
    let clean = invoices::get_by_id(&mut tx, clean_uuid).await.unwrap().unwrap();
    assert_eq!(clean.invoice.status, InvoiceStatus::Posted);
    assert_eq!(clean.invoice.invoice_number.as_deref(), Some("INV-00001"));
    assert_eq!(clean.invoice.issue_date, NaiveDate::from_ymd_opt(2026, 1, 15).unwrap());
    assert_eq!(clean.invoice.total_cents, Cents(1089));
    assert!(clean.invoice.journal_entry_id.is_some());
    let clean_lines = invoices::list_lines(&mut tx, clean.invoice.id).await.unwrap();
    assert_eq!(clean_lines.len(), 1);
    assert_eq!(clean_lines[0].tax_rate_millipercent_snapshot, Some(8875));
    assert!(clean_lines[0].service_id.is_some());
    assert!(clean_lines[0].revenue_account_id.is_some());
    assert!(clean_lines[0].segment_id.is_some());

    // Truncated invoice kept Rails's stored 16c tax / 216c total verbatim (NOT silently changed!).
    let trunc = invoices::get_by_id(&mut tx, trunc_uuid).await.unwrap().unwrap();
    assert_eq!(trunc.invoice.status, InvoiceStatus::Posted);
    assert_eq!(trunc.invoice.tax_cents, Cents(16));
    assert_eq!(trunc.invoice.total_cents, Cents(216));
    assert!(trunc.invoice.journal_entry_id.is_none());
    let trunc_lines = invoices::list_lines(&mut tx, trunc.invoice.id).await.unwrap();
    assert_eq!(trunc_lines[0].tax_amount_cents, Cents(16));

    // Legacy header-tax invoice kept stored 89c tax and resolved default_tax_rate_id to NY 8.875%.
    let legacy = invoices::get_by_id(&mut tx, legacy_uuid).await.unwrap().unwrap();
    assert_eq!(legacy.invoice.tax_cents, Cents(89));
    assert!(legacy.invoice.default_tax_rate_id.is_some());

    // Void invoice kept status=void and balance_due_cents=0.
    let voided = invoices::get_by_id(&mut tx, void_uuid).await.unwrap().unwrap();
    assert_eq!(voided.invoice.status, InvoiceStatus::Void);
    assert_eq!(voided.invoice.balance_due_cents, Cents::ZERO);
    tx.commit().await.unwrap();

    // Idempotent re-run: all 4 rows unchanged (0 imported, 0 updated, 5 skipped = 4 unchanged + 1 bad_contact).
    let rep2 = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .expect("re-import succeeds");
    let inv_out2 = rep2.table(RAILS_TABLE_INVOICES).unwrap();
    assert_eq!(inv_out2.imported, 0);
    assert_eq!(inv_out2.updated, 0);
    assert_eq!(inv_out2.skipped, 5);

    // Incremental update:
    // - Allowed payment update on posted invoice succeeds.
    // - Mutating an immutable field (`notes`) on another posted invoice is flagged `immutable_invoice_changed`.
    sqlx::query("UPDATE rails.books_invoices SET amount_paid_cents = 500, balance_due_cents = 589 WHERE id = $1")
        .bind(inv_clean)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.books_invoices SET notes = 'Changed after post' WHERE id = $1")
        .bind(inv_truncated)
        .execute(&db.pool)
        .await
        .unwrap();

    let rep3 = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .expect("incremental re-import succeeds");
    let inv_out3 = rep3.table(RAILS_TABLE_INVOICES).unwrap();
    assert_eq!(inv_out3.updated, 1);
    assert_eq!(inv_out3.skipped, 4); // 2 unchanged + bad_contact + immutable inv_truncated
    assert!(rep3.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_INVOICES && f.rails_id == inv_truncated && f.code == "immutable_invoice_changed"
    }));

    let mut tx = db.store.begin(company_id).await.unwrap();
    let updated_clean = invoices::get_by_id(&mut tx, clean_uuid).await.unwrap().unwrap();
    assert_eq!(updated_clean.invoice.amount_paid_cents, Cents(500));
    assert_eq!(updated_clean.invoice.balance_due_cents, Cents(589));
    tx.commit().await.unwrap();
}
