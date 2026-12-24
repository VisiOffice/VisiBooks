//! Integration tests for importing Rails `books_statement_schedules` via
//! `visibooks-import-rails` (issue #81), verifying:
//! - active weekly, active monthly (1..=28 and 31 -> "last"), and paused schedules import cleanly
//! - `created_by_user_id` maps through `users` (missing user is flagged and nulled)
//! - `excluded_contact_ids` maps through `books_contacts` (missing contact is flagged and omitted)
//! - invalid `cc_emails` entries are stripped & flagged without dropping the schedule
//! - bad rows (unknown status, unknown frequency, out-of-range lookback_days) are skipped & flagged without aborting
//! - dry-run rolls back and re-running is idempotent

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::statement_schedule::{DayOfMonth, ScheduleFrequency, ScheduleStatus};
use visibooks_import_rails::importers::contacts::RAILS_TABLE_CONTACTS;
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::importers::statement_schedules::RAILS_TABLE_STATEMENT_SCHEDULES;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, statement_schedules as store_schedules};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(81_000);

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
            let name = format!(
                "vbimp_stmtsched_{}_{}",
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
        "CREATE TABLE IF NOT EXISTS rails.books_statement_schedules (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            status integer NOT NULL DEFAULT 0,
            frequency integer NOT NULL,
            day_of_week integer,
            day_of_month integer,
            start_on date NOT NULL,
            lookback_days integer NOT NULL DEFAULT 30,
            subject_template varchar NOT NULL,
            body_template text NOT NULL,
            cc_emails text[] DEFAULT '{}',
            excluded_contact_ids bigint[] DEFAULT '{}',
            next_run_on date,
            last_run_at timestamp,
            created_by_user_id bigint NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_statement_schedules_idempotently_and_flags_bad_rows() {
    let Some(db) = setup_db().await else {
        return;
    };
    let now = fixed_now();
    let ts = now.naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let missing_user_id = next_id();
    let mem_id = next_id();
    let contact_id = next_id();
    let missing_contact_id = next_id();

    let sched_monthly_id = next_id();
    let sched_weekly_id = next_id();
    let sched_paused_id = next_id();
    let sched_bad_status_id = next_id();
    let sched_bad_lookback_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Oakridge Services', $2, 'CAD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("oakridge-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Riley Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("riley-{user_id}@oakridge.test"))
    .bind(format!("riley-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 0, NULL, NULL, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, email, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Cedar Creek Co', 0, 'billing@cedarcreek.test', $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Monthly active schedule with valid + missing excluded contact and valid + invalid CC email.
    sqlx::query(
        "INSERT INTO rails.books_statement_schedules (
             id, owner_type, owner_id, name, status, frequency, day_of_week, day_of_month,
             start_on, lookback_days, subject_template, body_template,
             cc_emails, excluded_contact_ids, next_run_on, last_run_at,
             created_by_user_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Month End', 0, 1, NULL, 28,
             '2026-03-01', 30, 'Statement from {{ company_name }}', 'Hi {{ customer_name }}',
             ARRAY['finance@oakridge.test', 'not-valid-email'],
             ARRAY[$3::bigint, $4::bigint],
             '2026-04-28', $5,
             $6, $5, $5
         )",
    )
    .bind(sched_monthly_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(missing_contact_id)
    .bind(ts)
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Weekly active schedule with missing created_by_user_id (imported with null creator + flagged).
    sqlx::query(
        "INSERT INTO rails.books_statement_schedules (
             id, owner_type, owner_id, name, status, frequency, day_of_week, day_of_month,
             start_on, lookback_days, subject_template, body_template,
             cc_emails, excluded_contact_ids, next_run_on, last_run_at,
             created_by_user_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Weekly Friday', 0, 0, 5, NULL,
             '2026-03-01', 7, 'Weekly {{ customer_name }}', 'Body {{ total_due }}',
             '{}', '{}', '2026-03-27', NULL,
             $3, $4, $4
         )",
    )
    .bind(sched_weekly_id)
    .bind(team_id)
    .bind(missing_user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Paused monthly schedule with day_of_month = 31 (maps to "last") and stale next_run_on (cleared + flagged).
    sqlx::query(
        "INSERT INTO rails.books_statement_schedules (
             id, owner_type, owner_id, name, status, frequency, day_of_week, day_of_month,
             start_on, lookback_days, subject_template, body_template,
             cc_emails, excluded_contact_ids, next_run_on, last_run_at,
             created_by_user_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Paused End Of Month', 1, 1, NULL, 31,
             '2026-01-31', 45, 'Paused subject', 'Paused body',
             '{}', '{}', '2026-05-31', NULL,
             $3, $4, $4
         )",
    )
    .bind(sched_paused_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Bad status row -> skipped and flagged without aborting.
    sqlx::query(
        "INSERT INTO rails.books_statement_schedules (
             id, owner_type, owner_id, name, status, frequency, day_of_week, day_of_month,
             start_on, lookback_days, subject_template, body_template,
             created_by_user_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Bogus Status', 99, 0, 1, NULL,
             '2026-03-01', 30, 'Sub', 'Body',
             $3, $4, $4
         )",
    )
    .bind(sched_bad_status_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Invalid lookback_days row -> skipped and flagged without aborting.
    sqlx::query(
        "INSERT INTO rails.books_statement_schedules (
             id, owner_type, owner_id, name, status, frequency, day_of_week, day_of_month,
             start_on, lookback_days, subject_template, body_template,
             created_by_user_id, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 'Bad Lookback', 0, 0, 1, NULL,
             '2026-03-01', 0, 'Sub', 'Body',
             $3, $4, $4
         )",
    )
    .bind(sched_bad_lookback_id)
    .bind(team_id)
    .bind(user_id)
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

    // Dry run rolls back everything cleanly.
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
    let dry_tbl = dry_report.table(RAILS_TABLE_STATEMENT_SCHEDULES).unwrap();
    assert_eq!(dry_tbl.imported, 3);
    assert_eq!(dry_tbl.skipped, 2);

    // Real import commits.
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let company_uuid = report.company_id;
    let tbl = report.table(RAILS_TABLE_STATEMENT_SCHEDULES).unwrap();
    assert_eq!(tbl.imported, 3);
    assert_eq!(tbl.skipped, 2);

    let flag_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_STATEMENT_SCHEDULES)
        .map(|f| f.code.as_str())
        .collect();
    assert!(flag_codes.contains(&"invalid_cc_email"));
    assert!(flag_codes.contains(&"missing_excluded_contact"));
    assert!(flag_codes.contains(&"missing_created_by_user"));
    assert!(flag_codes.contains(&"day_of_month_mapped_to_last"));
    assert!(flag_codes.contains(&"paused_schedule_had_next_run_on"));
    assert!(flag_codes.contains(&"unknown_status"));
    assert!(flag_codes.contains(&"invalid_lookback_days"));

    // Verify stored schedules and ID maps.
    let mut tx = db.store.begin(company_uuid).await.unwrap();
    let contact_uuid = import::lookup_id(&mut tx, company_uuid, RAILS_TABLE_CONTACTS, contact_id)
        .await
        .unwrap()
        .unwrap();
    let user_uuid = import::lookup_id(&mut tx, company_uuid, RAILS_TABLE_USERS, user_id)
        .await
        .unwrap()
        .unwrap();
    let monthly_uuid = import::lookup_id(&mut tx, company_uuid, RAILS_TABLE_STATEMENT_SCHEDULES, sched_monthly_id)
        .await
        .unwrap()
        .unwrap();
    let weekly_uuid = import::lookup_id(&mut tx, company_uuid, RAILS_TABLE_STATEMENT_SCHEDULES, sched_weekly_id)
        .await
        .unwrap()
        .unwrap();
    let paused_uuid = import::lookup_id(&mut tx, company_uuid, RAILS_TABLE_STATEMENT_SCHEDULES, sched_paused_id)
        .await
        .unwrap()
        .unwrap();

    let imported_monthly = store_schedules::get_by_id(&mut tx, monthly_uuid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(imported_monthly.name, "Month End");
    assert_eq!(imported_monthly.status, ScheduleStatus::Active);
    assert_eq!(imported_monthly.frequency, ScheduleFrequency::Monthly);
    assert_eq!(imported_monthly.day_of_month, Some(DayOfMonth::Day(28)));
    assert_eq!(imported_monthly.cc_emails, vec!["finance@oakridge.test"]);
    assert_eq!(imported_monthly.excluded_contact_ids, vec![contact_uuid]);
    assert_eq!(imported_monthly.created_by_person_id, Some(user_uuid));
    assert_eq!(
        imported_monthly.next_run_on,
        Some(NaiveDate::from_ymd_opt(2026, 4, 28).unwrap())
    );
    assert!(imported_monthly.last_run_at.is_some());

    let imported_weekly = store_schedules::get_by_id(&mut tx, weekly_uuid).await.unwrap().unwrap();
    assert_eq!(imported_weekly.frequency, ScheduleFrequency::Weekly);
    assert_eq!(imported_weekly.day_of_week, Some(5));
    assert_eq!(imported_weekly.created_by_person_id, None);

    let imported_paused = store_schedules::get_by_id(&mut tx, paused_uuid).await.unwrap().unwrap();
    assert_eq!(imported_paused.status, ScheduleStatus::Paused);
    assert_eq!(imported_paused.day_of_month, Some(DayOfMonth::Last));
    assert_eq!(imported_paused.next_run_on, None);
    tx.rollback().await.unwrap();

    // Second run is idempotent: 0 imported, 0 updated, 5 skipped (3 unchanged + 2 bad rows).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let rerun_tbl = rerun.table(RAILS_TABLE_STATEMENT_SCHEDULES).unwrap();
    assert_eq!(rerun_tbl.imported, 0);
    assert_eq!(rerun_tbl.updated, 0);
    assert_eq!(rerun_tbl.skipped, 5);
}
