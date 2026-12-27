//! Integration tests for importing Rails `books_exception_dismissals`,
//! `books_exception_sightings`, and `books_health_snapshots` via
//! `visibooks-import-rails` (issue #108).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::exceptions::DismissalAction;
use visibooks_import_rails::importers::contacts::RAILS_TABLE_CONTACTS;
use visibooks_import_rails::importers::exceptions::{
    RAILS_TABLE_EXCEPTION_DISMISSALS, RAILS_TABLE_EXCEPTION_SIGHTINGS, RAILS_TABLE_HEALTH_SNAPSHOTS,
};
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, exceptions as store_exc, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(108_000);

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
            let name = format!("vbimp_exc_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_exception_dismissals (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            user_id bigint NOT NULL,
            category varchar NOT NULL,
            resource_type varchar,
            resource_id bigint,
            action integer NOT NULL DEFAULT 0,
            reason text,
            snooze_until date,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_exception_sightings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            category varchar NOT NULL,
            resource_type varchar,
            resource_id bigint,
            first_seen_at timestamp NOT NULL,
            last_seen_at timestamp NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_health_snapshots (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            snapshot_date date NOT NULL,
            health_score integer NOT NULL,
            critical_count integer NOT NULL DEFAULT 0,
            warning_count integer NOT NULL DEFAULT 0,
            info_count integer NOT NULL DEFAULT 0,
            total_count integer NOT NULL DEFAULT 0,
            category_counts jsonb NOT NULL DEFAULT '{}'::jsonb,
            overdue_ar_total_minor bigint DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_dismissals_sightings_and_health_snapshots_idempotently() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();
    let naive_now = now.naive_utc();
    let team_id = next_id();
    let user_id = next_id();
    let missing_user_id = next_id();
    let contact_id = next_id();
    let missing_contact_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Northwind Builders', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("northwind-{team_id}"))
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Jordan Lee', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("jordan-{user_id}@example.test"))
    .bind(format!("jordan-{user_id}"))
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Harbor Supply', 0, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Valid snoozed dismissal targeting Books::Contact
    let dism_snooze_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_exception_dismissals
         (id, owner_type, owner_id, user_id, category, resource_type, resource_id, action, reason, snooze_until, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'overdue_ar', 'Books::Contact', $4, 0, 'Customer promised Friday', '2026-11-27', $5, $5)",
    )
    .bind(dism_snooze_id)
    .bind(team_id)
    .bind(user_id)
    .bind(contact_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Category-wide dismissal of invalidated_reconciliations with missing reason + missing user -> defaulted & flagged
    let dism_reason_default_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_exception_dismissals
         (id, owner_type, owner_id, user_id, category, resource_type, resource_id, action, reason, snooze_until, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'invalidated_reconciliations', NULL, NULL, 1, NULL, NULL, $4, $4)",
    )
    .bind(dism_reason_default_id)
    .bind(team_id)
    .bind(missing_user_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Retired payroll dismissal -> skipped & flagged
    let dism_retired_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_exception_dismissals
         (id, owner_type, owner_id, user_id, category, resource_type, resource_id, action, reason, snooze_until, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'unreconciled_payroll', 'Books::PayrollRun', 999, 1, NULL, NULL, $4, $4)",
    )
    .bind(dism_retired_id)
    .bind(team_id)
    .bind(user_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Dismissal pointing to unmapped contact -> skipped & flagged
    let dism_unmapped_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_exception_dismissals
         (id, owner_type, owner_id, user_id, category, resource_type, resource_id, action, reason, snooze_until, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'overdue_ar', 'Books::Contact', $4, 1, NULL, NULL, $5, $5)",
    )
    .bind(dism_unmapped_id)
    .bind(team_id)
    .bind(user_id)
    .bind(missing_contact_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Sightings: one valid, one retired resource_type
    let sight_ok_id = next_id();
    let first_seen = Utc.with_ymd_and_hms(2026, 11, 10, 8, 0, 0).unwrap().naive_utc();
    let last_seen = Utc.with_ymd_and_hms(2026, 11, 19, 18, 0, 0).unwrap().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_exception_sightings
         (id, owner_type, owner_id, category, resource_type, resource_id, first_seen_at, last_seen_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'overdue_ar', 'Books::Contact', $3, $4, $5, $4, $5)",
    )
    .bind(sight_ok_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(first_seen)
    .bind(last_seen)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_exception_sightings
         (id, owner_type, owner_id, category, resource_type, resource_id, first_seen_at, last_seen_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'unreconciled_payroll', 'Books::PayrollRun', 42, $3, $4, $3, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(first_seen)
    .bind(last_seen)
    .execute(&db.pool)
    .await
    .unwrap();

    // Health snapshots: 2 valid + 1 out-of-range score (clamped) + 1 negative count (skipped)
    sqlx::query(
        "INSERT INTO rails.books_health_snapshots
         (id, owner_type, owner_id, snapshot_date, health_score, critical_count, warning_count, info_count, total_count, category_counts, overdue_ar_total_minor, created_at, updated_at)
         VALUES
           ($1, 'Team', $2, '2026-11-18', 80, 1, 1, 0, 2, '{\"overdue_ar\":1,\"bills_due_soon\":1}'::jsonb, 45000, $5, $5),
           ($3, 'Team', $2, '2026-11-19', 120, 0, 0, 0, 0, '{}'::jsonb, 0, $5, $5),
           ($4, 'Team', $2, '2026-11-20', 50, -1, 0, 0, 0, '{}'::jsonb, 0, $5, $5)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(next_id())
    .bind(next_id())
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        dry_run: true,
        now,
    };

    // Dry-run commits nothing
    let dry = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("dry run");
    assert!(dry.dry_run);

    // Real run
    let commit_opts = ImportOptions {
        dry_run: false,
        ..opts.clone()
    };
    let first = run_import_on_pools(&db.pool, &db.store, &commit_opts, default_importers())
        .await
        .expect("first import");
    let company_id = first.company_id;

    let dism_table = first.table(RAILS_TABLE_EXCEPTION_DISMISSALS).unwrap();
    assert_eq!(dism_table.imported, 2);
    assert_eq!(dism_table.skipped, 2);
    let dism_flags: Vec<&str> = first
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_EXCEPTION_DISMISSALS)
        .map(|f| f.code.as_str())
        .collect();
    assert!(dism_flags.contains(&"missing_required_reason_defaulted"));
    assert!(dism_flags.contains(&"missing_user"));
    assert!(dism_flags.contains(&"retired_or_unknown_category"));
    assert!(dism_flags.contains(&"unmapped_resource_id"));

    let sight_table = first.table(RAILS_TABLE_EXCEPTION_SIGHTINGS).unwrap();
    assert_eq!(sight_table.imported, 1);
    assert_eq!(sight_table.skipped, 1);

    let snap_table = first.table(RAILS_TABLE_HEALTH_SNAPSHOTS).unwrap();
    assert_eq!(snap_table.imported, 2);
    assert_eq!(snap_table.skipped, 1);

    // Verify stored rows inside RLS-scoped tx
    let mut tx = db.store.begin(company_id).await.unwrap();
    let mapped_contact = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CONTACTS, contact_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_user = import::lookup_id(&mut tx, company_id, RAILS_TABLE_USERS, user_id)
        .await
        .unwrap()
        .unwrap();

    let dismissals = store_exc::list_dismissals(&mut tx, None).await.unwrap();
    assert_eq!(dismissals.len(), 2);
    let snooze = dismissals.iter().find(|d| d.category == "overdue_ar").unwrap();
    assert_eq!(snooze.action, DismissalAction::Snoozed);
    assert_eq!(snooze.resource_type.as_deref(), Some("contact"));
    assert_eq!(snooze.resource_id, Some(mapped_contact));
    assert_eq!(snooze.created_by_id, Some(mapped_user));
    assert_eq!(
        snooze.snooze_until,
        Some(NaiveDate::from_ymd_opt(2026, 11, 27).unwrap())
    );

    let recon_dism = dismissals
        .iter()
        .find(|d| d.category == "invalidated_reconciliations")
        .unwrap();
    assert_eq!(recon_dism.action, DismissalAction::Dismissed);
    assert!(recon_dism.reason.as_deref().is_some_and(|r| !r.is_empty()));
    assert_eq!(recon_dism.created_by_id, None);

    let sightings = store_exc::list_sightings_map(&mut tx).await.unwrap();
    assert_eq!(sightings.len(), 1);
    let only_sighting = sightings.values().next().unwrap();
    assert_eq!(
        only_sighting.first_seen_at.date_naive(),
        NaiveDate::from_ymd_opt(2026, 11, 10).unwrap()
    );
    assert_eq!(
        only_sighting.last_seen_at.date_naive(),
        NaiveDate::from_ymd_opt(2026, 11, 19).unwrap()
    );

    let snaps = store_exc::list_health_snapshots(
        &mut tx,
        NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(snaps.len(), 2);
    assert_eq!(snaps[0].health_score, 80);
    assert_eq!(snaps[0].overdue_ar_total_cents, Cents(45_000));
    assert_eq!(snaps[0].category_counts.get("overdue_ar"), Some(&1));
    assert_eq!(snaps[1].health_score, 100); // clamped from 120
    tx.rollback().await.ok();

    // Idempotent second run updates rather than duplicating
    let second = run_import_on_pools(&db.pool, &db.store, &commit_opts, default_importers())
        .await
        .expect("second import");
    let d2 = second.table(RAILS_TABLE_EXCEPTION_DISMISSALS).unwrap();
    assert_eq!(d2.imported, 0);
    assert_eq!(d2.updated, 2);

    let s2 = second.table(RAILS_TABLE_HEALTH_SNAPSHOTS).unwrap();
    assert_eq!(s2.imported, 0);
    assert_eq!(s2.updated, 2);
}
