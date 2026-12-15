//! Integration tests for importing Rails `books_segment_types`,
//! `books_segments`, `books_account_segment_requirements`, and
//! `books_line_segments`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::{PgPool, Row};
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::segment::SegmentStatus;
use visibooks_import_rails::{
    BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, TableImporter, TableOutcome, default_importers,
    run_import_on_pools,
};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::periods;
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
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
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
        "CREATE TABLE IF NOT EXISTS rails.books_line_segments (
            id bigint PRIMARY KEY,
            journal_line_id bigint NOT NULL,
            segment_type_id bigint NOT NULL,
            segment_id bigint NOT NULL,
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

/// Minimal test importer for `books_periods` so journal entry & line segment
/// tests can resolve imported period UUIDs via `import_id_map`.
struct TestPeriodsImporter;

impl TableImporter for TestPeriodsImporter {
    fn table_name(&self) -> &'static str {
        "books_periods"
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new("books_periods");
            let rows = sqlx::query(
                "SELECT id, name, start_date, end_date, created_at::timestamptz AS created_at
                 FROM books_periods
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if cx.lookup_id("books_periods", rails_id).await?.is_some() {
                    outcome.record_skipped();
                    continue;
                }
                let name: String = row.get("name");
                let start_date: NaiveDate = row.get("start_date");
                let end_date: NaiveDate = row.get("end_date");
                let created_at: DateTime<Utc> = row.get("created_at");
                let p = periods::create(
                    &mut cx.target_tx,
                    cx.company_id,
                    &name,
                    start_date,
                    end_date,
                    created_at,
                )
                .await
                .unwrap();
                cx.record_id("books_periods", rails_id, p.id).await?;
                outcome.record_imported();
            }
            Ok(outcome)
        })
    }
}

