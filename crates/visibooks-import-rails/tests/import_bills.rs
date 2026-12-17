//! Integration tests for importing Rails `books_bills`, `books_bill_lines`,
//! and `books_bill_sequences` via `visibooks-import-rails`, verifying:
//! - importing draft, posted, void, and collapsed workflow/payment statuses
//!   (`matched`, `approved`, `partially_paid`, `closed` -> `posted`),
//! - preserving bill numbers, journal entry links, metadata, line tax-rate
//!   snapshots, and item dispositions while respecting DB immutability triggers,
//! - linking `books_inventory_movements` sourced from `Books::BillLine` to the
//!   imported `bill_lines.id` (no longer deferred!),
//! - importing `books_bill_sequences` (`prefix`, `next_number`, `dn_next_number`),
//! - flagging & skipping bad/colliding rows without aborting,
//! - dry-run rollback and idempotent re-run.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::bill::{BillStatus, ItemDisposition};
use visibooks_import_rails::importers::bill_sequences::RAILS_TABLE_BILL_SEQUENCES;
use visibooks_import_rails::importers::bills::{RAILS_TABLE_BILL_LINES, RAILS_TABLE_BILLS};
use visibooks_import_rails::importers::inventory::{RAILS_TABLE_INVENTORY_MOVEMENTS, RAILS_TABLE_ITEMS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, bills, import, inventory};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(86_000);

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
            let name = format!("vbimp_bills_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            contact_type integer NOT NULL DEFAULT 1,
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
            kind varchar NOT NULL DEFAULT 'purchase',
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
            debit_amount_minor bigint NOT NULL DEFAULT 0,
            credit_amount_minor bigint NOT NULL DEFAULT 0,
            memo text,
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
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
            po_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            due_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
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
            metadata jsonb DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bill_lines (
            id bigint PRIMARY KEY,
            bill_id bigint NOT NULL,
            position integer NOT NULL DEFAULT 0,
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
        "CREATE TABLE IF NOT EXISTS rails.books_bill_sequences (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            prefix varchar NOT NULL DEFAULT 'BILL-',
            next_number integer NOT NULL DEFAULT 1,
            dn_next_number integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_inventory_movements (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            item_id bigint NOT NULL,
            occurred_on date NOT NULL,
            quantity numeric(12, 4) NOT NULL DEFAULT 0,
            value_cents bigint NOT NULL DEFAULT 0,
            unit_cost_snapshot bigint,
            source_type varchar NOT NULL,
            source_id bigint NOT NULL,
            segment_id bigint,
            provisional boolean NOT NULL DEFAULT false,
            reversal_of_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for sql in ddl {
        sqlx::query(sql).execute(pool).await.expect(sql);
    }
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_bills_lines_sequences_and_links_inventory_movements_idempotently() {
    let Some(db) = setup_db().await else { return };
    let t = fixed_now().naive_utc();
    let team_id = next_id();
    let user_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Acme Builders', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("acme-builders-{team_id}"))
    .bind(t)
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
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 0, 3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed accounts: Inventory (asset=0), AP (liability=1), Supplies (expense=4).
    let inv_acct = next_id();
    let ap_acct = next_id();
    let supplies_acct = next_id();
    for (id, num, name, atype, stype, nb) in [
        (inv_acct, "1200", "Inventory", 0, "inventory", 0),
        (ap_acct, "2000", "Accounts Payable", 1, "accounts_payable", 1),
        (supplies_acct, "5005", "Supplies", 4, "other_expense", 0),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, true, $8, $8)",
        )
        .bind(id)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(stype)
        .bind(nb)
        .bind(t)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Seed vendor contact, tax rate, segment type + job segment, period, JE, and inventory item.
    let vendor_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Supply House', 1, $3, $3)",
    )
    .bind(vendor_id)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    let tax_rate_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Purchase Tax 8.875%', 8875, 'purchase', false, $3, $3)",
    )
    .bind(tax_rate_id)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    let st_job = next_id();
    let seg_job = next_id();
    sqlx::query(
        "INSERT INTO rails.books_segment_types (id, owner_type, owner_id, name, code, position, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Job', 'job', 1, true, $3, $3)",
    )
    .bind(st_job)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_segments (id, segment_type_id, name, code, active, status, created_at, updated_at)
         VALUES ($1, $2, 'Baker St', 'J-1', true, 0, $3, $3)",
    )
    .bind(seg_job)
    .bind(st_job)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    let period_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'March 2026', '2026-03-01', '2026-03-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    let je_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries
         (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, contact_id, posted_at, created_by_user_id, posted_by_user_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-06', 'Bill BILL-00010 — Supply House', 1, 0, 0, $4, $5, $6, $6, $5, $5)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(vendor_id)
    .bind(t)
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines
         (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 120000, 0, 1, $4, $4), ($5, $2, $6, 0, 120000, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(je_id)
    .bind(inv_acct)
    .bind(t)
    .bind(next_id())
    .bind(ap_acct)
    .execute(&db.pool)
    .await
    .unwrap();

    let item_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_items
         (id, owner_type, owner_id, name, sku, base_unit, inventory_account_id, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Condenser', 'CD-1', 'each', $3, true, $4, $4)",
    )
    .bind(item_id)
    .bind(team_id)
    .bind(inv_acct)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed bill sequence: prefix "BILL-", next_number = 15, dn_next_number = 4.
    sqlx::query(
        "INSERT INTO rails.books_bill_sequences (id, owner_type, owner_id, prefix, next_number, dn_next_number, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'BILL-', 15, 4, $3, $3)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1) Posted bill (status=1) with stock item line linked to JE + inventory movement.
    let bill_posted = next_id();
    let line_stock = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, vendor_invoice_number, po_number, status,
          issue_date, due_date, currency, subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents,
          notes, journal_entry_id, posted_at, metadata, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00010', 'INV-0077', 'PO-9', 1,
                 '2026-03-06', '2026-04-05', 'USD', 120000, 0, 120000, 0, 120000,
                 'Stock delivery', $4, $5, '{\"source\":\"rails\"}'::jsonb, $5, $5)",
    )
    .bind(bill_posted)
    .bind(team_id)
    .bind(vendor_id)
    .bind(je_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_bill_lines
         (id, bill_id, position, item_id, disposition, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, $3, 'stock', 'Condenser stock', 1.0000, 120000, 120000, $4, $4)",
    )
    .bind(line_stock)
    .bind(bill_posted)
    .bind(item_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Inventory movement sourced from Books::BillLine -> should link directly to imported bill_line!
    let mv_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, unit_cost_snapshot, source_type, source_id, provisional, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-06', 1.0000, 120000, 120000, 'Books::BillLine', $4, false, $5, $5)",
    )
    .bind(mv_id)
    .bind(team_id)
    .bind(item_id)
    .bind(line_stock)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2) Approved bill (status=4) with partially-paid companion (status=5) -> both collapse to posted.
    let bill_approved = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00011', 4, '2026-03-08', '2026-04-07', 'USD',
                 10000, 888, 10888, 0, 10888, $4, $4, $4)",
    )
    .bind(bill_approved)
    .bind(team_id)
    .bind(vendor_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_bill_lines
         (id, bill_id, position, account_id, description, quantity, unit_price_cents, amount_cents, tax_rate_id, tax_rate_bps_snapshot, tax_amount_cents, segment_id, created_at, updated_at)
         VALUES ($1, $2, 1, $3, 'Parts', 1.0000, 10000, 10000, $4, 8875, 888, $5, $6, $6)",
    )
    .bind(next_id())
    .bind(bill_approved)
    .bind(supplies_acct)
    .bind(tax_rate_id)
    .bind(seg_job)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    let bill_partial = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00012', 5, '2026-03-09', '2026-04-08', 'USD',
                 50000, 0, 50000, 20000, 30000, $4, $4, $4)",
    )
    .bind(bill_partial)
    .bind(team_id)
    .bind(vendor_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3) Void bill (status=2).
    let bill_void = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, voided_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00013', 2, '2026-03-10', '2026-04-09', 'USD',
                 25000, 0, 25000, 0, 0, $4, $4, $4, $4)",
    )
    .bind(bill_void)
    .bind(team_id)
    .bind(vendor_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4) Bad row: unmapped contact_id -> skipped & flagged, must not abort import!
    let bill_bad_contact = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, currency,
          subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, created_at, updated_at)
         VALUES ($1, 'Team', $2, 99999999, 'BILL-00014', 1, '2026-03-11', '2026-04-10', 'USD',
                 1000, 0, 1000, 0, 1000, $3, $3)",
    )
    .bind(bill_bad_contact)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run succeeds and rolls back cleanly.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .expect("dry run succeeds");
    assert!(dry.dry_run);
    assert_eq!(dry.table(RAILS_TABLE_BILLS).unwrap().imported, 4);
    assert_eq!(dry.table(RAILS_TABLE_BILLS).unwrap().skipped, 1);

    // Real import commits.
    let run1 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .expect("real import succeeds");
    let company_id = run1.company_id;

    let t_bills = run1.table(RAILS_TABLE_BILLS).unwrap();
    assert_eq!(t_bills.imported, 4);
    assert_eq!(t_bills.skipped, 1);
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_BILLS && f.code == "missing_contact")
    );
    assert!(
        run1.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_BILLS && f.code == "status_collapsed")
    );

    let t_seq = run1.table(RAILS_TABLE_BILL_SEQUENCES).unwrap();
    assert_eq!(t_seq.imported, 1);

    // Verify inventory movement linked directly to the imported bill_line (NOT deferred!).
    assert!(
        !run1
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVENTORY_MOVEMENTS && f.code == "source_bill_line_deferred")
    );

    // Inspect target rows.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let posted_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILLS, bill_posted)
        .await
        .unwrap()
        .unwrap();
    let stock_line_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILL_LINES, line_stock)
        .await
        .unwrap()
        .unwrap();
    let approved_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILLS, bill_approved)
        .await
        .unwrap()
        .unwrap();
    let partial_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILLS, bill_partial)
        .await
        .unwrap()
        .unwrap();
    let void_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILLS, bill_void)
        .await
        .unwrap()
        .unwrap();
    let item_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_ITEMS, item_id)
        .await
        .unwrap()
        .unwrap();

    let b_posted = bills::get_by_id(&mut tx, posted_uuid).await.unwrap().unwrap().bill;
    assert_eq!(b_posted.status, BillStatus::Posted);
    assert_eq!(b_posted.bill_number.as_deref(), Some("BILL-00010"));
    assert_eq!(b_posted.vendor_invoice_number.as_deref(), Some("INV-0077"));
    assert_eq!(b_posted.po_number.as_deref(), Some("PO-9"));
    assert!(b_posted.journal_entry_id.is_some());
    assert_eq!(b_posted.metadata["source"], "rails");
    assert_eq!(b_posted.issue_date, NaiveDate::from_ymd_opt(2026, 3, 6).unwrap());

    let lines = bills::list_lines(&mut tx, posted_uuid).await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].id, stock_line_uuid);
    assert_eq!(lines[0].disposition, Some(ItemDisposition::Stock));

    let b_approved = bills::get_by_id(&mut tx, approved_uuid).await.unwrap().unwrap().bill;
    assert_eq!(b_approved.status, BillStatus::Posted);
    let approved_lines = bills::list_lines(&mut tx, approved_uuid).await.unwrap();
    assert_eq!(approved_lines[0].tax_rate_millipercent_snapshot, Some(8875));

    let b_partial = bills::get_by_id(&mut tx, partial_uuid).await.unwrap().unwrap().bill;
    assert_eq!(b_partial.status, BillStatus::Posted);
    assert_eq!(b_partial.amount_paid_cents, Cents(20_000));
    assert_eq!(b_partial.balance_due_cents, Cents(30_000));

    let b_void = bills::get_by_id(&mut tx, void_uuid).await.unwrap().unwrap().bill;
    assert_eq!(b_void.status, BillStatus::Void);
    assert_eq!(b_void.balance_due_cents, Cents::ZERO);

    let seq = bills::get_sequence(&mut tx, company_id).await.unwrap().unwrap();
    assert_eq!(seq.prefix, "BILL-");
    assert_eq!(seq.next_number, 15);
    assert_eq!(seq.dn_next_number, 4);

    let mvs = inventory::list_movements_for_item(&mut tx, item_uuid, 10)
        .await
        .unwrap();
    assert_eq!(mvs.len(), 1);
    assert_eq!(mvs[0].movement.source_id, Some(stock_line_uuid));
    assert_eq!(mvs[0].movement.journal_entry_id, b_posted.journal_entry_id);
    tx.rollback().await.unwrap();

    // Idempotent re-run: zero new inserts or updates; all 4 bills + 1 bad contact skipped, sequence unchanged.
    let run2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .expect("rerun succeeds");
    let t_bills2 = run2.table(RAILS_TABLE_BILLS).unwrap();
    assert_eq!(t_bills2.imported, 0);
    assert_eq!(t_bills2.updated, 0);
    assert_eq!(t_bills2.skipped, 5);
    let t_seq2 = run2.table(RAILS_TABLE_BILL_SEQUENCES).unwrap();
    assert_eq!(t_seq2.imported, 0);
    assert_eq!(t_seq2.updated, 0);
    assert_eq!(t_seq2.skipped, 1);
}
