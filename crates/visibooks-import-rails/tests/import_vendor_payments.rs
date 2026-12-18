//! Integration tests for importing Rails `books_vendor_payments` and
//! `books_bill_applications` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::payment::{ApplicationStatus, GlStatus};
use visibooks_domain::vendor_payment::{VendorPaymentMethod, VendorPaymentStatus};
use visibooks_import_rails::importers::vendor_payments::{RAILS_TABLE_BILL_APPLICATIONS, RAILS_TABLE_VENDOR_PAYMENTS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, vendor_payments};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(88_000);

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
                "vbimp_vpayments_{}_{}",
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
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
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
            status integer NOT NULL DEFAULT 1,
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
            position integer NOT NULL DEFAULT 0,
            account_id bigint,
            item_id bigint,
            disposition varchar,
            description text,
            quantity numeric(12,4) NOT NULL DEFAULT 1.0000,
            unit_price_cents bigint NOT NULL DEFAULT 0,
            amount_cents bigint NOT NULL DEFAULT 0,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents bigint NOT NULL DEFAULT 0,
            segment_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_vendor_payments (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            paid_at timestamp NOT NULL,
            amount_cents bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            method integer NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 1,
            payment_reference varchar,
            notes text,
            duplicate_of_vendor_payment_id bigint,
            journal_entry_id bigint,
            gl_status varchar,
            gl_error varchar,
            external_source varchar,
            external_id varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bill_applications (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            vendor_payment_id bigint NOT NULL,
            bill_id bigint NOT NULL,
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
        sqlx::query(stmt).execute(pool).await.expect("execute rails ddl");
    }
}

