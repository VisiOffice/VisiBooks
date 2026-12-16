//! Integration tests for importing Rails `books_services` via
//! `visibooks-import-rails`, verifying:
//! - field mapping (`name`, `description`, `default_unit_price_cents`,
//!   `revenue_account_id`, `default_tax_rate_id`, `archived` -> `archived_at`,
//!   `external_source` -> `source`, `external_id`, timestamps),
//! - flagging & clearing bad optional fields (negative price, non-revenue
//!   account, unimported revenue account, unimported tax rate) while still
//!   importing the service row,
//! - flagging & skipping bad/conflicting rows (blank name, case-insensitive
//!   duplicate name, duplicate external_id) without aborting the batch,
//! - resolving `default_tax_rate_id` once `books_tax_rates` entries exist in
//!   `import_id_map`,
//! - ignoring other-team and non-team rows,
//! - dry-run rollback, idempotent re-run, and incremental updates.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_import_rails::importers::services::{RAILS_TABLE_SERVICES, RAILS_TABLE_TAX_RATES};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, services};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(40_000);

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
                "vbimp_services_{}_{}",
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
async fn imports_services_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();
    let updated_archived = Utc.with_ymd_and_hms(2026, 8, 20, 10, 0, 0).unwrap();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Services Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("services-co-{team_id}"))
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
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 0, NULL, ARRAY['gl','ar'], $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed one revenue account (account_type = 3) and one expense account (account_type = 4).
    let rev_acct_rails_id = next_id();
    let exp_acct_rails_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_accounts
         (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES
         ($1, 'Team', $3, '4000', 'Service Revenue', 3, 'income', 1, true, $4, $4),
         ($2, 'Team', $3, '5000', 'Operating Expense', 4, 'other_expense', 0, true, $4, $4)",
    )
    .bind(rev_acct_rails_id)
    .bind(exp_acct_rails_id)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Clean active service with valid revenue account and external identity.
    let s_clean = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, description, default_unit_price_cents,
          revenue_account_id, default_tax_rate_id, archived, external_source, external_id,
          created_at, updated_at)
         VALUES ($1, 'Team', $2, '  Lawn Maintenance  ', '  Weekly service  ', 12500,
                 $3, NULL, false, 'jobber', 'svc-1', $4, $4)",
    )
    .bind(s_clean)
    .bind(team_id)
    .bind(rev_acct_rails_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Archived service with zero price and unimported default_tax_rate_id (flagged & cleared).
    let s_archived = next_id();
    let rails_tax_rate_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, description, default_unit_price_cents,
          revenue_account_id, default_tax_rate_id, archived, external_source, external_id,
          created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Legacy Package', '   ', 0,
                 NULL, $3, true, NULL, NULL, $4, $5)",
    )
    .bind(s_archived)
    .bind(team_id)
    .bind(rails_tax_rate_id)
    .bind(now.naive_utc())
    .bind(updated_archived.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Service with non-revenue account and negative price -> both flagged & cleared, row still imports.
    let s_bad_opt = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, description, default_unit_price_cents,
          revenue_account_id, default_tax_rate_id, archived, external_source, external_id,
          created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Bad Optional Fields', 'Desc', -500,
                 $3, NULL, false, NULL, NULL, $4, $4)",
    )
    .bind(s_bad_opt)
    .bind(team_id)
    .bind(exp_acct_rails_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Service referencing unimported revenue_account_id -> flagged & cleared, row still imports.
    let s_missing_acct = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, default_unit_price_cents, revenue_account_id,
          archived, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Missing Acct Svc', 5000, $3, false, $4, $4)",
    )
    .bind(s_missing_acct)
    .bind(team_id)
    .bind(999_999_999i64)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Blank name -> skipped & flagged missing_name.
    let s_blank = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, archived, created_at, updated_at)
         VALUES ($1, 'Team', $2, '   ', false, $3, $3)",
    )
    .bind(s_blank)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 6. Case-insensitive duplicate name -> skipped & flagged duplicate_name.
    let s_dup_name = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, archived, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'lawn maintenance', false, $3, $3)",
    )
    .bind(s_dup_name)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 7. Duplicate (external_source, external_id) -> skipped & flagged duplicate_external_id.
    let s_dup_ext = next_id();
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, archived, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Distinct Name Dup Ext', false, 'jobber', 'svc-1', $3, $3)",
    )
    .bind(s_dup_ext)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 8. Non-team and other-team rows -> must NOT be imported.
    sqlx::query(
        "INSERT INTO rails.books_services
         (id, owner_type, owner_id, name, archived, created_at, updated_at)
         VALUES
         ($1, 'User', $3, 'Personal Service', false, $5, $5),
         ($2, 'Team', $4, 'Other Team Service', false, $5, $5)",
    )
    .bind(next_id())
    .bind(next_id())
    .bind(team_id)
    .bind(other_team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry-run rolls back cleanly and reports exact counts + flags.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_svc = dry.table(RAILS_TABLE_SERVICES).unwrap();
    assert_eq!(dry_svc.imported, 4);
    assert_eq!(dry_svc.skipped, 3);
    assert!(
        dry.flagged.iter().any(|f| f.table == RAILS_TABLE_SERVICES
            && f.rails_id == s_archived
            && f.code == "missing_default_tax_rate")
    );
    assert!(dry.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_SERVICES && f.rails_id == s_bad_opt && f.code == "negative_default_unit_price"
    }));
    assert!(
        dry.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_SERVICES && f.rails_id == s_bad_opt && f.code == "non_revenue_account")
    );
    assert!(dry.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_SERVICES && f.rails_id == s_missing_acct && f.code == "missing_revenue_account"
    }));
    assert!(
        dry.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_SERVICES && f.rails_id == s_blank && f.code == "missing_name")
    );
    assert!(
        dry.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_SERVICES && f.rails_id == s_dup_name && f.code == "duplicate_name")
    );
    assert!(
        dry.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_SERVICES && f.rails_id == s_dup_ext && f.code == "duplicate_external_id")
    );

    // Real run persists rows and ID mappings.
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = first.company_id;
    let first_svc = first.table(RAILS_TABLE_SERVICES).unwrap();
    assert_eq!(first_svc.imported, 4);
    assert_eq!(first_svc.updated, 0);
    assert_eq!(first_svc.skipped, 3);

    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let rev_uuid = import::lookup_id(&mut tx, company_id, "books_accounts", rev_acct_rails_id)
            .await
            .unwrap()
            .unwrap();

        let clean_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_clean)
            .await
            .unwrap()
            .unwrap();
        let clean = services::get_by_id(&mut tx, clean_id).await.unwrap().unwrap();
        assert_eq!(clean.name, "Lawn Maintenance");
        assert_eq!(clean.description.as_deref(), Some("Weekly service"));
        assert_eq!(clean.default_unit_price_cents, Some(Cents(12_500)));
        assert_eq!(clean.revenue_account_id, Some(rev_uuid));
        assert_eq!(clean.source.as_deref(), Some("jobber"));
        assert_eq!(clean.external_id.as_deref(), Some("svc-1"));
        assert!(clean.archived_at.is_none());

        let arch_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_archived)
            .await
            .unwrap()
            .unwrap();
        let arch = services::get_by_id(&mut tx, arch_id).await.unwrap().unwrap();
        assert_eq!(arch.name, "Legacy Package");
        assert!(arch.description.is_none());
        assert_eq!(arch.default_unit_price_cents, Some(Cents::ZERO));
        assert!(arch.default_tax_rate_id.is_none());
        assert_eq!(arch.archived_at, Some(updated_archived));

        let bad_opt_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_bad_opt)
            .await
            .unwrap()
            .unwrap();
        let bad_opt = services::get_by_id(&mut tx, bad_opt_id).await.unwrap().unwrap();
        assert!(bad_opt.default_unit_price_cents.is_none());
        assert!(bad_opt.revenue_account_id.is_none());

        // Skipped rows have no id_map entry.
        assert!(
            import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_dup_name)
                .await
                .unwrap()
                .is_none()
        );
    }

    // Second run is idempotent: 0 imported, 0 updated, 7 skipped (4 unchanged + 3 invalid).
    let second = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let second_svc = second.table(RAILS_TABLE_SERVICES).unwrap();
    assert_eq!(second_svc.imported, 0);
    assert_eq!(second_svc.updated, 0);
    assert_eq!(second_svc.skipped, 7);

    // Pre-seed a `books_tax_rates` id_map entry (as #69's importer will do)
    // and mutate `s_clean` in Rails; re-import updates both cleanly.
    let mapped_tax_uuid = Uuid::now_v7();
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        // The id map must point at a real tax rate: services.default_tax_rate_id has a foreign key.
        sqlx::query(
            "INSERT INTO tax_rates (id, company_id, name, rate_millipercent, kind, created_at, updated_at)
             VALUES ($1, $2, 'Imported Sales Tax', 8250, 'sales', $3, $3)",
        )
        .bind(mapped_tax_uuid)
        .bind(company_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
        import::record_id(
            &mut tx,
            company_id,
            RAILS_TABLE_TAX_RATES,
            rails_tax_rate_id,
            mapped_tax_uuid,
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    sqlx::query("UPDATE rails.books_services SET default_unit_price_cents = 15000, updated_at = $2 WHERE id = $1")
        .bind(s_clean)
        .bind((now + chrono::Duration::hours(1)).naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let third_svc = third.table(RAILS_TABLE_SERVICES).unwrap();
    assert_eq!(third_svc.imported, 0);
    assert_eq!(third_svc.updated, 2);
    assert_eq!(third_svc.skipped, 5);
    assert!(
        !third.flagged.iter().any(|f| f.table == RAILS_TABLE_SERVICES
            && f.rails_id == s_archived
            && f.code == "missing_default_tax_rate")
    );

    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let clean_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_clean)
            .await
            .unwrap()
            .unwrap();
        let clean = services::get_by_id(&mut tx, clean_id).await.unwrap().unwrap();
        assert_eq!(clean.default_unit_price_cents, Some(Cents(15_000)));

        let arch_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_SERVICES, s_archived)
            .await
            .unwrap()
            .unwrap();
        let arch = services::get_by_id(&mut tx, arch_id).await.unwrap().unwrap();
        assert_eq!(arch.default_tax_rate_id, Some(mapped_tax_uuid));
    }
}
