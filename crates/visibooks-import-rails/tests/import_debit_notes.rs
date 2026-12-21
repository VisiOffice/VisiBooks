//! Integration tests for importing Rails `books_debit_notes`,
//! `books_debit_note_lines`, and `books_debit_applications` via
//! `visibooks-import-rails`, including linking `Books::DebitNoteLine` inventory
//! movements through `import_id_map`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::debit_note::DebitNoteStatus;
use visibooks_domain::inventory::MovementSourceType;
use visibooks_domain::payment::ApplicationStatus;
use visibooks_import_rails::importers::debit_notes::{RAILS_TABLE_DEBIT_APPLICATIONS, RAILS_TABLE_DEBIT_NOTES};
use visibooks_import_rails::importers::inventory::{RAILS_TABLE_DEBIT_NOTE_LINES, RAILS_TABLE_INVENTORY_MOVEMENTS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, debit_notes, import, inventory};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(90_000);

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
                "vbimp_debit_notes_{}_{}",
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
            contact_type integer NOT NULL DEFAULT 1,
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
            kind varchar NOT NULL DEFAULT 'purchase',
            recoverable boolean NOT NULL DEFAULT false,
            is_default boolean NOT NULL DEFAULT false,
            collected_account_id bigint,
            reclaimable_account_id bigint,
            archived boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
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
            status integer NOT NULL DEFAULT 1,
            entry_type integer NOT NULL DEFAULT 0,
            source integer NOT NULL DEFAULT 0,
            kind varchar NOT NULL DEFAULT 'normal',
            contact_id bigint,
            csv_upload_id bigint,
            created_by_user_id bigint,
            posted_at timestamp,
            posted_by_user_id bigint,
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
            position integer NOT NULL DEFAULT 1,
            debit_amount_minor bigint NOT NULL DEFAULT 0,
            credit_amount_minor bigint NOT NULL DEFAULT 0,
            memo text,
            contact_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_items (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            sku varchar,
            base_unit varchar NOT NULL DEFAULT 'each',
            default_cost_cents bigint,
            inventory_account_id bigint,
            cogs_account_id bigint,
            active boolean NOT NULL DEFAULT true,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bills (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            bill_number varchar,
            vendor_invoice_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            due_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            po_number varchar,
            subtotal_cents bigint NOT NULL DEFAULT 0,
            tax_cents bigint NOT NULL DEFAULT 0,
            total_cents bigint NOT NULL DEFAULT 0,
            amount_paid_cents bigint NOT NULL DEFAULT 0,
            balance_due_cents bigint NOT NULL DEFAULT 0,
            notes text,
            journal_entry_id bigint,
            posted_at timestamp,
            voided_at timestamp,
            external_source varchar,
            external_id varchar,
            metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bill_lines (
            id bigint PRIMARY KEY,
            bill_id bigint NOT NULL,
            position integer NOT NULL DEFAULT 1,
            account_id bigint,
            item_id bigint,
            disposition varchar,
            description text,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0,
            unit_price_cents bigint NOT NULL,
            amount_cents bigint NOT NULL,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents integer NOT NULL DEFAULT 0,
            segment_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_debit_notes (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            debit_note_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            reason varchar,
            notes text,
            subtotal_cents bigint NOT NULL DEFAULT 0,
            tax_cents bigint NOT NULL DEFAULT 0,
            total_cents bigint NOT NULL DEFAULT 0,
            amount_applied_cents bigint NOT NULL DEFAULT 0,
            balance_remaining_cents bigint NOT NULL DEFAULT 0,
            journal_entry_id bigint,
            posted_at timestamp,
            voided_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_debit_note_lines (
            id bigint PRIMARY KEY,
            debit_note_id bigint NOT NULL,
            position integer NOT NULL DEFAULT 1,
            account_id bigint,
            item_id bigint,
            description text,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0,
            unit_price_cents bigint NOT NULL,
            amount_cents bigint NOT NULL,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_debit_applications (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            debit_note_id bigint NOT NULL,
            bill_id bigint NOT NULL,
            amount_cents bigint NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_inventory_movements (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            item_id bigint NOT NULL,
            occurred_on date NOT NULL,
            quantity numeric(12, 4) NOT NULL,
            value_cents bigint NOT NULL,
            unit_cost_snapshot bigint,
            source_type varchar NOT NULL,
            source_id bigint,
            segment_id bigint,
            provisional boolean NOT NULL DEFAULT false,
            reversal_of_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create rails DDL");
    }
}

#[tokio::test]
async fn imports_debit_notes_lines_applications_and_links_inventory_movements_idempotently() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let vendor_id = next_id();
    let ap_id = next_id();
    let exp_id = next_id();
    let inv_acct_id = next_id();
    let cogs_acct_id = next_id();
    let input_tax_acct_id = next_id();
    let tax_rate_id = next_id();
    let period_id = next_id();
    let item_id = next_id();
    let bill_id = next_id();
    let bill_line_id = next_id();
    let dn_je_id = next_id();
    let dn_posted_id = next_id();
    let dn_line_item_id = next_id();
    let dn_line_exp_id = next_id();
    let dn_draft_id = next_id();
    let dn_void_id = next_id();
    let dn_bad_contact_id = next_id();
    let dn_dup_num_id = next_id();
    let da_valid_id = next_id();
    let da_over_id = next_id();
    let da_nonpos_id = next_id();
    let mv_dn_id = next_id();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $4)")
        .bind(team_id)
        .bind("DN Import Co")
        .bind(format!("dn-import-{team_id}"))
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)")
        .bind(user_id)
        .bind(format!("dn-{user_id}@example.test"))
        .bind("Owner")
        .bind(format!("owner-{user_id}"))
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at) VALUES ($1, $2, $3, 0, $4, $4)")
        .bind(mem_id)
        .bind(team_id)
        .bind(user_id)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();

    // Accounts: AP, Expense, Inventory, COGS, Input Tax Receivable.
    for (aid, num, name, atype, stype, norm) in [
        (ap_id, "2000", "Accounts Payable", 1, "accounts_payable", 1),
        (exp_id, "6100", "Supplies", 4, "other_expense", 0),
        (inv_acct_id, "1200", "Inventory", 0, "inventory", 0),
        (cogs_acct_id, "5000", "COGS", 4, "cogs", 0),
        (input_tax_acct_id, "1350", "Input Tax Receivable", 0, "other_asset", 0),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(stype)
        .bind(norm)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'March 2026', '2026-03-01', '2026-03-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Parts Vendor', 1, $3, $3)",
    )
    .bind(vendor_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_tax_rates
         (id, owner_type, owner_id, name, rate_bps, kind, recoverable, reclaimable_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'VAT 10%', 10000, 'purchase', true, $3, $4, $4)",
    )
    .bind(tax_rate_id)
    .bind(team_id)
    .bind(input_tax_acct_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_items
         (id, owner_type, owner_id, name, sku, inventory_account_id, cogs_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Condenser', 'CD-90', $3, $4, $5, $5)",
    )
    .bind(item_id)
    .bind(team_id)
    .bind(inv_acct_id)
    .bind(cogs_acct_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Posted JE for the posted debit note.
    sqlx::query(
        "INSERT INTO rails.books_journal_entries
         (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, contact_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-15', 'Debit Note DN-00001', 1, 0, 0, $4, $5, $5, $5)",
    )
    .bind(dn_je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    for (pos, aid, dr, cr) in [
        (1, ap_id, 32_000i64, 0i64),
        (2, inv_acct_id, 0, 20_000),
        (3, exp_id, 0, 10_000),
        (4, input_tax_acct_id, 0, 2_000),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_journal_lines
             (id, journal_entry_id, account_id, position, debit_amount_minor, credit_amount_minor, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(dn_je_id)
        .bind(aid)
        .bind(pos)
        .bind(dr)
        .bind(cr)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Bill of $500.
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00001', 1, '2026-03-01', '2026-03-31', 'USD',
                 50000, 0, 50000, 32000, 18000, $4, $4, $4)",
    )
    .bind(bill_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_bill_lines
         (id, bill_id, position, account_id, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, $3, 'Bill line', 1.0, 50000, 50000, $4, $4)",
    )
    .bind(bill_line_id)
    .bind(bill_id)
    .bind(exp_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Posted debit note DN-00001 ($320 total, $320 applied, $0 remaining) with item line + expense line.
    sqlx::query(
        "INSERT INTO rails.books_debit_notes
         (id, owner_type, owner_id, contact_id, debit_note_number, status, issue_date, currency,
          reason, subtotal_cents, tax_cents, total_cents, amount_applied_cents, balance_remaining_cents,
          journal_entry_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'DN-00001', 1, '2026-03-15', 'USD',
                 'Returned unit', 30000, 2000, 32000, 32000, 0, $4, $5, $5, $5)",
    )
    .bind(dn_posted_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(dn_je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_note_lines
         (id, debit_note_id, position, item_id, description, quantity, unit_price_cents, amount_cents,
          tax_rate_id, tax_rate_bps_snapshot, tax_amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, $3, 'Returned condenser', 2.0, 10000, 20000, $4, 10000, 2000, $5, $5)",
    )
    .bind(dn_line_item_id)
    .bind(dn_posted_id)
    .bind(item_id)
    .bind(tax_rate_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_note_lines
         (id, debit_note_id, position, account_id, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 2, $3, 'Restocking credit', 1.0, 10000, 10000, $4, $4)",
    )
    .bind(dn_line_exp_id)
    .bind(dn_posted_id)
    .bind(exp_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Draft debit note + 3. Void debit note.
    sqlx::query(
        "INSERT INTO rails.books_debit_notes
         (id, owner_type, owner_id, contact_id, status, issue_date, currency, subtotal_cents, tax_cents, total_cents, balance_remaining_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 0, '2026-03-16', 'USD', 5000, 0, 5000, 5000, $4, $4)",
    )
    .bind(dn_draft_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_notes
         (id, owner_type, owner_id, contact_id, debit_note_number, status, issue_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_applied_cents, balance_remaining_cents,
          posted_at, voided_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'DN-00002', 2, '2026-03-17', 'USD', 4000, 0, 4000, 0, 0, $4, $4, $4, $4)",
    )
    .bind(dn_void_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Bad rows: missing contact and duplicate debit_note_number (flagged, never aborting).
    sqlx::query(
        "INSERT INTO rails.books_debit_notes
         (id, owner_type, owner_id, contact_id, status, issue_date, currency, total_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, 0, '2026-03-18', 'USD', 1000, $3, $3)",
    )
    .bind(dn_bad_contact_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_notes
         (id, owner_type, owner_id, contact_id, debit_note_number, status, issue_date, currency, total_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'DN-00001', 1, '2026-03-19', 'USD', 1000, $4, $4)",
    )
    .bind(dn_dup_num_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Applications: one valid ($320), one over-applying (flagged), one non-positive (flagged).
    sqlx::query(
        "INSERT INTO rails.books_debit_applications
         (id, owner_type, owner_id, debit_note_id, bill_id, amount_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 32000, $5, $5)",
    )
    .bind(da_valid_id)
    .bind(team_id)
    .bind(dn_posted_id)
    .bind(bill_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_applications
         (id, owner_type, owner_id, debit_note_id, bill_id, amount_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 1000, $5, $5)",
    )
    .bind(da_over_id)
    .bind(team_id)
    .bind(dn_posted_id)
    .bind(bill_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_debit_applications
         (id, owner_type, owner_id, debit_note_id, bill_id, amount_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 0, $5, $5)",
    )
    .bind(da_nonpos_id)
    .bind(team_id)
    .bind(dn_posted_id)
    .bind(bill_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Inventory movement sourced from Books::DebitNoteLine -> must resolve to imported line UUID!
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, unit_cost_snapshot,
          source_type, source_id, provisional, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-15', -2.0, -20000, 10000,
                 'Books::DebitNoteLine', $4, false, $5, $5)",
    )
    .bind(mv_dn_id)
    .bind(team_id)
    .bind(item_id)
    .bind(dn_line_item_id)
    .bind(now)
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
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("first import succeeds");

    let dn_out = report
        .table(RAILS_TABLE_DEBIT_NOTES)
        .expect("debit_notes outcome");
    assert_eq!(dn_out.imported, 3, "outcome: {dn_out:?}");
    assert_eq!(dn_out.skipped, 2, "outcome: {dn_out:?}");
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_DEBIT_NOTES && f.code == "missing_contact")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_DEBIT_NOTES && f.code == "duplicate_debit_note_number")
    );

    let da_out = report
        .table(RAILS_TABLE_DEBIT_APPLICATIONS)
        .expect("debit_applications outcome");
    assert_eq!(da_out.imported, 1, "outcome: {da_out:?}");
    assert_eq!(da_out.skipped, 2, "outcome: {da_out:?}");
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_DEBIT_APPLICATIONS && f.code == "non_positive_amount")
    );

    let mv_out = report
        .table(RAILS_TABLE_INVENTORY_MOVEMENTS)
        .expect("inventory_movements outcome");
    assert_eq!(mv_out.imported, 1);
    assert!(
        !report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVENTORY_MOVEMENTS && f.code == "source_debit_note_line_deferred"),
        "debit note line movement must resolve immediately, not defer: {:?}",
        report.flagged
    );

    // Inspect target rows under company RLS.
    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();

    let mapped_dn_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_DEBIT_NOTES, dn_posted_id)
        .await
        .unwrap()
        .expect("posted debit note mapped");
    let mapped_line_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_DEBIT_NOTE_LINES, dn_line_item_id)
        .await
        .unwrap()
        .expect("debit note line mapped");
    let mapped_void_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_DEBIT_NOTES, dn_void_id)
        .await
        .unwrap()
        .expect("void debit note mapped");
    let mapped_item_id = import::lookup_id(&mut tx, company_id, "books_items", item_id)
        .await
        .unwrap()
        .expect("item mapped");

    let dn_row = debit_notes::get_by_id(&mut tx, mapped_dn_id).await.unwrap().unwrap();
    assert_eq!(dn_row.debit_note.debit_note_number.as_deref(), Some("DN-00001"));
    assert_eq!(dn_row.debit_note.status, DebitNoteStatus::Posted);
    assert_eq!(dn_row.debit_note.total_cents, Cents(32_000));
    assert_eq!(dn_row.debit_note.amount_applied_cents, Cents(32_000));
    assert_eq!(dn_row.debit_note.balance_remaining_cents, Cents::ZERO);

    let lines = debit_notes::list_lines(&mut tx, mapped_dn_id).await.unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].id, mapped_line_id);
    assert_eq!(lines[0].tax_rate_millipercent_snapshot, Some(10_000));

    let apps = debit_notes::list_applications_for_debit_note(&mut tx, mapped_dn_id)
        .await
        .unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].application.amount_cents, Cents(32_000));
    assert_eq!(apps[0].application.status, ApplicationStatus::Active);
    assert_eq!(
        apps[0].application.applied_on,
        NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()
    );

    let void_row = debit_notes::get_by_id(&mut tx, mapped_void_id).await.unwrap().unwrap();
    assert_eq!(void_row.debit_note.status, DebitNoteStatus::Void);

    // Inventory movement links directly to mapped_line_id!
    let movements = inventory::list_movements_for_item(&mut tx, mapped_item_id, 50)
        .await
        .unwrap();
    assert_eq!(movements.len(), 1);
    assert_eq!(movements[0].movement.source_type, MovementSourceType::DebitNoteLine);
    assert_eq!(movements[0].movement.source_id, Some(mapped_line_id));
    assert!(movements[0].movement.journal_entry_id.is_some());
    tx.commit().await.unwrap();

    // Idempotency: second run imports nothing and updates nothing.
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("second import succeeds");
    let dn_out2 = report2.table(RAILS_TABLE_DEBIT_NOTES).unwrap();
    assert_eq!(dn_out2.imported, 0);
    assert_eq!(dn_out2.updated, 0);

    let da_out2 = report2.table(RAILS_TABLE_DEBIT_APPLICATIONS).unwrap();
    assert_eq!(da_out2.imported, 0);
    assert_eq!(da_out2.updated, 0);
}
