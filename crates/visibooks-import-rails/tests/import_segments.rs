//! Integration tests for importing Rails `books_segment_types`,
//! `books_segments`, and `books_account_segment_requirements`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::{PgPool, Row};
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::segment::SegmentStatus;
use visibooks_import_rails::{
    BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, TableImporter, TableOutcome, default_importers,
    run_import_on_pools,
};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::{Store, import, segments};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(5000);

fn next_rails_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap()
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
            let name = format!("vbseg_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_segment_types (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            code varchar NOT NULL,
            position integer NOT NULL DEFAULT 0,
            active boolean NOT NULL DEFAULT true,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_segments (
            id bigint PRIMARY KEY,
            segment_type_id bigint NOT NULL,
            parent_id bigint,
            name varchar NOT NULL,
            code varchar NOT NULL,
            active boolean NOT NULL DEFAULT true,
            status integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_account_segment_requirements (
            id bigint PRIMARY KEY,
            account_id bigint NOT NULL,
            segment_type_id bigint NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

/// Minimal test importer for `books_accounts` so requirement tests can resolve
/// imported account UUIDs via `import_id_map`.
struct TestAccountsImporter;

impl TableImporter for TestAccountsImporter {
    fn table_name(&self) -> &'static str {
        "books_accounts"
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new("books_accounts");
            let rows = sqlx::query(
                "SELECT id, number, name, created_at::timestamptz AS created_at
                 FROM books_accounts
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if cx.lookup_id("books_accounts", rails_id).await?.is_some() {
                    outcome.record_skipped();
                    continue;
                }
                let number: String = row.get("number");
                let name: String = row.get("name");
                let created_at: DateTime<Utc> = row.get("created_at");
                let acct = accounts::create(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewAccount {
                        number: &number,
                        name: &name,
                        account_type: AccountType::Expense,
                        sub_type: None,
                        normal_balance: NormalBalance::Debit,
                        cash_flow_category: None,
                        is_1099_reportable: false,
                        parent_id: None,
                        counterparty_company_id: None,
                        faces_owner: false,
                    },
                    created_at,
                )
                .await
                .unwrap();
                cx.record_id("books_accounts", rails_id, acct.id).await?;
                outcome.record_imported();
            }
            Ok(outcome)
        })
    }
}

fn importers_with_test_accounts() -> Vec<Box<dyn TableImporter>> {
    let mut list: Vec<Box<dyn TableImporter>> = vec![Box::new(TestAccountsImporter)];
    list.extend(default_importers());
    list
}

fn opts(db: &TestDb, rails_company_id: i64) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id,
        dry_run: false,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        now: fixed_now(),
    }
}

