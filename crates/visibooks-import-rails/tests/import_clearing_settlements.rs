//! Integration tests for importing Rails `books_clearing_settlements` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::clearing::PaymentKind;
use visibooks_import_rails::importers::clearing_settlements::RAILS_TABLE_CLEARING_SETTLEMENTS;
use visibooks_import_rails::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use visibooks_import_rails::importers::payments::RAILS_TABLE_PAYMENTS;
use visibooks_import_rails::importers::vendor_payments::RAILS_TABLE_VENDOR_PAYMENTS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, clearing, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimpclr_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            role integer NOT NULL DEFAULT 0,
            books_role integer,
            books_scopes varchar[],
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
        "CREATE TABLE IF NOT EXISTS rails.books_connections (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            provider integer NOT NULL,
            status integer NOT NULL DEFAULT 0,
            external_ref varchar,
            last_synced_at timestamp,
            last_error text,
            features jsonb DEFAULT '{}'::jsonb,
            credentials text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_feed_accounts (
            id bigint PRIMARY KEY,
            connection_id bigint NOT NULL,
            account_id bigint,
            external_account_id varchar NOT NULL,
            name varchar,
            kind integer NOT NULL DEFAULT 0,
            mask varchar,
            currency varchar NOT NULL DEFAULT 'USD',
            balance_minor bigint,
            balance_as_of timestamp,
            balance_error text,
            reconnected_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_imported_transactions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            connection_id bigint,
            feed_account_id bigint,
            external_id varchar NOT NULL,
            posted_on date NOT NULL,
            description text,
            amount_minor bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            raw_payload jsonb DEFAULT '{}'::jsonb,
            memo varchar,
            contact_id bigint,
            journal_entry_id bigint,
            batch_ref varchar,
            status integer NOT NULL DEFAULT 0,
            resolution_type varchar,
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
            status integer NOT NULL DEFAULT 1,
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
        "CREATE TABLE IF NOT EXISTS rails.books_clearing_settlements (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            imported_transaction_id bigint NOT NULL,
            settleable_type varchar NOT NULL,
            settleable_id bigint NOT NULL,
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
async fn imports_clearing_settlements_idempotently_and_flags_bad_rows() {
    let Some(db) = setup_db().await else {
        return;
    };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let bank_acct_id = next_id();
    let customer_id = next_id();
    let vendor_id = next_id();
    let conn_id = next_id();
    let feed_id = next_id();
    let txn_id = next_id();
    let out_txn_id = next_id();
    let pay1_id = next_id();
    let pay2_id = next_id();
    let vpay1_id = next_id();
    let vpay2_id = next_id();

    // Seed team, other team, user, membership.
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Clearing Import LLC', $2, 'USD', 1, $3, $3),
                ($4, 'Other LLC', $5, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("clearing-{team_id}"))
    .bind(now)
    .bind(other_team_id)
    .bind(format!("other-{other_team_id}"))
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
         VALUES ($1, $2, $3, 1, 3, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bank account, contact, connection, feed account, imported transaction, 2 payments.
    sqlx::query(
        "INSERT INTO rails.books_accounts
         (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1005', 'Operating Checking', 0, 'bank', 0, true, $3, $3)",
    )
    .bind(bank_acct_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts
         (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Acme Tenant', 0, $3, $3),
                ($4, 'Team', $2, 'Acme Supplier', 1, $3, $3)",
    )
    .bind(customer_id)
    .bind(team_id)
    .bind(now)
    .bind(vendor_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_connections
         (id, owner_type, owner_id, name, provider, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'CSV Bank', 2, 0, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts
         (id, connection_id, account_id, external_account_id, name, kind, currency, created_at, updated_at)
         VALUES ($1, $2, $3, 'ext-acct-1', 'Checking', 0, 'USD', $4, $4)",
    )
    .bind(feed_id)
    .bind(conn_id)
    .bind(bank_acct_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_imported_transactions
         (id, owner_type, owner_id, connection_id, feed_account_id, external_id, posted_on, description, amount_minor, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'txn-clr-1', $5, 'STRIPE PAYOUT', 120000, 0, $6, $6),
                ($7, 'Team', $2, $3, $4, 'txn-clr-out-1', $5, 'ACH VENDOR PAY', -85000, 0, $6, $6)",
    )
    .bind(txn_id)
    .bind(team_id)
    .bind(conn_id)
    .bind(feed_id)
    .bind(NaiveDate::from_ymd_opt(2026, 4, 3).unwrap())
    .bind(now)
    .bind(out_txn_id)
    .execute(&db.pool)
    .await
    .unwrap();

    for (pid, amount) in [(pay1_id, 50_000i64), (pay2_id, 70_000i64)] {
        sqlx::query(
            "INSERT INTO rails.books_payments
             (id, owner_type, owner_id, contact_id, received_at, amount_cents, status, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, 1, $4, $4)",
        )
        .bind(pid)
        .bind(team_id)
        .bind(customer_id)
        .bind(now)
        .bind(amount)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    for (vpid, amount) in [(vpay1_id, 35_000i64), (vpay2_id, 50_000i64)] {
        sqlx::query(
            "INSERT INTO rails.books_vendor_payments
             (id, owner_type, owner_id, contact_id, paid_at, amount_cents, status, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, 1, $4, $4)",
        )
        .bind(vpid)
        .bind(team_id)
        .bind(vendor_id)
        .bind(now)
        .bind(amount)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let s_ok1 = next_id();
    let s_ok2 = next_id();
    let s_vok1 = next_id();
    let s_vok2 = next_id();
    let s_dup = next_id();
    let s_vdup = next_id();
    let s_bad_amt = next_id();
    let s_missing_txn = next_id();
    let s_missing_pay = next_id();
    let s_missing_vendor = next_id();
    let s_unknown = next_id();
    let s_other_team = next_id();

    let rows = [
        (s_ok1, team_id, txn_id, "Books::Payment", pay1_id, 50_000i64),
        (s_ok2, team_id, txn_id, "Books::Payment", pay2_id, 70_000i64),
        (s_vok1, team_id, out_txn_id, "Books::VendorPayment", vpay1_id, 35_000i64),
        (s_vok2, team_id, out_txn_id, "Books::VendorPayment", vpay2_id, 50_000i64),
        (s_dup, team_id, txn_id, "Books::Payment", pay1_id, 50_000i64),
        (s_vdup, team_id, out_txn_id, "Books::VendorPayment", vpay1_id, 35_000i64),
        (s_bad_amt, team_id, txn_id, "Books::Payment", pay2_id, 0i64),
        (s_missing_txn, team_id, 999_999i64, "Books::Payment", pay1_id, 10_000i64),
        (s_missing_pay, team_id, txn_id, "Books::Payment", 999_999i64, 10_000i64),
        (
            s_missing_vendor,
            team_id,
            out_txn_id,
            "Books::VendorPayment",
            888_888i64,
            10_000i64,
        ),
        (s_unknown, team_id, txn_id, "Books::Mystery", 777_777i64, 10_000i64),
        (
            s_other_team,
            other_team_id,
            txn_id,
            "Books::Payment",
            pay1_id,
            50_000i64,
        ),
    ];

    for (id, oid, tid, stype, sid, amt) in rows {
        sqlx::query(
            "INSERT INTO rails.books_clearing_settlements
             (id, owner_type, owner_id, imported_transaction_id, settleable_type, settleable_id, amount_cents, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(id)
        .bind(oid)
        .bind(tid)
        .bind(stype)
        .bind(sid)
        .bind(amt)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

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
        .expect("run first import");

    let tbl = report
        .table(RAILS_TABLE_CLEARING_SETTLEMENTS)
        .expect("clearing_settlements outcome present");

    assert_eq!(tbl.imported, 4, "tbl={tbl:?} flagged={:?}", report.flagged);
    assert_eq!(tbl.updated, 0);
    assert_eq!(tbl.skipped, 7);
    assert_eq!(tbl.flagged, 7);
    let codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_CLEARING_SETTLEMENTS)
        .map(|f| f.code.as_str())
        .collect();
    assert_eq!(
        codes.iter().filter(|&&c| c == "duplicate_settlement").count(),
        2,
        "flags: {codes:?}"
    );
    assert!(codes.contains(&"invalid_amount"), "flags: {codes:?}");
    assert!(codes.contains(&"imported_transaction_not_imported"), "flags: {codes:?}");
    assert!(codes.contains(&"payment_not_imported"), "flags: {codes:?}");
    assert!(codes.contains(&"vendor_payment_not_imported"), "flags: {codes:?}");
    assert!(codes.contains(&"unknown_settleable_type"), "flags: {codes:?}");

    // Verify stored rows under RLS (both customer and vendor settlements).
    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let mapped_txn = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, txn_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_out_txn = import::lookup_id(&mut tx, company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, out_txn_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_p1 = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENTS, pay1_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_p2 = import::lookup_id(&mut tx, company_id, RAILS_TABLE_PAYMENTS, pay2_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_vp1 = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vpay1_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_vp2 = import::lookup_id(&mut tx, company_id, RAILS_TABLE_VENDOR_PAYMENTS, vpay2_id)
        .await
        .unwrap()
        .unwrap();

    let stored = clearing::list_for_transaction(&mut tx, mapped_txn).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].payment_kind, PaymentKind::Customer);
    assert_eq!(stored[0].payment_id, Some(mapped_p1));
    assert_eq!(stored[0].vendor_payment_id, None);
    assert_eq!(stored[0].amount_cents, Cents(50_000));
    assert_eq!(stored[1].payment_id, Some(mapped_p2));
    assert_eq!(stored[1].amount_cents, Cents(70_000));

    let stored_vendor = clearing::list_for_transaction(&mut tx, mapped_out_txn).await.unwrap();
    assert_eq!(stored_vendor.len(), 2);
    assert_eq!(stored_vendor[0].payment_kind, PaymentKind::Vendor);
    assert_eq!(stored_vendor[0].payment_id, None);
    assert_eq!(stored_vendor[0].vendor_payment_id, Some(mapped_vp1));
    assert_eq!(stored_vendor[0].amount_cents, Cents(35_000));
    assert_eq!(stored_vendor[1].payment_kind, PaymentKind::Vendor);
    assert_eq!(stored_vendor[1].payment_id, None);
    assert_eq!(stored_vendor[1].vendor_payment_id, Some(mapped_vp2));
    assert_eq!(stored_vendor[1].amount_cents, Cents(50_000));
    tx.commit().await.unwrap();

    // Second run is idempotent.
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("run second import");
    let tbl2 = report2.table(RAILS_TABLE_CLEARING_SETTLEMENTS).unwrap();
    assert_eq!(tbl2.imported, 0);
    assert_eq!(tbl2.updated, 0);

    // Mutate amounts on s_ok2 and s_vok2 and re-import -> updates cleanly.
    sqlx::query("UPDATE rails.books_clearing_settlements SET amount_cents = 69500 WHERE id = $1")
        .bind(s_ok2)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.books_clearing_settlements SET amount_cents = 49500 WHERE id = $1")
        .bind(s_vok2)
        .execute(&db.pool)
        .await
        .unwrap();
    let report3 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("run third import");
    let tbl3 = report3.table(RAILS_TABLE_CLEARING_SETTLEMENTS).unwrap();
    assert_eq!(tbl3.imported, 0);
    assert_eq!(tbl3.updated, 2);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let updated_s2 = clearing::find_by_customer_payment(&mut tx, mapped_p2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated_s2.amount_cents, Cents(69_500));
    let updated_vs2 = clearing::find_by_vendor_payment(&mut tx, mapped_vp2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated_vs2.amount_cents, Cents(49_500));
    tx.commit().await.unwrap();
}