#[tokio::test]
async fn imports_vendor_payments_legacy_methods_duplicates_and_bill_applications_idempotently() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let ap_acct = next_id();
    let clearing_acct = next_id();
    let exp_acct = next_id();
    let period_id = next_id();
    let vendor_id = next_id();
    let je_id = next_id();
    let bill_id = next_id();

    let vp_orig = next_id();
    let vp_dup_forward = next_id();
    let vp_legacy_webhook = next_id();
    let vp_legacy_credit = next_id();
    let vp_bad_amount = next_id();
    let vp_bad_contact = next_id();
    let vp_dup_ext = next_id();

    let ba_active = next_id();
    let ba_reversed = next_id();
    let ba_voided = next_id();
    let ba_dup_active = next_id();
    let ba_missing_bill = next_id();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, $2, $3, $4, $4)")
        .bind(team_id)
        .bind("VP Import Co")
        .bind(format!("vp-import-{team_id}"))
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Alice', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@vp.test"))
    .bind(format!("alice-{user_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    for (aid, num, name, atype, st, nb) in [
        (ap_acct, "2000", "Accounts Payable", 1, "accounts_payable", 1),
        (clearing_acct, "1050", "Undeposited Funds", 0, "cash", 0),
        (exp_acct, "5000", "Hauling", 4, "other_expense", 0),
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
        .bind(st)
        .bind(nb)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods
         (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'March 2026', '2026-03-01', '2026-03-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts
         (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Acme Disposal', 1, $3, $3)",
    )
    .bind(vendor_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Posted clearing JE for vp_orig
    sqlx::query(
        "INSERT INTO rails.books_journal_entries
         (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, contact_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-20', 'Vendor payment', 1, 0, 1, $4, $5, $5, $5)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();
    for (acct, dr, cr, pos) in [(ap_acct, 50_000i64, 0i64, 1), (clearing_acct, 0, 50_000, 2)] {
        sqlx::query(
            "INSERT INTO rails.books_journal_lines
             (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(je_id)
        .bind(acct)
        .bind(dr)
        .bind(cr)
        .bind(pos)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Posted bill
    sqlx::query(
        "INSERT INTO rails.books_bills
         (id, owner_type, owner_id, contact_id, bill_number, status, issue_date, due_date, subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'BILL-00001', 1, '2026-03-01', '2026-03-31', 50000, 0, 50000, 50000, 0, $4, $4, $4)",
    )
    .bind(bill_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Forward self-reference: vp_dup_forward has a LOWER id? Let's test forward reference
    // explicitly by pointing vp_orig's sibling (vp_dup_forward has lower id than vp_legacy_webhook).
    let paid_ts = Utc.with_ymd_and_hms(2026, 3, 20, 0, 0, 0).unwrap().naive_utc();

    // 1. vp_orig: confirmed ACH with JE, gl_status = posted, external_source/external_id.
    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status, payment_reference,
          journal_entry_id, gl_status, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 50000, 'usd', 2, 1, 'ACH-42', $5, 'posted', 'sync', 'ext-1', $6, $6)",
    )
    .bind(vp_orig)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(je_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. vp_dup_forward: points FORWARD to vp_legacy_webhook (higher id), gl_status = failed.
    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status,
          duplicate_of_vendor_payment_id, gl_status, gl_error, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 25000, 'USD', 1, 0, $5, 'failed', 'Period is closed', $6, $6)",
    )
    .bind(vp_dup_forward)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(vp_legacy_webhook)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. vp_legacy_webhook: legacy method = 6 (webhook -> mapped to other + flagged).
    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 15000, 'USD', 6, 1, $5, $5)",
    )
    .bind(vp_legacy_webhook)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. vp_legacy_credit: legacy method = 7 (credit -> mapped to other + flagged), duplicate_of = vp_orig (backward ref).
    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status, duplicate_of_vendor_payment_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 10000, 'USD', 7, 2, $5, $6, $6)",
    )
    .bind(vp_legacy_credit)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(vp_orig)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5-7. Bad vendor payment rows (must be flagged & skipped without aborting).
    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 0, 'USD', 0, 1, $5, $5)",
    )
    .bind(vp_bad_amount)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, $3, 5000, 'USD', 0, 1, $4, $4)",
    )
    .bind(vp_bad_contact)
    .bind(team_id)
    .bind(paid_ts)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_vendor_payments
         (id, owner_type, owner_id, contact_id, paid_at, amount_cents, currency, method, status,
          external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 5000, 'USD', 0, 1, 'sync', 'ext-1', $5, $5)",
    )
    .bind(vp_dup_ext)
    .bind(team_id)
    .bind(vendor_id)
    .bind(paid_ts)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bill applications: active, reversed (1->voided), voided (2->voided), duplicate active, missing bill.
    sqlx::query(
        "INSERT INTO rails.books_bill_applications
         (id, owner_type, owner_id, vendor_payment_id, bill_id, amount_cents, lifecycle_status, created_by_user_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 50000, 0, $5, $6, $6)",
    )
    .bind(ba_active)
    .bind(team_id)
    .bind(vp_orig)
    .bind(bill_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_bill_applications
         (id, owner_type, owner_id, vendor_payment_id, bill_id, amount_cents, lifecycle_status,
          created_by_user_id, ended_at, ended_by_user_id, end_reason, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 10000, 1, $5, $6, $5, 'reversed_test', $6, $6)",
    )
    .bind(ba_reversed)
    .bind(team_id)
    .bind(vp_orig)
    .bind(bill_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Voided with missing ended_at & end_reason -> defaulted & flagged.
    sqlx::query(
        "INSERT INTO rails.books_bill_applications
         (id, owner_type, owner_id, vendor_payment_id, bill_id, amount_cents, lifecycle_status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 5000, 2, $5, $5)",
    )
    .bind(ba_voided)
    .bind(team_id)
    .bind(vp_legacy_credit)
    .bind(bill_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Duplicate active application for (vp_orig, bill_id) -> flagged & skipped.
    sqlx::query(
        "INSERT INTO rails.books_bill_applications
         (id, owner_type, owner_id, vendor_payment_id, bill_id, amount_cents, lifecycle_status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 1000, 0, $5, $5)",
    )
    .bind(ba_dup_active)
    .bind(team_id)
    .bind(vp_orig)
    .bind(bill_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Missing bill -> flagged & skipped.
    sqlx::query(
        "INSERT INTO rails.books_bill_applications
         (id, owner_type, owner_id, vendor_payment_id, bill_id, amount_cents, lifecycle_status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 888888888, 1000, 0, $4, $4)",
    )
    .bind(ba_missing_bill)
    .bind(team_id)
    .bind(vp_orig)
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

    // Run 1: import everything.
    let report1 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import run 1");
    let company_id = report1.company_id;

    let vp_out = report1
        .table(RAILS_TABLE_VENDOR_PAYMENTS)
        .expect("vendor_payments outcome");
    assert_eq!(vp_out.imported, 4);
    assert_eq!(vp_out.skipped, 3);
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_VENDOR_PAYMENTS && f.rails_id == vp_legacy_webhook && f.code == "legacy_method_mapped"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_VENDOR_PAYMENTS && f.rails_id == vp_legacy_credit && f.code == "legacy_method_mapped"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_VENDOR_PAYMENTS && f.rails_id == vp_bad_amount && f.code == "non_positive_amount"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_VENDOR_PAYMENTS && f.rails_id == vp_bad_contact && f.code == "missing_contact"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_VENDOR_PAYMENTS && f.rails_id == vp_dup_ext && f.code == "duplicate_external_id"
    }));

    let ba_out = report1
        .table(RAILS_TABLE_BILL_APPLICATIONS)
        .expect("bill_applications outcome");
    assert_eq!(ba_out.imported, 3);
    assert_eq!(ba_out.skipped, 2);
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BILL_APPLICATIONS && f.rails_id == ba_reversed && f.code == "reversed_mapped_to_voided"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BILL_APPLICATIONS && f.rails_id == ba_voided && f.code == "missing_voided_at"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BILL_APPLICATIONS && f.rails_id == ba_voided && f.code == "missing_void_reason"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BILL_APPLICATIONS
            && f.rails_id == ba_dup_active
            && f.code == "duplicate_active_application"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BILL_APPLICATIONS && f.rails_id == ba_missing_bill && f.code == "missing_bill"
    }));

    // Inspect target VisiBooks records.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let vp_orig_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vp_orig)
        .await
        .unwrap()
        .unwrap();
    let vp_dup_fwd_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vp_dup_forward)
        .await
        .unwrap()
        .unwrap();
    let vp_webhook_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vp_legacy_webhook)
        .await
        .unwrap()
        .unwrap();
    let vp_credit_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vp_legacy_credit)
        .await
        .unwrap()
        .unwrap();

    let orig = vendor_payments::get_by_id(&mut tx, vp_orig_uuid)
        .await
        .unwrap()
        .unwrap()
        .payment;
    assert_eq!(orig.amount_cents, Cents(50_000));
    assert_eq!(orig.currency, "USD");
    assert_eq!(orig.method, VendorPaymentMethod::Ach);
    assert_eq!(orig.status, VendorPaymentStatus::Confirmed);
    assert_eq!(orig.gl_status, Some(GlStatus::Posted));
    assert!(orig.journal_entry_id.is_some());
    assert_eq!(orig.originated_from.as_deref(), Some("sync"));

    let fwd = vendor_payments::get_by_id(&mut tx, vp_dup_fwd_uuid)
        .await
        .unwrap()
        .unwrap()
        .payment;
    assert_eq!(fwd.duplicate_of_vendor_payment_id, Some(vp_webhook_uuid));
    assert_eq!(fwd.gl_status, Some(GlStatus::Failed));
    assert_eq!(fwd.gl_error.as_deref(), Some("Period is closed"));

    let wh = vendor_payments::get_by_id(&mut tx, vp_webhook_uuid)
        .await
        .unwrap()
        .unwrap()
        .payment;
    assert_eq!(wh.method, VendorPaymentMethod::Other);

    let cr = vendor_payments::get_by_id(&mut tx, vp_credit_uuid)
        .await
        .unwrap()
        .unwrap()
        .payment;
    assert_eq!(cr.method, VendorPaymentMethod::Other);
    assert_eq!(cr.status, VendorPaymentStatus::Void);
    assert_eq!(cr.duplicate_of_vendor_payment_id, Some(vp_orig_uuid));

    let apps = vendor_payments::list_applications_for_payment(&mut tx, vp_orig_uuid)
        .await
        .unwrap();
    assert_eq!(apps.len(), 2);
    assert_eq!(apps[0].application.status, ApplicationStatus::Active);
    assert_eq!(
        apps[0].application.applied_on,
        NaiveDate::from_ymd_opt(2026, 3, 20).unwrap()
    );
    assert_eq!(apps[1].application.status, ApplicationStatus::Voided);
    assert_eq!(apps[1].application.void_reason.as_deref(), Some("reversed_test"));
    tx.commit().await.unwrap();

    // Run 2: idempotent!
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import run 2");
    let vp_out2 = report2.table(RAILS_TABLE_VENDOR_PAYMENTS).unwrap();
    assert_eq!(vp_out2.imported, 0);
    assert_eq!(vp_out2.updated, 0);
    assert_eq!(vp_out2.skipped, 7);

    let ba_out2 = report2.table(RAILS_TABLE_BILL_APPLICATIONS).unwrap();
    assert_eq!(ba_out2.imported, 0);
    assert_eq!(ba_out2.updated, 0);
    assert_eq!(ba_out2.skipped, 5);
}