async fn insert_team(pool: &PgPool, id: i64, name: &str) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(format!("team-{id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_account(pool: &PgPool, id: i64, team_id: i64, number: &str, name: &str) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(team_id)
    .bind(number)
    .bind(name)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_type(pool: &PgPool, id: i64, team_id: i64, name: &str, code: &str, position: i32, active: bool) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_segment_types (id, owner_type, owner_id, name, code, position, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(team_id)
    .bind(name)
    .bind(code)
    .bind(position)
    .bind(active)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_segment(
    pool: &PgPool,
    id: i64,
    segment_type_id: i64,
    parent_id: Option<i64>,
    name: &str,
    code: &str,
    active: bool,
    status: i32,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_segments (id, segment_type_id, parent_id, name, code, active, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(segment_type_id)
    .bind(parent_id)
    .bind(name)
    .bind(code)
    .bind(active)
    .bind(status)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_req(pool: &PgPool, id: i64, account_id: i64, segment_type_id: i64) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_account_segment_requirements (id, account_id, segment_type_id, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)",
    )
    .bind(id)
    .bind(account_id)
    .bind(segment_type_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn imports_segment_types_segments_hierarchy_and_requirements_idempotently() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let other_team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Dimension Co").await;
    insert_team(&db.pool, other_team_id, "Other Co").await;

    let acct_id = next_rails_id();
    insert_account(&db.pool, acct_id, team_id, "5100", "Repairs").await;

    let type_prop = next_rails_id();
    let type_job = next_rails_id();
    let other_type = next_rails_id();
    insert_type(&db.pool, type_prop, team_id, "Property", "property", 0, true).await;
    insert_type(&db.pool, type_job, team_id, "Job", "job", 1, true).await;
    insert_type(&db.pool, other_type, other_team_id, "Other", "property", 0, true).await;

    // Deliberately give the child a LOWER Rails id than its parent to verify
    // topological ordering resolves parents before children.
    let child_id = next_rails_id();
    let parent_id = next_rails_id();
    let closed_job_id = next_rails_id();
    let other_seg_id = next_rails_id();
    insert_segment(&db.pool, parent_id, type_prop, None, "West Region", "west", true, 1).await;
    insert_segment(
        &db.pool,
        child_id,
        type_prop,
        Some(parent_id),
        "721 Oak St",
        "oak_st",
        true,
        0,
    )
    .await;
    insert_segment(&db.pool, closed_job_id, type_job, None, "Job 2025", "J-2025", false, 3).await;
    insert_segment(&db.pool, other_seg_id, other_type, None, "Other Seg", "other", true, 0).await;

    let req_id = next_rails_id();
    insert_req(&db.pool, req_id, acct_id, type_prop).await;

    let first = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();

    assert_eq!(first.table("books_segment_types").unwrap().imported, 2);
    assert_eq!(first.table("books_segments").unwrap().imported, 3);
    assert_eq!(first.table("books_account_segment_requirements").unwrap().imported, 1);
    assert!(
        first.flagged.iter().all(|f| f.table == "memberships"),
        "unexpected flags: {:?}",
        first.flagged
    );

    // Verify target state and parent linkage.
    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let types = segments::list_types(&mut tx, None).await.unwrap();
    assert_eq!(types.len(), 2);
    assert_eq!(types[0].code, "property");
    assert_eq!(types[1].code, "job");

    let parent_uuid = import::lookup_id(&mut tx, first.company_id, "books_segments", parent_id)
        .await
        .unwrap()
        .unwrap();
    let child_uuid = import::lookup_id(&mut tx, first.company_id, "books_segments", child_id)
        .await
        .unwrap()
        .unwrap();
    let closed_uuid = import::lookup_id(&mut tx, first.company_id, "books_segments", closed_job_id)
        .await
        .unwrap()
        .unwrap();

    let child_row = segments::get_segment_by_id(&mut tx, child_uuid).await.unwrap().unwrap();
    assert_eq!(child_row.parent_id, Some(parent_uuid));
    assert_eq!(child_row.status, SegmentStatus::Open);

    let closed_row = segments::get_segment_by_id(&mut tx, closed_uuid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed_row.status, SegmentStatus::Closed);
    assert!(!closed_row.active);
    assert!(!closed_row.accepts_postings());

    let reqs = segments::list_requirements(&mut tx, None, None).await.unwrap();
    assert_eq!(reqs.len(), 1);
    tx.rollback().await.unwrap();

    // Second run with no changes is completely idempotent.
    let second = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();
    assert_eq!(second.table("books_segment_types").unwrap().imported, 0);
    assert_eq!(second.table("books_segment_types").unwrap().updated, 0);
    assert_eq!(second.table("books_segment_types").unwrap().skipped, 2);
    assert_eq!(second.table("books_segments").unwrap().imported, 0);
    assert_eq!(second.table("books_segments").unwrap().updated, 0);
    assert_eq!(second.table("books_segments").unwrap().skipped, 3);
    assert_eq!(second.table("books_account_segment_requirements").unwrap().imported, 0);
    assert_eq!(second.table("books_account_segment_requirements").unwrap().skipped, 1);

    // Mutate Rails data and rerun: updates in place keeping the same UUIDs.
    sqlx::query("UPDATE rails.books_segment_types SET name = 'Properties' WHERE id = $1")
        .bind(type_prop)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.books_segments SET status = 2, parent_id = NULL WHERE id = $1")
        .bind(child_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();
    assert_eq!(third.table("books_segment_types").unwrap().updated, 1);
    assert_eq!(third.table("books_segments").unwrap().updated, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let updated_child = segments::get_segment_by_id(&mut tx, child_uuid).await.unwrap().unwrap();
    assert_eq!(updated_child.status, SegmentStatus::Complete);
    assert_eq!(updated_child.parent_id, None);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn flags_bad_segment_rows_without_aborting_import() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    insert_team(&db.pool, team_id, "Messy Segments Co").await;

    // 5 valid types + 1 invalid code + 1 exceeding the 5-type cap.
    let mut valid_types = Vec::new();
    for i in 0..5 {
        let tid = next_rails_id();
        insert_type(
            &db.pool,
            tid,
            team_id,
            &format!("Type {i}"),
            &format!("type_{i}"),
            i,
            true,
        )
        .await;
        valid_types.push(tid);
    }
    let bad_code_type = next_rails_id();
    insert_type(&db.pool, bad_code_type, team_id, "Bad Code", "123Bad", 5, true).await;
    let sixth_type = next_rails_id();
    insert_type(&db.pool, sixth_type, team_id, "Sixth", "sixth", 6, true).await;

    // Segments:
    // - one valid root on type 0
    // - one on type 1 whose parent is on type 0 (cross-type parent -> cleared & flagged)
    // - two forming a parent cycle on type 0 (both imported with parent cleared & flagged)
    // - one with unknown status 99 (skipped & flagged)
    // - one referencing the skipped 6th type (skipped & flagged)
    let root_t0 = next_rails_id();
    let cross_parent_t1 = next_rails_id();
    let cyc_a = next_rails_id();
    let cyc_b = next_rails_id();
    let bad_status = next_rails_id();
    let orphan_seg = next_rails_id();

    insert_segment(&db.pool, root_t0, valid_types[0], None, "Root 0", "r0", true, 0).await;
    insert_segment(
        &db.pool,
        cross_parent_t1,
        valid_types[1],
        Some(root_t0),
        "Cross Parent",
        "cp",
        true,
        1,
    )
    .await;
    insert_segment(&db.pool, cyc_a, valid_types[0], Some(cyc_b), "Cycle A", "ca", true, 0).await;
    insert_segment(&db.pool, cyc_b, valid_types[0], Some(cyc_a), "Cycle B", "cb", true, 0).await;
    insert_segment(&db.pool, bad_status, valid_types[0], None, "Bad Status", "bs", true, 99).await;
    insert_segment(&db.pool, orphan_seg, sixth_type, None, "Orphan", "orph", true, 0).await;

    // Requirement referencing an unimported account.
    let missing_acct_req = next_rails_id();
    insert_req(&db.pool, missing_acct_req, next_rails_id(), valid_types[0]).await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();

    assert_eq!(report.table("books_segment_types").unwrap().imported, 5);
    assert_eq!(report.table("books_segment_types").unwrap().skipped, 2);
    assert_eq!(report.table("books_segments").unwrap().imported, 4);
    assert_eq!(report.table("books_segments").unwrap().skipped, 2);
    assert_eq!(report.table("books_account_segment_requirements").unwrap().skipped, 1);

    let flag_codes: Vec<&str> = report.flagged.iter().map(|f| f.code.as_str()).collect();
    for expected in [
        "invalid_code",
        "max_segment_types_exceeded",
        "parent_wrong_segment_type",
        "parent_cycle",
        "unknown_status",
        "missing_segment_type",
        "missing_account",
    ] {
        assert!(
            flag_codes.contains(&expected),
            "missing flag {expected} in {flag_codes:?}"
        );
    }
}