fn importers_with_test_accounts() -> Vec<Box<dyn TableImporter>> {
    let mut list: Vec<Box<dyn TableImporter>> = vec![Box::new(TestAccountsImporter), Box::new(TestPeriodsImporter)];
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

async fn insert_period(pool: &PgPool, id: i64, team_id: i64, name: &str, start: NaiveDate, end: NaiveDate) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, $5, $6, $6)",
    )
    .bind(id)
    .bind(team_id)
    .bind(name)
    .bind(start)
    .bind(end)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_entry(pool: &PgPool, id: i64, team_id: i64, period_id: i64, entry_date: NaiveDate, status: i32) {
    let ts = fixed_now().naive_utc();
    let posted_at = (status != 0).then_some(ts);
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Imported entry', $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(team_id)
    .bind(period_id)
    .bind(entry_date)
    .bind(status)
    .bind(posted_at)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_line(pool: &PgPool, id: i64, entry_id: i64, account_id: i64, debit: i64, credit: i64, position: i32) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(entry_id)
    .bind(account_id)
    .bind(debit)
    .bind(credit)
    .bind(position)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_line_segment(pool: &PgPool, id: i64, line_id: i64, segment_type_id: i64, segment_id: i64) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_line_segments (id, journal_line_id, segment_type_id, segment_id, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(line_id)
    .bind(segment_type_id)
    .bind(segment_id)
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
    let cash_id = next_rails_id();
    insert_account(&db.pool, acct_id, team_id, "5100", "Repairs").await;
    insert_account(&db.pool, cash_id, team_id, "1000", "Cash").await;

    let period_id = next_rails_id();
    insert_period(
        &db.pool,
        period_id,
        team_id,
        "January 2026",
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        NaiveDate::from_ymd_opt(2026, 1, 31).unwrap(),
    )
    .await;

    // Posted journal entry with two lines.
    let je_id = next_rails_id();
    let line_debit_id = next_rails_id();
    let line_credit_id = next_rails_id();
    insert_entry(
        &db.pool,
        je_id,
        team_id,
        period_id,
        NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        1,
    )
    .await;
    insert_line(&db.pool, line_debit_id, je_id, acct_id, 50_000, 0, 1).await;
    insert_line(&db.pool, line_credit_id, je_id, cash_id, 0, 50_000, 2).await;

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

    // Two line segments on the posted debit line (Property + Job).
    let ls_prop_id = next_rails_id();
    let ls_job_id = next_rails_id();
    insert_line_segment(&db.pool, ls_prop_id, line_debit_id, type_prop, child_id).await;
    insert_line_segment(&db.pool, ls_job_id, line_debit_id, type_job, closed_job_id).await;

    let first = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();

    assert_eq!(first.table("books_segment_types").unwrap().imported, 2);
    assert_eq!(first.table("books_segments").unwrap().imported, 3);
    assert_eq!(first.table("books_account_segment_requirements").unwrap().imported, 1);
    assert_eq!(first.table("books_line_segments").unwrap().imported, 2);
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
    let line_debit_uuid = import::lookup_id(&mut tx, first.company_id, "books_journal_lines", line_debit_id)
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

    let line_segs = segments::list_line_segments_for_lines(&mut tx, &[line_debit_uuid])
        .await
        .unwrap();
    let attached = line_segs.get(&line_debit_uuid).unwrap();
    assert_eq!(attached.len(), 2);
    assert_eq!(attached[0].segment_id, child_uuid);
    assert_eq!(attached[1].segment_id, closed_uuid);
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
    assert_eq!(second.table("books_line_segments").unwrap().imported, 0);
    assert_eq!(second.table("books_line_segments").unwrap().updated, 0);
    assert_eq!(second.table("books_line_segments").unwrap().skipped, 2);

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
    sqlx::query("UPDATE rails.books_line_segments SET segment_id = $2 WHERE id = $1")
        .bind(ls_prop_id)
        .bind(parent_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();
    assert_eq!(third.table("books_segment_types").unwrap().updated, 1);
    assert_eq!(third.table("books_segments").unwrap().updated, 1);
    assert_eq!(third.table("books_line_segments").unwrap().updated, 1);
    assert_eq!(third.table("books_line_segments").unwrap().skipped, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let updated_child = segments::get_segment_by_id(&mut tx, child_uuid).await.unwrap().unwrap();
    assert_eq!(updated_child.status, SegmentStatus::Complete);
    assert_eq!(updated_child.parent_id, None);
    let line_segs_after = segments::list_line_segments_for_lines(&mut tx, &[line_debit_uuid])
        .await
        .unwrap();
    assert_eq!(line_segs_after[&line_debit_uuid][0].segment_id, parent_uuid);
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

    // One valid posted entry + one unbalanced posted entry (which will be skipped,
    // making its line unimported for the missing_journal_line test).
    let acct_a = next_rails_id();
    let acct_b = next_rails_id();
    insert_account(&db.pool, acct_a, team_id, "1000", "Cash").await;
    insert_account(&db.pool, acct_b, team_id, "5000", "Expense").await;
    let period_id = next_rails_id();
    insert_period(
        &db.pool,
        period_id,
        team_id,
        "Feb 2026",
        NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
        NaiveDate::from_ymd_opt(2026, 2, 28).unwrap(),
    )
    .await;

    let good_je = next_rails_id();
    let good_l1 = next_rails_id();
    let good_l2 = next_rails_id();
    insert_entry(
        &db.pool,
        good_je,
        team_id,
        period_id,
        NaiveDate::from_ymd_opt(2026, 2, 5).unwrap(),
        1,
    )
    .await;
    insert_line(&db.pool, good_l1, good_je, acct_b, 1000, 0, 1).await;
    insert_line(&db.pool, good_l2, good_je, acct_a, 0, 1000, 2).await;

    let bad_je = next_rails_id();
    let skipped_line = next_rails_id();
    insert_entry(
        &db.pool,
        bad_je,
        team_id,
        period_id,
        NaiveDate::from_ymd_opt(2026, 2, 6).unwrap(),
        1,
    )
    .await;
    insert_line(&db.pool, skipped_line, bad_je, acct_b, 500, 0, 1).await;

    // Line segments:
    // - 1 valid row on good_l1 (type 0 -> root_t0)
    // - 1 duplicate (good_l1, type 0 -> cyc_a) -> duplicate_line_segment_type
    // - 1 wrong type (good_l2, type 1 -> root_t0 which belongs to type 0) -> segment_wrong_type
    // - 1 referencing skipped segment (good_l2, type 0 -> bad_status) -> missing_segment
    // - 1 referencing skipped segment type (good_l2, sixth_type -> orphan_seg) -> missing_segment_type
    // - 1 referencing unimported journal line (skipped_line, type 0 -> root_t0) -> missing_journal_line
    insert_line_segment(&db.pool, next_rails_id(), good_l1, valid_types[0], root_t0).await;
    insert_line_segment(&db.pool, next_rails_id(), good_l1, valid_types[0], cyc_a).await;
    insert_line_segment(&db.pool, next_rails_id(), good_l2, valid_types[1], root_t0).await;
    insert_line_segment(&db.pool, next_rails_id(), good_l2, valid_types[0], bad_status).await;
    insert_line_segment(&db.pool, next_rails_id(), good_l2, sixth_type, orphan_seg).await;
    insert_line_segment(&db.pool, next_rails_id(), skipped_line, valid_types[0], root_t0).await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db, team_id), importers_with_test_accounts())
        .await
        .unwrap();

    assert_eq!(report.table("books_segment_types").unwrap().imported, 5);
    assert_eq!(report.table("books_segment_types").unwrap().skipped, 2);
    assert_eq!(report.table("books_segments").unwrap().imported, 4);
    assert_eq!(report.table("books_segments").unwrap().skipped, 2);
    assert_eq!(report.table("books_account_segment_requirements").unwrap().skipped, 1);
    assert_eq!(report.table("books_line_segments").unwrap().imported, 1);
    assert_eq!(report.table("books_line_segments").unwrap().skipped, 5);

    let flag_codes: Vec<&str> = report.flagged.iter().map(|f| f.code.as_str()).collect();
    for expected in [
        "invalid_code",
        "max_segment_types_exceeded",
        "parent_wrong_segment_type",
        "parent_cycle",
        "unknown_status",
        "missing_segment_type",
        "missing_account",
        "missing_journal_line",
        "missing_segment",
        "segment_wrong_type",
        "duplicate_line_segment_type",
    ] {
        assert!(
            flag_codes.contains(&expected),
            "missing flag {expected} in {flag_codes:?}"
        );
    }
}
