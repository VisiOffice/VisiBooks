//! Integration tests for importing Rails `books_imported_transactions` and
//! `books_transaction_postings` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::{PostingLifecycleStatus, TransactionStatus};
use visibooks_import_rails::importers::imported_transactions::{
    RAILS_TABLE_IMPORTED_TRANSACTIONS, RAILS_TABLE_TRANSACTION_POSTINGS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::events::ActorKind;
use visibooks_store::{Store, bank_transactions, feed_health, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(20_000);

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
            let name = format!("vbimptxn_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            created_by_user_id bigint,
            posted_at timestamp,
            reversal_of_id bigint,
            reversed_by_id bigint,
            adjusts_entry_id bigint,
            adjustment_reason text,
            csv_upload_id bigint,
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
        "CREATE TABLE IF NOT EXISTS rails.books_transaction_postings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            imported_transaction_id bigint NOT NULL,
            journal_entry_id bigint NOT NULL,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_type varchar,
            created_by_id bigint,
            ended_by_type varchar,
            ended_by_id bigint,
            ended_at timestamp,
            end_reason varchar,
            mutation_decision_id bigint,
            rule_type varchar,
            rule_id bigint,
            rule_version integer,
            rule_version_id bigint,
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
async fn imports_transactions_and_postings_flags_dirty_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let ts = fixed_now().naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let bank_acct_id = next_id();
    let exp_acct_id = next_id();
    let contact_id = next_id();
    let period_id = next_id();
    let je_posted_id = next_id();
    let je_old_id = next_id();
    let line1_id = next_id();
    let line2_id = next_id();
    let line3_id = next_id();
    let line4_id = next_id();
    let csv_conn_id = next_id();
    let plaid_conn_id = next_id();
    let csv_feed_id = next_id();
    let plaid_feed_id = next_id();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'Demo Co', $2, $3, $3)")
        .bind(team_id)
        .bind(format!("demo-{team_id}"))
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Pat Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("pat-{user_id}@example.test"))
    .bind(format!("pat-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at) VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bank & Expense accounts.
    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1010', 'Checking', 0, 'bank', 0, $3, $3),
                ($4, 'Team', $2, '6100', 'Supplies', 4, 'other_expense', 0, $3, $3)",
    )
    .bind(bank_acct_id)
    .bind(team_id)
    .bind(ts)
    .bind(exp_acct_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Contact.
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Acme Vendor', 1, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Open period + two balanced posted JEs.
    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'January 2026', '2026-01-01', '2026-01-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, posted_at, created_by_user_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-01-15', 'Current JE', 1, $4, $5, $4, $4),
                ($6, 'Team', $2, $3, '2026-01-15', 'Prior JE', 1, $4, $5, $4, $4)",
    )
    .bind(je_posted_id)
    .bind(team_id)
    .bind(period_id)
    .bind(ts)
    .bind(user_id)
    .bind(je_old_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 5000, 0, 1, $9, $9),
                ($4, $2, $5, 0, 5000, 2, $9, $9),
                ($6, $7, $3, 5000, 0, 1, $9, $9),
                ($8, $7, $5, 0, 5000, 2, $9, $9)",
    )
    .bind(line1_id)
    .bind(je_posted_id)
    .bind(exp_acct_id)
    .bind(line2_id)
    .bind(bank_acct_id)
    .bind(line3_id)
    .bind(je_old_id)
    .bind(line4_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // CSV connection (supported, provider=3) and Plaid connection (unsupported, provider=0).
    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, name, provider, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'CSV Import', 3, 0, $3, $3),
                ($4, 'Team', $2, 'Old Plaid', 0, 0, $3, $3)",
    )
    .bind(csv_conn_id)
    .bind(team_id)
    .bind(ts)
    .bind(plaid_conn_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts (id, connection_id, account_id, external_account_id, name, kind, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'CSV Checking', 0, $5, $5),
                ($6, $7, $3, $8, 'Plaid Checking', 0, $5, $5)",
    )
    .bind(csv_feed_id)
    .bind(csv_conn_id)
    .bind(bank_acct_id)
    .bind(format!("csv-fa-{csv_feed_id}"))
    .bind(ts)
    .bind(plaid_feed_id)
    .bind(plaid_conn_id)
    .bind(format!("plaid-fa-{plaid_feed_id}"))
    .execute(&db.pool)
    .await
    .unwrap();

    // Imported transactions:
    // 1. Categorized row linked to je_posted_id + contact_id + batch_ref
    // 2. Dirty ignored row that still has journal_entry_id set (flagged + cleared)
    // 3. Orphan row belonging to skipped Plaid connection (flagged + skipped)
    let txn_cat_id = next_id();
    let txn_dirty_ign_id = next_id();
    let txn_plaid_id = next_id();

    sqlx::query(
        "INSERT INTO rails.books_imported_transactions
         (id, owner_type, owner_id, connection_id, feed_account_id, external_id, posted_on, description, amount_minor, currency, raw_payload, memo, contact_id, journal_entry_id, batch_ref, status, created_at, updated_at)
         VALUES
         ($1, 'Team', $2, $3, $4, 'tx_cat', '2026-01-15', 'ACME SUPPLIES', -5000, 'USD', '{\"src\":\"csv\"}'::jsonb, 'Office run', $5, $6, 'po_123', 1, $7, $7),
         ($8, 'Team', $2, $3, $4, 'tx_ign', '2026-01-16', 'OLD IGNORED', -1200, 'USD', '{}'::jsonb, NULL, NULL, $6, NULL, 3, $7, $7),
         ($9, 'Team', $2, $10, $11, 'tx_plaid', '2026-01-16', 'PLAID ROW', -900, 'USD', '{}'::jsonb, NULL, NULL, NULL, NULL, 0, $7, $7)",
    )
    .bind(txn_cat_id)
    .bind(team_id)
    .bind(csv_conn_id)
    .bind(csv_feed_id)
    .bind(contact_id)
    .bind(je_posted_id)
    .bind(ts)
    .bind(txn_dirty_ign_id)
    .bind(txn_plaid_id)
    .bind(plaid_conn_id)
    .bind(plaid_feed_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Postings for txn_cat_id:
    // 1. Historical voided link to je_old_id (ended by User)
    // 2. Active link to je_posted_id (created by User)
    // 3. Duplicate active link to je_old_id (flagged + skipped by partial unique index)
    let post_hist_id = next_id();
    let post_active_id = next_id();
    let post_dup_active_id = next_id();

    sqlx::query(
        "INSERT INTO rails.books_transaction_postings
         (id, owner_type, owner_id, imported_transaction_id, journal_entry_id, lifecycle_status, created_by_type, created_by_id, ended_by_type, ended_by_id, ended_at, end_reason, evidence, created_at, updated_at)
         VALUES
         ($1, 'Team', $2, $3, $4, 2, 'User', $5, 'User', $5, $6, 'transaction_unlinked', '{\"step\":1}'::jsonb, $6, $6),
         ($7, 'Team', $2, $3, $8, 0, 'User', $5, NULL, NULL, NULL, NULL, '{\"step\":2}'::jsonb, $6, $6),
         ($9, 'Team', $2, $3, $4, 0, 'System', NULL, NULL, NULL, NULL, NULL, '{}'::jsonb, $6, $6)",
    )
    .bind(post_hist_id)
    .bind(team_id)
    .bind(txn_cat_id)
    .bind(je_old_id)
    .bind(user_id)
    .bind(ts)
    .bind(post_active_id)
    .bind(je_posted_id)
    .bind(post_dup_active_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        issuer: DEFAULT_ISSUER.to_owned(),
        rails_schema: Some("rails".to_owned()),
        dry_run: false,
        now: fixed_now(),
    };

    let report1 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("first import succeeds");

    let txn_outcome = report1
        .table(RAILS_TABLE_IMPORTED_TRANSACTIONS)
        .expect("imported_transactions outcome");
    assert_eq!(txn_outcome.imported, 2);
    assert_eq!(txn_outcome.skipped, 1);
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_IMPORTED_TRANSACTIONS
            && f.rails_id == txn_dirty_ign_id
            && f.code == "dangling_journal_entry_cleared"
    }));
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_IMPORTED_TRANSACTIONS
            && f.rails_id == txn_plaid_id
            && f.code == "connection_not_imported"
    }));

    let post_outcome = report1
        .table(RAILS_TABLE_TRANSACTION_POSTINGS)
        .expect("transaction_postings outcome");
    assert_eq!(post_outcome.imported, 2);
    assert_eq!(post_outcome.skipped, 1);
    assert!(report1.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_TRANSACTION_POSTINGS
            && f.rails_id == post_dup_active_id
            && f.code == "duplicate_active_posting"
    }));

    // Inspect target rows through RLS-scoped store queries.
    let mut tx = db.store.begin(report1.company_id).await.unwrap();
    let imported_cat_id = import::lookup_id(
        &mut tx,
        report1.company_id,
        RAILS_TABLE_IMPORTED_TRANSACTIONS,
        txn_cat_id,
    )
    .await
    .unwrap()
    .unwrap();
    let imported_ign_id = import::lookup_id(
        &mut tx,
        report1.company_id,
        RAILS_TABLE_IMPORTED_TRANSACTIONS,
        txn_dirty_ign_id,
    )
    .await
    .unwrap()
    .unwrap();

    let cat_row = bank_transactions::get(&mut tx, imported_cat_id).await.unwrap().unwrap();
    assert_eq!(cat_row.status, TransactionStatus::Categorized);
    assert_eq!(cat_row.amount_cents, Cents(-5_000));
    assert_eq!(cat_row.memo.as_deref(), Some("Office run"));
    assert_eq!(cat_row.batch_ref.as_deref(), Some("po_123"));
    assert_eq!(cat_row.contact_name.as_deref(), Some("Acme Vendor"));
    assert!(cat_row.journal_entry_id.is_some());
    assert_eq!(cat_row.raw_payload, json!({ "src": "csv" }));

    let ign_row = bank_transactions::get(&mut tx, imported_ign_id).await.unwrap().unwrap();
    assert_eq!(ign_row.status, TransactionStatus::Ignored);
    assert!(ign_row.journal_entry_id.is_none());

    let postings = bank_transactions::list_postings_for_transaction(&mut tx, imported_cat_id)
        .await
        .unwrap();
    assert_eq!(postings.len(), 2);
    let hist = postings
        .iter()
        .find(|p| p.lifecycle_status == PostingLifecycleStatus::Voided)
        .unwrap();
    assert_eq!(hist.created_by_kind, Some(ActorKind::Person));
    assert_eq!(hist.ended_by_kind, Some(ActorKind::Person));
    assert_eq!(hist.end_reason.as_deref(), Some("transaction_unlinked"));
    assert_eq!(hist.evidence, json!({ "step": 1 }));

    let active = postings
        .iter()
        .find(|p| p.lifecycle_status == PostingLifecycleStatus::Active)
        .unwrap();
    assert_eq!(active.journal_entry_id, cat_row.journal_entry_id.unwrap());
    assert_eq!(active.evidence, json!({ "step": 2 }));
    tx.commit().await.unwrap();

    // Idempotent re-import produces zero new inserts (2 unchanged + 1 skipped = 3 skipped).
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("second import succeeds");
    let txn_outcome2 = report2.table(RAILS_TABLE_IMPORTED_TRANSACTIONS).unwrap();
    assert_eq!(txn_outcome2.imported, 0);
    assert_eq!(txn_outcome2.updated, 0);
    assert_eq!(txn_outcome2.skipped, 3);

    let post_outcome2 = report2.table(RAILS_TABLE_TRANSACTION_POSTINGS).unwrap();
    assert_eq!(post_outcome2.imported, 0);
    assert_eq!(post_outcome2.updated, 0);
    assert_eq!(post_outcome2.skipped, 3);
}

