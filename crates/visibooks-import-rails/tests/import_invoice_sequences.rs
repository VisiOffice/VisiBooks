//! Integration tests for importing Rails `books_invoice_sequences` into
//! VisiBooks `invoice_sequences`, verifying:
//! - importing `prefix`, `next_number`, and `cn_next_number` (plus `cn_prefix`),
//! - idempotent re-runs and updates when Rails changes,
//! - dry-run rollback,
//! - flagging duplicate sequence rows and invalid prefix / non-positive numbers
//!   without aborting,
//! - subsequent `invoices::next_invoice_number` continuing seamlessly from the
//!   imported sequence state.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_import_rails::importers::invoice_sequences::RAILS_TABLE_INVOICE_SEQUENCES;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, invoices};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(71_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_invseq_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_invoice_sequences (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            prefix varchar,
            next_number integer NOT NULL DEFAULT 1,
            cn_next_number integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

fn opts(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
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

async fn insert_team_with_owner(pool: &PgPool, name: &str) -> (i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(name)
    .bind(format!("team-{team_id}"))
    .bind(now)
    .execute(pool)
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
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
    (team_id, user_id)
}

#[tokio::test]
async fn imports_invoice_sequence_idempotently_supports_dry_run_and_continues_numbering() {
    let Some(db) = setup_db().await else { return };
    let (team_id, _) = insert_team_with_owner(&db.pool, "Seq Co").await;
    let seq_id = next_id();
    let now = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.books_invoice_sequences
         (id, owner_type, owner_id, prefix, next_number, cn_next_number, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'ACME-', 42, 7, $3, $3)",
    )
    .bind(seq_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls back everything.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_tbl = dry.table(RAILS_TABLE_INVOICE_SEQUENCES).unwrap();
    assert_eq!(dry_tbl.imported, 1);

    let mut tx = db.store.begin_unscoped().await.unwrap();
    assert!(
        import::find_company_by_rails_id(&mut tx, "teams", team_id)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();

    // Real run inserts the sequence and records import_id_map.
    let first = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl1 = first.table(RAILS_TABLE_INVOICE_SEQUENCES).unwrap();
    assert_eq!(tbl1.imported, 1);
    assert_eq!(tbl1.flagged, 0);

    let company_id = first.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let seq = invoices::get_sequence(&mut tx, company_id).await.unwrap().unwrap();
    assert_eq!(seq.prefix, "ACME-");
    assert_eq!(seq.next_number, 42);
    assert_eq!(seq.cn_prefix, "CN-");
    assert_eq!(seq.cn_next_number, 7);
    assert_eq!(
        import::lookup_id(&mut tx, company_id, RAILS_TABLE_INVOICE_SEQUENCES, seq_id)
            .await
            .unwrap(),
        Some(company_id)
    );
    tx.rollback().await.unwrap();

    // Re-run is idempotent (`skipped` / unchanged, 0 imported, 0 updated).
    let second = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl2 = second.table(RAILS_TABLE_INVOICE_SEQUENCES).unwrap();
    assert_eq!(tbl2.imported, 0);
    assert_eq!(tbl2.updated, 0);
    assert_eq!(tbl2.skipped, 1);

    // Updating Rails sequence updates target on next run.
    sqlx::query("UPDATE rails.books_invoice_sequences SET next_number = 45, cn_next_number = 9 WHERE id = $1")
        .bind(seq_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl3 = third.table(RAILS_TABLE_INVOICE_SEQUENCES).unwrap();
    assert_eq!(tbl3.updated, 1);

    // Subsequent numbering continues right at ACME-00045.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let assigned = invoices::next_invoice_number(&mut tx, company_id, fixed_now())
        .await
        .unwrap();
    assert_eq!(assigned, "ACME-00045");
    let after = invoices::get_sequence(&mut tx, company_id).await.unwrap().unwrap();
    assert_eq!(after.next_number, 46);
    assert_eq!(after.cn_next_number, 9);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn flags_invalid_values_and_duplicate_rows_without_aborting() {
    let Some(db) = setup_db().await else { return };
    let (team_id, _) = insert_team_with_owner(&db.pool, "Bad Seq Co").await;
    let first_id = next_id();
    let dup_id = next_id();
    let now = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.books_invoice_sequences
         (id, owner_type, owner_id, prefix, next_number, cn_next_number, created_at, updated_at)
         VALUES ($1, 'Team', $2, '   ', 0, -3, $3, $3),
                ($4, 'Team', $2, 'DUP-', 99, 1, $3, $3)",
    )
    .bind(first_id)
    .bind(team_id)
    .bind(now)
    .bind(dup_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id, false), default_importers())
        .await
        .unwrap();

    let tbl = report.table(RAILS_TABLE_INVOICE_SEQUENCES).unwrap();
    assert_eq!(tbl.imported, 1);
    assert_eq!(tbl.skipped, 1);
    let codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_INVOICE_SEQUENCES)
        .map(|f| f.code.as_str())
        .collect();
    assert!(codes.contains(&"duplicate_sequence_row"), "{codes:?}");
    assert!(codes.contains(&"invalid_prefix_defaulted"), "{codes:?}");
    assert!(codes.contains(&"invalid_next_number_defaulted"), "{codes:?}");
    assert!(codes.contains(&"invalid_cn_next_number_defaulted"), "{codes:?}");

    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let seq = invoices::get_sequence(&mut tx, report.company_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq.prefix, "INV-");
    assert_eq!(seq.next_number, 1);
    assert_eq!(seq.cn_prefix, "CN-");
    assert_eq!(seq.cn_next_number, 1);
    tx.rollback().await.unwrap();
}
