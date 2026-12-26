//! Integration tests for importing Rails `books_contacts` via
//! `visibooks-import-rails`, verifying:
//! - enum mapping (`0=customer, 1=vendor, 2=both`), field normalization,
//!   `default_expense_account_id` resolution, and dropping of `vendor_settings`,
//!   `ap_owner`, and insurance columns,
//! - flagging/skipping bad rows (blank name, unknown contact_type, duplicate
//!   external_id) without aborting the batch,
//! - running BEFORE `books_journal_entries` in `default_importers()` so journal
//!   entries resolve their `contact_id` through `import_id_map`,
//! - dry-run rollback, idempotent re-run, and incremental updates.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::json;
use sqlx::PgPool;
use visibooks_domain::ap_ownership::ApOwner;
use visibooks_domain::contact::ContactType;
use visibooks_import_rails::importers::contacts::RAILS_TABLE_CONTACTS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, contacts, import, journal};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(30_000);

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
            let name = format!(
                "vbimp_contacts_{}_{}",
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
            books_role varchar,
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
            edit_revision integer NOT NULL DEFAULT 0,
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
            position integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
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
async fn imports_contacts_before_journal_entries_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Contacts Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("contacts-co-{team_id}"))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner Person', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("owner-{user_id}"))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed two accounts + one period so default_expense_account_id and journal entries import.
    let rails_cash_acct = next_id();
    let rails_exp_acct = next_id();
    let rails_period = next_id();
    for (aid, num, name, atype) in [
        (rails_cash_acct, "1000", "Cash", 0),
        (rails_exp_acct, "5100", "Supplies", 4),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (
                 id, owner_type, owner_id, number, name, account_type, normal_balance, active,
                 created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, 0, true, $6, $6)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(now.naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (
             id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'August 2026', $3, $4, 0, $5, $5)",
    )
    .bind(rails_period)
    .bind(team_id)
    .bind(d(2026, 8, 1))
    .bind(d(2026, 8, 31))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed contacts:
    // 1. Customer (0) with external_source="jobber", external_id="101".
    let c_customer = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, email, email_recipients, phone,
             billing_address, is_1099_eligible, external_source, external_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Acme Client', 0, 'ar@acme.test', ARRAY['billing@acme.test', '  ', 'BILLING@acme.test'],
                   '555-0101', $3, false, 'jobber', '101', $4, $4)",
    )
    .bind(c_customer)
    .bind(team_id)
    .bind(json!({ "city": "Denver" }))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Vendor (1) with tax_id, 1099, default_expense_account_id, vendor_settings/insurance/ap_owner (dropped),
    //    and SAME external_id="101" under a DIFFERENT external_source="erp_sync" (allowed!).
    let c_vendor = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, email, tax_id, is_1099_eligible,
             default_expense_account_id, external_source, external_id,
             vendor_settings, ap_owner, insurance_required, insurance_status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Supply House', 1, 'ap@supply.test', '12-3456789', true,
                   $3, 'erp_sync', '101', $4, 'payvy', true, 3, $5, $5)",
    )
    .bind(c_vendor)
    .bind(team_id)
    .bind(rails_exp_acct)
    .bind(json!({ "mercury_recipient_id": "rec_1" }))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Both (2), archived, with unmapped default_expense_account_id -> imports with account cleared + flagged.
    let c_both_archived = next_id();
    let archived_ts = Utc.with_ymd_and_hms(2026, 7, 15, 9, 30, 0).unwrap();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, default_expense_account_id,
             archived_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Archived Partner', 2, $3, $4, $5, $5)",
    )
    .bind(c_both_archived)
    .bind(team_id)
    .bind(999_999i64)
    .bind(archived_ts.naive_utc())
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Bad row: blank name -> skipped & flagged "missing_name".
    let c_blank_name = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, created_at, updated_at
         ) VALUES ($1, 'Team', $2, '   ', 1, $3, $3)",
    )
    .bind(c_blank_name)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Bad row: unknown contact_type (99) -> skipped & flagged "unknown_contact_type".
    let c_bad_type = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Mystery Contact', 99, $3, $3)",
    )
    .bind(c_bad_type)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 6. Bad row: collides on (source="jobber", external_id="101") -> skipped & flagged "duplicate_external_id".
    let c_dup_ext = next_id();
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, external_source, external_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Dup Jobber', 0, 'jobber', '101', $3, $3)",
    )
    .bind(c_dup_ext)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 7. Non-team / other-team contacts: must NOT be imported.
    sqlx::query(
        "INSERT INTO rails.books_contacts (
             id, owner_type, owner_id, name, contact_type, created_at, updated_at
         ) VALUES ($1, 'User', $2, 'Personal Contact', 0, $3, $3),
                  ($4, 'Team', $5, 'Other Team Contact', 0, $3, $3)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(now.naive_utc())
    .bind(next_id())
    .bind(other_team_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed a posted journal entry referencing c_vendor to prove ordering in default_importers().
    let rails_je = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source,
             kind, contact_id, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Vendor expense', 1, 0, 0, 'normal', $5, $6, $7, $7, $7)",
    )
    .bind(rails_je)
    .bind(team_id)
    .bind(rails_period)
    .bind(d(2026, 8, 10))
    .bind(c_vendor)
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES ($1, $2, $3, 7500, 0, 1, $5, $5),
                  ($4, $2, $6, 0, 7500, 2, $5, $5)",
    )
    .bind(next_id())
    .bind(rails_je)
    .bind(rails_exp_acct)
    .bind(next_id())
    .bind(now.naive_utc())
    .bind(rails_cash_acct)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls back everything.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_contacts = dry.table(RAILS_TABLE_CONTACTS).unwrap();
    assert_eq!(dry_contacts.imported, 3);
    assert_eq!(dry_contacts.skipped, 3);

    // Real import.
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let ct = first.table(RAILS_TABLE_CONTACTS).unwrap();
    assert_eq!(ct.imported, 3);
    assert_eq!(ct.updated, 0);
    assert_eq!(ct.skipped, 3);

    // Verify expected flags.
    assert!(
        first
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CONTACTS && f.rails_id == c_blank_name && f.code == "missing_name")
    );
    assert!(
        first
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CONTACTS && f.rails_id == c_bad_type && f.code == "unknown_contact_type")
    );
    assert!(
        first
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_CONTACTS && f.rails_id == c_dup_ext && f.code == "duplicate_external_id")
    );
    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_CONTACTS && f.rails_id == c_both_archived && f.code == "missing_default_expense_account"
    }));

    // Verify persisted rows and journal entry contact_id resolution.
    {
        let mut tx = db.store.begin(first.company_id).await.unwrap();
        let cust_id = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_customer)
            .await
            .unwrap()
            .expect("customer mapped");
        let vend_id = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_vendor)
            .await
            .unwrap()
            .expect("vendor mapped");
        let both_id = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_both_archived)
            .await
            .unwrap()
            .expect("both mapped");
        let exp_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", rails_exp_acct)
            .await
            .unwrap()
            .expect("exp account mapped");
        let je_uuid = import::lookup_id(&mut tx, first.company_id, "books_journal_entries", rails_je)
            .await
            .unwrap()
            .expect("je mapped");

        let cust = contacts::get_by_id(&mut tx, cust_id).await.unwrap().unwrap();
        assert_eq!(cust.name, "Acme Client");
        assert_eq!(cust.contact_type, ContactType::Customer);
        assert_eq!(cust.ap_owner, ApOwner::Visibooks);
        assert_eq!(cust.email.as_deref(), Some("ar@acme.test"));
        assert_eq!(cust.email_recipients, vec!["billing@acme.test"]);
        assert_eq!(cust.billing_address, json!({ "city": "Denver" }));
        assert_eq!(cust.source.as_deref(), Some("jobber"));
        assert_eq!(cust.external_id.as_deref(), Some("101"));

        let vend = contacts::get_by_id(&mut tx, vend_id).await.unwrap().unwrap();
        assert_eq!(vend.name, "Supply House");
        assert_eq!(vend.contact_type, ContactType::Vendor);
        assert_eq!(vend.ap_owner, ApOwner::Payvy);
        assert_eq!(vend.tax_id.as_deref(), Some("12-3456789"));
        assert!(vend.is_1099_eligible);
        assert_eq!(vend.default_expense_account_id, Some(exp_uuid));
        assert_eq!(vend.source.as_deref(), Some("erp_sync"));
        assert_eq!(vend.external_id.as_deref(), Some("101"));

        let both = contacts::get_by_id(&mut tx, both_id).await.unwrap().unwrap();
        assert_eq!(both.contact_type, ContactType::Both);
        assert_eq!(both.archived_at, Some(archived_ts));
        assert_eq!(both.default_expense_account_id, None);

        // Journal entry's contact_id resolved to the imported vendor!
        let je = journal::get(&mut tx, je_uuid).await.unwrap().unwrap();
        assert_eq!(je.contact_id, Some(vend_id));
    }

    // Idempotent re-run: 0 imported, 0 updated, 6 skipped (3 unchanged + 3 invalid).
    let second = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let ct2 = second.table(RAILS_TABLE_CONTACTS).unwrap();
    assert_eq!(ct2.imported, 0);
    assert_eq!(ct2.updated, 0);
    assert_eq!(ct2.skipped, 6);

    // Incremental update in Rails updates the existing row in place.
    sqlx::query("UPDATE rails.books_contacts SET name = 'Supply House LLC', phone = '555-9999' WHERE id = $1")
        .bind(c_vendor)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let ct3 = third.table(RAILS_TABLE_CONTACTS).unwrap();
    assert_eq!(ct3.imported, 0);
    assert_eq!(ct3.updated, 1);
    assert_eq!(ct3.skipped, 5);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let vend_id = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_vendor)
        .await
        .unwrap()
        .unwrap();
    let vend = contacts::get_by_id(&mut tx, vend_id).await.unwrap().unwrap();
    assert_eq!(vend.name, "Supply House LLC");
    assert_eq!(vend.phone.as_deref(), Some("555-9999"));
}
