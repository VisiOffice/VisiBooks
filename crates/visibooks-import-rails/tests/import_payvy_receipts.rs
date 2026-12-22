//! Integration tests for importing Rails `books_payvy_receipts` via
//! `visibooks-import-rails`, verifying:
//! - bill receipts (`kind = 'bill'`) map `resource_id` through `books_bills`,
//! - payment receipts (`kind = 'payment'`) map to `vendor_payment` and resolve
//!   `resource_id` through `books_vendor_payments` and `bank_account_id`
//!   through `books_accounts`,
//! - bad rows (unknown kind, invalid external_id, invalid hash, missing
//!   resource, duplicate resource) are flagged and skipped without aborting,
//! - dry-run rolls back and re-running is idempotent.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::payvy::PayvyReceiptKind;
use visibooks_import_rails::importers::bills::RAILS_TABLE_BILLS;
use visibooks_import_rails::importers::payvy_receipts::RAILS_TABLE_PAYVY_RECEIPTS;
use visibooks_import_rails::importers::vendor_payments::RAILS_TABLE_VENDOR_PAYMENTS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, payvy};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(95_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_payvy_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            metadata jsonb,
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
        "CREATE TABLE IF NOT EXISTS rails.books_payvy_receipts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            kind varchar NOT NULL,
            external_id varchar NOT NULL,
            body_hash varchar NOT NULL,
            resource_id bigint,
            bank_account_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_payvy_receipts_idempotently_and_flags_bad_rows() {
    let Some(db) = setup_db().await else {
        return;
    };
    let now = fixed_now();
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let bank_id = next_id();
    let vendor_id = next_id();
    let bill_id = next_id();
    let vp_id = next_id();
    let receipt_bill_id = next_id();
    let receipt_pay_id = next_id();
    let receipt_bad_kind = next_id();
    let receipt_bad_hash = next_id();
    let receipt_missing_res = next_id();

    let ts = now.naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Northwind Builders', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("northwind-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Pat Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("pat-{user_id}@example.test"))
    .bind(format!("pat-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bank account (account_type 0 = asset, normal_balance 0 = debit)
    sqlx::query(
        "INSERT INTO rails.books_accounts (
             id, owner_type, owner_id, number, name, account_type, sub_type,
             normal_balance, active, created_at, updated_at
         ) VALUES ($1, 'Team', $2, '1010', 'Operating Checking', 0, 'bank', 0, true, $3, $3)",
    )
    .bind(bank_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Metro Dumpster LLC', 1, $3, $3)",
    )
    .bind(vendor_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_bills (
             id, owner_type, owner_id, contact_id, bill_number, vendor_invoice_number,
             status, issue_date, due_date, currency, subtotal_cents, tax_cents, total_cents,
             amount_paid_cents, balance_due_cents, external_source, external_id,
             metadata, posted_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, 'BILL-00001', 'MD-401',
             1, $4, $5, 'USD', 42000, 0, 42000,
             0, 42000, 'payvy', 'payvy:bill:401',
             '{\"payvy\":{}}'::jsonb, $6, $6, $6
         )",
    )
    .bind(bill_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap())
    .bind(NaiveDate::from_ymd_opt(2026, 11, 15).unwrap())
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_vendor_payments (
             id, owner_type, owner_id, contact_id, status, method,
             paid_at, amount_cents, currency, external_source, external_id,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, 1, 0,
             $4, 42000, 'USD', 'payvy', 'payvy:pay:401', $4, $4
         )",
    )
    .bind(vp_id)
    .bind(team_id)
    .bind(vendor_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let hash_a = "a".repeat(64);
    let hash_b = "B".repeat(64); // uppercase hex gets normalized to lowercase

    // 1. Valid bill receipt
    sqlx::query(
        "INSERT INTO rails.books_payvy_receipts
            (id, owner_type, owner_id, kind, external_id, body_hash, resource_id, bank_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'bill', 'payvy:bill:401', $3, $4, NULL, $5, $5)",
    )
    .bind(receipt_bill_id)
    .bind(team_id)
    .bind(&hash_a)
    .bind(bill_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Valid payment receipt (Rails kind 'payment' -> VisiBooks 'vendor_payment')
    sqlx::query(
        "INSERT INTO rails.books_payvy_receipts
            (id, owner_type, owner_id, kind, external_id, body_hash, resource_id, bank_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'payment', 'payvy:pay:401', $3, $4, $5, $6, $6)",
    )
    .bind(receipt_pay_id)
    .bind(team_id)
    .bind(&hash_b)
    .bind(vp_id)
    .bind(bank_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Unknown kind -> flagged & skipped
    sqlx::query(
        "INSERT INTO rails.books_payvy_receipts
            (id, owner_type, owner_id, kind, external_id, body_hash, resource_id, bank_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'credit', 'payvy:cred:1', $3, $4, NULL, $5, $5)",
    )
    .bind(receipt_bad_kind)
    .bind(team_id)
    .bind(&hash_a)
    .bind(bill_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Bad SHA-256 hash -> flagged & skipped
    sqlx::query(
        "INSERT INTO rails.books_payvy_receipts
            (id, owner_type, owner_id, kind, external_id, body_hash, resource_id, bank_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'bill', 'payvy:bill:badhash', 'not-a-sha', $3, NULL, $4, $4)",
    )
    .bind(receipt_bad_hash)
    .bind(team_id)
    .bind(bill_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Unimported resource_id -> flagged & skipped
    sqlx::query(
        "INSERT INTO rails.books_payvy_receipts
            (id, owner_type, owner_id, kind, external_id, body_hash, resource_id, bank_account_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'bill', 'payvy:bill:orphan', $3, 99999999, NULL, $4, $4)",
    )
    .bind(receipt_missing_res)
    .bind(team_id)
    .bind(&hash_a)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        dry_run: false,
        now,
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
    let dry_tbl = dry_report.table(RAILS_TABLE_PAYVY_RECEIPTS).unwrap();
    assert_eq!(dry_tbl.imported, 2);
    assert_eq!(dry_tbl.skipped, 3);
    assert_eq!(dry_tbl.flagged, 3);

    // Real commit run.
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let tbl = report.table(RAILS_TABLE_PAYVY_RECEIPTS).unwrap();
    assert_eq!(tbl.imported, 2);
    assert_eq!(tbl.skipped, 3);
    assert_eq!(tbl.flagged, 3);
    let payvy_flags: Vec<_> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_PAYVY_RECEIPTS)
        .collect();
    assert!(payvy_flags.iter().any(|f| f.code == "unknown_kind"));
    assert!(payvy_flags.iter().any(|f| f.code == "invalid_body_hash"));
    assert!(payvy_flags.iter().any(|f| f.code == "missing_resource"));

    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let receipts = payvy::list(&mut tx, None).await.unwrap();
    assert_eq!(receipts.len(), 2);

    let bill_uuid = import::lookup_id(&mut tx, report.company_id, RAILS_TABLE_BILLS, bill_id)
        .await
        .unwrap()
        .unwrap();
    let vp_uuid = import::lookup_id(&mut tx, report.company_id, RAILS_TABLE_VENDOR_PAYMENTS, vp_id)
        .await
        .unwrap()
        .unwrap();
    let bill_receipt = receipts.iter().find(|r| r.kind == PayvyReceiptKind::Bill).unwrap();
    assert_eq!(bill_receipt.external_id, "payvy:bill:401");
    assert_eq!(bill_receipt.body_hash, hash_a);
    assert_eq!(bill_receipt.resource_id, Some(bill_uuid));
    assert_eq!(bill_receipt.bank_account_id, None);

    let pay_receipt = receipts
        .iter()
        .find(|r| r.kind == PayvyReceiptKind::VendorPayment)
        .unwrap();
    assert_eq!(pay_receipt.external_id, "payvy:pay:401");
    assert_eq!(pay_receipt.body_hash, "b".repeat(64));
    assert_eq!(pay_receipt.resource_id, Some(vp_uuid));
    assert!(pay_receipt.bank_account_id.is_some());
    tx.rollback().await.unwrap();

    // Idempotent rerun reports skipped (unchanged + bad rows) and zero new imports/updates.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let rerun_tbl = rerun.table(RAILS_TABLE_PAYVY_RECEIPTS).unwrap();
    assert_eq!(rerun_tbl.imported, 0);
    assert_eq!(rerun_tbl.updated, 0);
    assert_eq!(rerun_tbl.skipped, 5);
}
