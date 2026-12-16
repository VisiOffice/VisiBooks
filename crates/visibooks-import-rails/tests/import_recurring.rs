//! Integration tests for importing Rails recurring journal entries, lines,
//! immutable content-addressed rule versions, and scheduled entries (with links
//! to posted journal entries) via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::json;
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::contact::ContactType;
use visibooks_domain::ledger::Side;
use visibooks_domain::recurring::{Frequency, RecurringSource, RecurringStatus, ScheduledStatus};
use visibooks_import_rails::importers::journal_entries::{
    RAILS_TABLE_ACCOUNTS, RAILS_TABLE_CONTACTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::importers::recurring::{
    RAILS_RULE_TYPE_RECURRING, RAILS_TABLE_RECURRING_ENTRIES, RAILS_TABLE_RULE_VERSIONS, RAILS_TABLE_SCHEDULED_ENTRIES,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::contacts::{self, NewContact};
use visibooks_store::{Store, import, periods, recurring};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(20_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimprec_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_recurring_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            frequency integer NOT NULL DEFAULT 0,
            posting_day integer NOT NULL DEFAULT 1,
            start_date date NOT NULL,
            end_date date,
            entry_type varchar NOT NULL DEFAULT 'standard',
            schedule_horizon_months integer NOT NULL DEFAULT 12,
            source varchar,
            created_by_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_recurring_entry_lines (
            id bigint PRIMARY KEY,
            recurring_journal_entry_id bigint NOT NULL,
            account_id bigint NOT NULL,
            debit_minor bigint NOT NULL DEFAULT 0,
            credit_minor bigint NOT NULL DEFAULT 0,
            memo varchar,
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_rule_versions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            rule_type varchar NOT NULL,
            rule_id bigint NOT NULL,
            version_number integer NOT NULL,
            definition_sha256 varchar NOT NULL,
            snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            source varchar NOT NULL,
            created_by_user_id bigint,
            created_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_scheduled_entries (
            id bigint PRIMARY KEY,
            recurring_journal_entry_id bigint NOT NULL,
            scheduled_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            journal_entry_id bigint,
            rule_version_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];

    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

fn opts_for(db: &TestDb, team_id: i64) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_recurring_definitions_versions_scheduled_entries_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();

    let team_id = next_id();
    let user_id = next_id();
    let rails_exp_acct = next_id();
    let rails_cash_acct = next_id();
    let rails_period_id = next_id();
    let rails_contact_id = next_id();

    // Seed Rails team + user + owner membership.
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Recurring Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("recurring-co-{team_id}"))
    .bind(now.naive_utc())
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
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 2, NULL, NULL, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Pre-import company once so we can seed accounts, period, and contact_id mapping.
    let init_report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id), default_importers())
        .await
        .unwrap();
    let company_id = init_report.company_id;

    let (exp_uuid, cash_uuid, mapped_contact_uuid) = {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let exp = accounts::create(
            &mut tx,
            company_id,
            NewAccount {
                number: "6100",
                name: "Depreciation Expense",
                account_type: AccountType::Expense,
                sub_type: None,
                normal_balance: NormalBalance::Debit,
                cash_flow_category: None,
                is_1099_reportable: false,
                parent_id: None,
                counterparty_company_id: None,
                faces_owner: false,
            },
            now,
        )
        .await
        .unwrap();
        let cash = accounts::create(
            &mut tx,
            company_id,
            NewAccount {
                number: "1000",
                name: "Cash",
                account_type: AccountType::Asset,
                sub_type: None,
                normal_balance: NormalBalance::Debit,
                cash_flow_category: None,
                is_1099_reportable: false,
                parent_id: None,
                counterparty_company_id: None,
                faces_owner: false,
            },
            now,
        )
        .await
        .unwrap();
        let p = periods::create(&mut tx, company_id, "January 2026", d(2026, 1, 1), d(2026, 1, 31), now)
            .await
            .unwrap();
        let empty_addr = json!({});
        let contact = contacts::create(
            &mut tx,
            company_id,
            NewContact {
                name: "Recurring Vendor",
                contact_type: ContactType::Vendor,
                email: None,
                email_recipients: &[],
                phone: None,
                billing_address: &empty_addr,
                tax_id: None,
                is_1099_eligible: false,
                default_expense_account_id: None,
                source: None,
                external_id: None,
            },
            now,
        )
        .await
        .unwrap();
        import::record_id(&mut tx, company_id, RAILS_TABLE_ACCOUNTS, rails_exp_acct, exp.id, now)
            .await
            .unwrap();
        import::record_id(&mut tx, company_id, RAILS_TABLE_ACCOUNTS, rails_cash_acct, cash.id, now)
            .await
            .unwrap();
        import::record_id(&mut tx, company_id, RAILS_TABLE_PERIODS, rails_period_id, p.id, now)
            .await
            .unwrap();
        import::record_id(
            &mut tx,
            company_id,
            RAILS_TABLE_CONTACTS,
            rails_contact_id,
            contact.id,
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        (exp.id, cash.id, contact.id)
    };

    // Seed a posted Rails journal entry (source = rule = 2) that the posted scheduled entry links to.
    let rails_je_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source,
             kind, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Depreciation Jan', 1, 0, 2, 'normal', $5, $6, $6, $6)",
    )
    .bind(rails_je_id)
    .bind(team_id)
    .bind(rails_period_id)
    .bind(d(2026, 1, 1))
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES
             ($1, $3, $4, 50000, 0, 1, $6, $6),
             ($2, $3, $5, 0, 50000, 2, $6, $6)",
    )
    .bind(next_id())
    .bind(next_id())
    .bind(rails_je_id)
    .bind(rails_exp_acct)
    .bind(rails_cash_acct)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed a valid recurring entry (fixed_asset) + 2 lines (one with contact_id).
    let rec_good_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_recurring_journal_entries (
             id, owner_type, owner_id, name, memo, status, frequency, posting_day,
             start_date, end_date, entry_type, schedule_horizon_months, source,
             created_by_user_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Equipment Depreciation', 'Monthly dep', 0, 0, 1,
                   $3, $4, 'adjusting', 12, 'fixed_asset', $5, $6, $6)",
    )
    .bind(rec_good_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 12, 1))
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_recurring_entry_lines (
             id, recurring_journal_entry_id, account_id, debit_minor, credit_minor, memo, contact_id, position, created_at, updated_at
         ) VALUES
             ($1, $3, $4, 50000, 0, 'Dep debit', $6, 1, $7, $7),
             ($2, $3, $5, 0, 50000, NULL, NULL, 2, $7, $7)",
    )
    .bind(next_id())
    .bind(next_id())
    .bind(rec_good_id)
    .bind(rails_exp_acct)
    .bind(rails_cash_acct)
    .bind(rails_contact_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed an invalid (unbalanced) recurring entry — must be flagged and skipped without aborting!
    let rec_bad_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_recurring_journal_entries (
             id, owner_type, owner_id, name, status, frequency, posting_day,
             start_date, entry_type, schedule_horizon_months, source, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Broken Unbalanced', 0, 0, 1, $3, 'standard', 12, NULL, $4, $4)",
    )
    .bind(rec_bad_id)
    .bind(team_id)
    .bind(d(2026, 1, 1))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_recurring_entry_lines (
             id, recurring_journal_entry_id, account_id, debit_minor, credit_minor, position, created_at, updated_at
         ) VALUES
             ($1, $3, $4, 50000, 0, 1, $6, $6),
             ($2, $3, $5, 0, 40000, 2, $6, $6)",
    )
    .bind(next_id())
    .bind(next_id())
    .bind(rec_bad_id)
    .bind(rails_exp_acct)
    .bind(rails_cash_acct)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed 2 valid rule versions for rec_good_id, 1 non-recurring rule version (ignored), and 1 bad SHA version (flagged).
    let rv1_id = next_id();
    let rv2_id = next_id();
    let sha1 = "a".repeat(64);
    let sha2 = "b".repeat(64);
    let snap = json!({
        "name": "Equipment Depreciation",
        "lines": [
            { "account_id": rails_exp_acct, "contact_id": rails_contact_id, "debit_minor": 50000, "credit_minor": 0, "position": 1 },
            { "account_id": rails_cash_acct, "contact_id": null, "debit_minor": 0, "credit_minor": 50000, "position": 2 }
        ]
    });
    for (rv_id, ver, sha) in [(rv1_id, 1, &sha1), (rv2_id, 2, &sha2)] {
        sqlx::query(
            "INSERT INTO rails.books_rule_versions (
                 id, owner_type, owner_id, rule_type, rule_id, version_number,
                 definition_sha256, snapshot, evidence, source, created_by_user_id, created_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, '{}'::jsonb, 'books_api', $8, $9)",
        )
        .bind(rv_id)
        .bind(team_id)
        .bind(RAILS_RULE_TYPE_RECURRING)
        .bind(rec_good_id)
        .bind(ver)
        .bind(sha)
        .bind(&snap)
        .bind(user_id)
        .bind(now.naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();
    }
    // Unrelated rule_type (should be ignored cleanly, not flagged).
    sqlx::query(
        "INSERT INTO rails.books_rule_versions (
             id, owner_type, owner_id, rule_type, rule_id, version_number,
             definition_sha256, snapshot, evidence, source, created_at
         ) VALUES ($1, 'Team', $2, 'Books::CategorizationRule', $3, 1, $4, '{}'::jsonb, '{}'::jsonb, 'books_api', $5)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(next_id())
    .bind("c".repeat(64))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();
    // Invalid SHA version (must be flagged & skipped).
    sqlx::query(
        "INSERT INTO rails.books_rule_versions (
             id, owner_type, owner_id, rule_type, rule_id, version_number,
             definition_sha256, snapshot, evidence, source, created_at
         ) VALUES ($1, 'Team', $2, $3, $4, 3, 'not-a-sha', '{}'::jsonb, '{}'::jsonb, 'books_api', $5)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(RAILS_RULE_TYPE_RECURRING)
    .bind(rec_good_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed scheduled entries: posted (linked to rails_je_id + rv1), skipped (rv1), pending (rv2),
    // and one broken posted scheduled entry without journal_entry_id (flagged & skipped).
    let se_posted_id = next_id();
    let se_skipped_id = next_id();
    let se_pending_id = next_id();
    let se_bad_posted_id = next_id();

    sqlx::query(
        "INSERT INTO rails.books_scheduled_entries (
             id, recurring_journal_entry_id, scheduled_date, status, journal_entry_id, rule_version_id, created_at, updated_at
         ) VALUES
             ($1, $5, $6, 1, $10, $11, $13, $13),
             ($2, $5, $7, 2, NULL, $11, $13, $13),
             ($3, $5, $8, 0, NULL, $12, $13, $13),
             ($4, $5, $9, 1, NULL, $12, $13, $13)",
    )
    .bind(se_posted_id)
    .bind(se_skipped_id)
    .bind(se_pending_id)
    .bind(se_bad_posted_id)
    .bind(rec_good_id)
    .bind(d(2026, 1, 1))
    .bind(d(2026, 2, 1))
    .bind(d(2026, 3, 1))
    .bind(d(2026, 4, 1))
    .bind(rails_je_id)
    .bind(rv1_id)
    .bind(rv2_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Run full import!
    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id), default_importers())
        .await
        .unwrap();

    let rec_table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECURRING_ENTRIES)
        .unwrap();
    assert_eq!(rec_table.imported, 1);
    assert_eq!(rec_table.skipped, 1);

    let rv_table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RULE_VERSIONS)
        .unwrap();
    assert_eq!(rv_table.imported, 2);
    assert_eq!(rv_table.skipped, 1);

    let se_table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_SCHEDULED_ENTRIES)
        .unwrap();
    assert_eq!(se_table.imported, 3);
    assert_eq!(se_table.skipped, 1);

    // Inspect imported rows in target VisiBooks DB.
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let rec_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_RECURRING_ENTRIES, rec_good_id)
            .await
            .unwrap()
            .unwrap();
        let je_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, rails_je_id)
            .await
            .unwrap()
            .unwrap();
        let rv1_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_RULE_VERSIONS, rv1_id)
            .await
            .unwrap()
            .unwrap();
        let rv2_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_RULE_VERSIONS, rv2_id)
            .await
            .unwrap()
            .unwrap();

        let rec_row = recurring::get(&mut tx, rec_uuid).await.unwrap().unwrap();
        assert_eq!(rec_row.name, "Equipment Depreciation");
        assert_eq!(rec_row.status, RecurringStatus::Active);
        assert_eq!(rec_row.frequency, Frequency::Monthly);
        assert_eq!(rec_row.source, RecurringSource::FixedAsset);
        assert_eq!(rec_row.current_rule_version_id, Some(rv2_uuid));

        let lines = recurring::list_lines(&mut tx, rec_uuid).await.unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].account_id, exp_uuid);
        assert_eq!(lines[0].side, Side::Debit);
        assert_eq!(lines[0].amount, Cents(50_000));
        assert_eq!(lines[0].contact_id, Some(mapped_contact_uuid));
        assert_eq!(lines[1].account_id, cash_uuid);
        assert_eq!(lines[1].side, Side::Credit);
        assert_eq!(lines[1].amount, Cents(50_000));

        let versions = recurring::list_rule_versions(&mut tx, rec_uuid).await.unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].id, rv2_uuid);
        assert_eq!(versions[0].version_number, 2);
        assert_eq!(versions[0].definition_sha256, sha2);
        assert_eq!(versions[0].snapshot["lines"][0]["account_id"], exp_uuid.to_string());
        assert_eq!(
            versions[0].snapshot["lines"][0]["contact_id"],
            mapped_contact_uuid.to_string()
        );

        let sched = recurring::list_scheduled(
            &mut tx,
            recurring::ScheduledFilter {
                recurring_entry_id: Some(rec_uuid),
                status: None,
                due_as_of: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(sched.len(), 3);
        assert_eq!(sched[0].status, ScheduledStatus::Posted);
        assert_eq!(sched[0].journal_entry_id, Some(je_uuid));
        assert_eq!(sched[0].rule_version_id, Some(rv1_uuid));
        assert_eq!(sched[1].status, ScheduledStatus::Skipped);
        assert_eq!(sched[1].journal_entry_id, None);
        assert_eq!(sched[2].status, ScheduledStatus::Pending);
        assert_eq!(sched[2].rule_version_id, Some(rv2_uuid));
    }

    // Rerun import: completely idempotent (0 imported, 0 updated for all three recurring tables).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id), default_importers())
        .await
        .unwrap();
    for table_name in [
        RAILS_TABLE_RECURRING_ENTRIES,
        RAILS_TABLE_RULE_VERSIONS,
        RAILS_TABLE_SCHEDULED_ENTRIES,
    ] {
        let t = rerun.tables.iter().find(|t| t.table == table_name).unwrap();
        assert_eq!(t.imported, 0, "{table_name}");
        assert_eq!(t.updated, 0, "{table_name}");
    }

    // Incremental sync: pending scheduled entry transitions to skipped in Rails and updates on re-import.
    sqlx::query("UPDATE rails.books_scheduled_entries SET status = 2 WHERE id = $1")
        .bind(se_pending_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let inc = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id), default_importers())
        .await
        .unwrap();
    let inc_se = inc
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_SCHEDULED_ENTRIES)
        .unwrap();
    assert_eq!(inc_se.updated, 1);
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let se_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SCHEDULED_ENTRIES, se_pending_id)
            .await
            .unwrap()
            .unwrap();
        let row = recurring::get_scheduled(&mut tx, se_uuid).await.unwrap().unwrap();
        assert_eq!(row.status, ScheduledStatus::Skipped);
    }
}