#[tokio::test]
async fn imports_legacy_provider_acknowledgements_out_of_raw_payload_idempotently() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let user_id = next_id();
    let bank_acct_id = next_id();
    let exp_acct_id = next_id();
    let period_id = next_id();
    let je_id = next_id();
    let conn_id = next_id();
    let feed_id = next_id();
    let txn_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Ack Import LLC', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("ack-import-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Reviewer', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("rev-{user_id}@example.test"))
    .bind(format!("rev-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1010', 'Checking', 0, 'bank', 0, true, $3, $3),
                ($4, 'Team', $2, '6100', 'Hosting', 4, 'other_expense', 0, true, $3, $3)",
    )
    .bind(bank_acct_id)
    .bind(team_id)
    .bind(ts)
    .bind(exp_acct_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Aug 2026', '2026-08-01', '2026-08-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, created_by_user_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-08-05', 'Acme Cloud', 1, 0, 1, 'normal', $4, $5, $5, $5)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES ($1, $2, $3, 18500, 0, 1, $5, $5),
                ($6, $2, $4, 0, 18500, 2, $5, $5)",
    )
    .bind(next_id())
    .bind(je_id)
    .bind(exp_acct_id)
    .bind(bank_acct_id)
    .bind(ts)
    .bind(next_id())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, name, provider, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Stripe', 2, 0, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts (id, connection_id, account_id, external_account_id, name, kind, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'Stripe Checking', 0, $5, $5)",
    )
    .bind(feed_id)
    .bind(conn_id)
    .bind(bank_acct_id)
    .bind(format!("fca-ack-{feed_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let legacy_payload = json!({
        "status": "void",
        "amount": -18500,
        "visibooks": {
            "acknowledged_status": "void",
            "acknowledged_amount_minor": -18500,
            "acknowledged_at": "2026-08-15T10:00:00Z",
            "acknowledged_by": user_id,
            "note": "on the statement closing 8/14/26"
        }
    });

    sqlx::query(
        "INSERT INTO rails.books_imported_transactions
         (id, owner_type, owner_id, connection_id, feed_account_id, external_id, posted_on, description, amount_minor, currency, raw_payload, memo, journal_entry_id, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'tx_void_ack', '2026-08-05', 'Acme Cloud', -18500, 'USD', $5, 'Confirmed: on the statement closing 8/14/26', $6, 1, $7, $7)",
    )
    .bind(txn_id)
    .bind(team_id)
    .bind(conn_id)
    .bind(feed_id)
    .bind(&legacy_payload)
    .bind(je_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        issuer: DEFAULT_ISSUER.to_owned(),
        rails_schema: Some("rails".to_owned()),
        dry_run: false,
        now: fixed_now(),
    };

    let report1 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import succeeds");

    let mut tx = db.store.begin(report1.company_id).await.unwrap();
    let imported_txn_id = import::lookup_id(&mut tx, report1.company_id, RAILS_TABLE_IMPORTED_TRANSACTIONS, txn_id)
        .await
        .unwrap()
        .unwrap();

    let imported = bank_transactions::get(&mut tx, imported_txn_id).await.unwrap().unwrap();
    // Legacy `visibooks` key was stripped out of raw_payload.
    assert_eq!(imported.raw_payload, json!({ "status": "void", "amount": -18500 }));

    // Acknowledgement lives in provider_acknowledgements and silences provider_agrees_with_the_row.
    let acks = feed_health::list_acknowledgements_for_transaction(&mut tx, imported_txn_id)
        .await
        .unwrap();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].provider_status, "void");
    assert_eq!(acks[0].provider_amount_cents, Some(Cents(-18500)));
    assert_eq!(acks[0].actor_kind, ActorKind::Person);
    assert_eq!(acks[0].note, "on the statement closing 8/14/26");

    let agreement_rows = feed_health::load_provider_agreement_rows(&mut tx).await.unwrap();
    assert_eq!(
        visibooks_domain::feed_health::check_provider_agrees_with_the_row(&agreement_rows),
        visibooks_domain::invariants::CheckOutcome::Passed
    );
    tx.commit().await.unwrap();

    // Re-importing is idempotent: does not duplicate the acknowledgement row.
    run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("second import succeeds");
    let mut tx = db.store.begin(report1.company_id).await.unwrap();
    let acks_after = feed_health::list_acknowledgements_for_transaction(&mut tx, imported_txn_id)
        .await
        .unwrap();
    assert_eq!(acks_after.len(), 1);
    tx.commit().await.unwrap();
}
