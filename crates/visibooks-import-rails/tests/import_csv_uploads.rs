//! Integration tests for importing Rails `books_csv_uploads` and the
//! `csv_upload_id` link on `books_journal_entries` via `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::csv_import::{self, CsvUploadStatus, GroupingMode};
use visibooks_domain::ledger::{EntrySource, EntryStatus};
use visibooks_import_rails::importers::csv_uploads::RAILS_TABLE_CSV_UPLOADS;
use visibooks_import_rails::importers::journal_entries::{
    RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::{
    BlobCopier, BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportOptions, LocalBlobTarget,
    VerifiedBlobCopier, default_importers, default_importers_with_copier, run_import_on_pools,
};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::{Store, csv_uploads, import, journal, periods};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(8000);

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
            let name = format!("vbimpcsv_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_csv_uploads (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            created_by_user_id bigint,
            csv_blob_key varchar NOT NULL,
            filename varchar NOT NULL,
            sha256 varchar NOT NULL,
            status integer NOT NULL DEFAULT 0,
            column_mapping jsonb,
            row_count integer,
            entry_count integer,
            imported_count integer DEFAULT 0,
            skipped_count integer DEFAULT 0,
            archived_at timestamp,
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
            csv_upload_id bigint,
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
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

async fn seed_team_and_user(pool: &PgPool) -> (i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Company {team_id}"))
    .bind(format!("co-{team_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Alice', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("u-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    (team_id, user_id)
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

async fn bootstrap_company_with_period_and_accounts(db: &TestDb, team_id: i64) -> (Uuid, i64, i64, i64) {
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = first.company_id;

    let rails_period_id = next_id();
    let rails_cash_id = next_id();
    let rails_rev_id = next_id();

    let mut tx = db.store.begin(company_id).await.unwrap();
    let period = periods::create(
        &mut tx,
        company_id,
        "January 2026",
        d(2026, 1, 1),
        d(2026, 1, 31),
        fixed_now(),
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
        fixed_now(),
    )
    .await
    .unwrap();
    let rev = accounts::create(
        &mut tx,
        company_id,
        NewAccount {
            number: "4000",
            name: "Revenue",
            account_type: AccountType::Revenue,
            sub_type: None,
            normal_balance: NormalBalance::Credit,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_company_id: None,
            faces_owner: false,
        },
        fixed_now(),
    )
    .await
    .unwrap();

    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_PERIODS,
        rails_period_id,
        period.id,
        fixed_now(),
    )
    .await
    .unwrap();
    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_ACCOUNTS,
        rails_cash_id,
        cash.id,
        fixed_now(),
    )
    .await
    .unwrap();
    import::record_id(
        &mut tx,
        company_id,
        RAILS_TABLE_ACCOUNTS,
        rails_rev_id,
        rev.id,
        fixed_now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    (company_id, rails_period_id, rails_cash_id, rails_rev_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_upload(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    user_id: Option<i64>,
    filename: &str,
    sha256: &str,
    status: i32,
    column_mapping: Option<serde_json::Value>,
    row_count: Option<i32>,
    entry_count: Option<i32>,
    imported_count: Option<i32>,
    skipped_count: Option<i32>,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_csv_uploads (
             id, owner_type, owner_id, created_by_user_id, csv_blob_key,
             filename, sha256, status, column_mapping,
             row_count, entry_count, imported_count, skipped_count, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(format!("books/csv_uploads/team/{team_id}/{sha256}.csv"))
    .bind(filename)
    .bind(sha256)
    .bind(status)
    .bind(column_mapping)
    .bind(row_count)
    .bind(entry_count)
    .bind(imported_count)
    .bind(skipped_count)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn imports_csv_uploads_and_links_journal_entries_idempotently() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev) = bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let up_pending = next_id();
    let up_imported = next_id();
    let up_cancelled = next_id();

    insert_rails_upload(
        &db.pool,
        up_pending,
        team_id,
        Some(user_id),
        "pending.csv",
        &format!("sha-pending-{up_pending}"),
        0,
        Some(json!({ "date": 0, "account": 1, "debit": 2, "credit": 3 })),
        Some(4),
        Some(2),
        Some(0),
        Some(0),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        up_imported,
        team_id,
        Some(user_id),
        "imported.csv",
        &format!("sha-imported-{up_imported}"),
        1,
        Some(json!({ "entry_id": 0, "date": 1, "account": 2, "debit": 3, "credit": 4 })),
        Some(6),
        Some(2),
        Some(2),
        Some(1),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        up_cancelled,
        team_id,
        Some(user_id),
        "cancelled.csv",
        &format!("sha-cancelled-{up_cancelled}"),
        2,
        None,
        Some(2),
        Some(0),
        Some(0),
        Some(0),
    )
    .await;

    // Two journal entries linked to `up_imported` (one draft, one posted).
    let ts = fixed_now().naive_utc();
    let je_draft = next_id();
    let je_posted = next_id();
    for (je_id, status, posted_at, amt) in [(je_draft, 0, None, 10_000i64), (je_posted, 1, Some(ts), 25_000i64)] {
        sqlx::query(
            "INSERT INTO rails.books_journal_entries (
                 id, owner_type, owner_id, period_id, entry_date, memo,
                 status, entry_type, source, kind, csv_upload_id, created_by_user_id,
                 posted_at, edit_revision, created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, '2026-01-12', 'Imported from CSV', $4, 0, 1, 'normal', $5, $6, $7, 0, $8, $8)",
        )
        .bind(je_id)
        .bind(team_id)
        .bind(r_period)
        .bind(status)
        .bind(up_imported)
        .bind(user_id)
        .bind(posted_at)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO rails.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, 0, 1, $5, $5), ($6, $2, $7, 0, $4, 2, $5, $5)",
        )
        .bind(next_id())
        .bind(je_id)
        .bind(r_cash)
        .bind(amt)
        .bind(ts)
        .bind(next_id())
        .bind(r_rev)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Dry-run commits nothing.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert_eq!(dry.table(RAILS_TABLE_CSV_UPLOADS).unwrap().imported, 3);
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        assert!(csv_uploads::list(&mut tx, None).await.unwrap().is_empty());
    }

    // Real import commits uploads and links entries cleanly.
    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let csv_table = report.table(RAILS_TABLE_CSV_UPLOADS).unwrap();
    assert_eq!(csv_table.imported, 3);
    assert_eq!(csv_table.skipped, 0);
    assert_eq!(report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap().imported, 2);
    assert!(report.flagged.is_empty(), "unexpected flags: {:?}", report.flagged);

    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let up_pending_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_pending)
            .await
            .unwrap()
            .unwrap();
        let up_imported_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_imported)
            .await
            .unwrap()
            .unwrap();
        let up_cancelled_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_cancelled)
            .await
            .unwrap()
            .unwrap();

        let p = csv_uploads::get(&mut tx, up_pending_id).await.unwrap().unwrap();
        assert_eq!(p.status, CsvUploadStatus::Pending);
        assert_eq!(p.grouping_mode, GroupingMode::SequentialBalance);
        assert_eq!(p.row_count, 4);

        let imp = csv_uploads::get(&mut tx, up_imported_id).await.unwrap().unwrap();
        assert_eq!(imp.status, CsvUploadStatus::Imported);
        assert_eq!(imp.grouping_mode, GroupingMode::EntryId);
        assert_eq!(imp.imported_count, 2);
        assert_eq!(imp.skipped_count, 1);

        let canc = csv_uploads::get(&mut tx, up_cancelled_id).await.unwrap().unwrap();
        assert_eq!(canc.status, CsvUploadStatus::Cancelled);

        let linked = journal::list_by_csv_upload(&mut tx, up_imported_id).await.unwrap();
        assert_eq!(linked.len(), 2);
        assert!(linked.iter().all(|i| i.entry.csv_upload_id == Some(up_imported_id)));
        assert!(linked.iter().all(|i| i.entry.source == EntrySource::Import));
        assert!(linked.iter().any(|i| i.entry.status == EntryStatus::Draft));
        assert!(linked.iter().any(|i| i.entry.status == EntryStatus::Posted));
    }

    // Re-running is idempotent.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun_csv = rerun.table(RAILS_TABLE_CSV_UPLOADS).unwrap();
    assert_eq!(rerun_csv.imported, 0);
    assert_eq!(rerun_csv.updated, 0);
    assert_eq!(rerun_csv.skipped, 3);

    // Updating a Rails upload status from previewed -> imported updates cleanly on rerun.
    sqlx::query("UPDATE rails.books_csv_uploads SET status = 1, imported_count = 2 WHERE id = $1")
        .bind(up_pending)
        .execute(&db.pool)
        .await
        .unwrap();
    let rerun2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    assert_eq!(rerun2.table(RAILS_TABLE_CSV_UPLOADS).unwrap().updated, 1);
    assert_eq!(rerun2.table(RAILS_TABLE_CSV_UPLOADS).unwrap().skipped, 2);
}

#[tokio::test]
async fn flags_bad_csv_upload_rows_and_missing_links_without_aborting() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev) = bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let good_missing_creator = next_id();
    let bad_status = next_id();
    let bad_blank_sha = next_id();

    insert_rails_upload(
        &db.pool,
        good_missing_creator,
        team_id,
        Some(999_999),
        "orphan-user.csv",
        &format!("sha-orphan-{good_missing_creator}"),
        1,
        None,
        Some(2),
        Some(1),
        Some(1),
        Some(0),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        bad_status,
        team_id,
        Some(user_id),
        "bad-status.csv",
        &format!("sha-bad-{bad_status}"),
        99,
        None,
        Some(1),
        Some(0),
        Some(0),
        Some(0),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        bad_blank_sha,
        team_id,
        Some(user_id),
        "blank-sha.csv",
        "   ",
        0,
        None,
        Some(1),
        Some(0),
        Some(0),
        Some(0),
    )
    .await;

    // Journal entry pointing to the skipped `bad_status` upload -> imported with csv_upload_id = NULL + flagged.
    let ts = fixed_now().naive_utc();
    let je_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, csv_upload_id, created_by_user_id,
             edit_revision, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, '2026-01-12', 'Dangling link', 0, 0, 1, 'normal', $4, $5, 0, $6, $6)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(r_period)
    .bind(bad_status)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
             position, created_at, updated_at
         ) VALUES ($1, $2, $3, 500, 0, 1, $4, $4), ($5, $2, $6, 0, 500, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(je_id)
    .bind(r_cash)
    .bind(ts)
    .bind(next_id())
    .bind(r_rev)
    .execute(&db.pool)
    .await
    .unwrap();

    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();

    let csv_table = report.table(RAILS_TABLE_CSV_UPLOADS).unwrap();
    assert_eq!(csv_table.imported, 1);
    assert_eq!(csv_table.skipped, 2);
    assert_eq!(report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap().imported, 1);

    let flag_codes: Vec<&str> = report.flagged.iter().map(|f| f.code.as_str()).collect();
    assert!(flag_codes.contains(&"missing_creator"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"unknown_status"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"invalid_upload"), "{flag_codes:?}");
    assert!(flag_codes.contains(&"missing_csv_upload"), "{flag_codes:?}");

    let mut tx = db.store.begin(company_id).await.unwrap();
    let je_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, je_id)
        .await
        .unwrap()
        .unwrap();
    let row = journal::get(&mut tx, je_uuid).await.unwrap().unwrap();
    assert_eq!(row.csv_upload_id, None);
}

#[derive(Default)]
struct InMemorySource {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    reads: Mutex<Vec<String>>,
}

impl InMemorySource {
    fn insert(&self, key: &str, bytes: &[u8]) {
        self.objects.lock().unwrap().insert(key.to_owned(), bytes.to_vec());
    }

    fn read_count(&self, key: &str) -> usize {
        self.reads.lock().unwrap().iter().filter(|k| k.as_str() == key).count()
    }
}

impl BlobSource for InMemorySource {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reads.lock().unwrap().push(key.clone());
            Ok(self.objects.lock().unwrap().get(&key).cloned())
        })
    }
}

#[tokio::test]
async fn copies_csv_upload_files_verifies_sha256_flags_missing_or_corrupt_and_backfills_on_rerun() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id) = seed_team_and_user(&db.pool).await;
    let (company_id, r_period, r_cash, r_rev) = bootstrap_company_with_period_and_accounts(&db, team_id).await;

    let hot_csv = b"entry_id,date,account,debit,credit\n1,2026-01-10,1000,100.00,\n1,2026-01-10,4000,,100.00\n";
    let hot_sha = hex::encode(Sha256::digest(hot_csv));

    let archived_csv = b"date,account,debit,credit\n2026-01-11,1000,50.00,\n2026-01-11,4000,,50.00\n";
    let archived_sha = hex::encode(Sha256::digest(archived_csv));

    let missing_sha = "a".repeat(64);
    let corrupt_sha = "b".repeat(64);

    let up_hot = next_id();
    let up_archived = next_id();
    let up_missing = next_id();
    let up_corrupt = next_id();

    let key_hot = format!("books/csv_uploads/team/{team_id}/{hot_sha}.csv");
    let key_archived = format!("books/csv_uploads/team/{team_id}/{archived_sha}.csv");
    let key_corrupt = format!("books/csv_uploads/team/{team_id}/{corrupt_sha}.csv");

    insert_rails_upload(
        &db.pool,
        up_hot,
        team_id,
        Some(user_id),
        "hot.csv",
        &hot_sha,
        0,
        Some(json!({ "entry_id": 0, "date": 1 })),
        Some(2),
        Some(1),
        Some(0),
        Some(0),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        up_archived,
        team_id,
        Some(user_id),
        "archived.csv",
        &archived_sha,
        1,
        Some(json!({ "date": 0 })),
        Some(2),
        Some(1),
        Some(1),
        Some(0),
    )
    .await;
    sqlx::query("UPDATE rails.books_csv_uploads SET archived_at = $2 WHERE id = $1")
        .bind(up_archived)
        .bind(fixed_now().naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();

    insert_rails_upload(
        &db.pool,
        up_missing,
        team_id,
        Some(user_id),
        "missing.csv",
        &missing_sha,
        1,
        None,
        Some(2),
        Some(1),
        Some(1),
        Some(0),
    )
    .await;
    insert_rails_upload(
        &db.pool,
        up_corrupt,
        team_id,
        Some(user_id),
        "corrupt.csv",
        &corrupt_sha,
        1,
        None,
        Some(2),
        Some(1),
        Some(1),
        Some(0),
    )
    .await;

    // Link a journal entry to `up_missing` to prove provenance survives when the source CSV file is gone.
    let ts = fixed_now().naive_utc();
    let je_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo,
             status, entry_type, source, kind, csv_upload_id, created_by_user_id,
             posted_at, edit_revision, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, '2026-01-12', 'Linked to missing CSV', 1, 0, 1, 'normal', $4, $5, $6, 0, $6, $6)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(r_period)
    .bind(up_missing)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.books_journal_lines (
             id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
             position, created_at, updated_at
         ) VALUES ($1, $2, $3, 1000, 0, 1, $4, $4), ($5, $2, $6, 0, 1000, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(je_id)
    .bind(r_cash)
    .bind(ts)
    .bind(next_id())
    .bind(r_rev)
    .execute(&db.pool)
    .await
    .unwrap();

    let primary = Arc::new(InMemorySource::default());
    let archive = Arc::new(InMemorySource::default());
    primary.insert(&key_hot, hot_csv);
    primary.insert(&key_corrupt, b"corrupted csv bytes");
    archive.insert(&key_archived, archived_csv);

    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier: Arc<dyn BlobCopier> =
        Arc::new(VerifiedBlobCopier::new(primary.clone(), target).with_archive(archive.clone()));

    // 1. Dry-run never writes blobs to target_dir.
    let dry = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, true),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    assert_eq!(dry.table(RAILS_TABLE_CSV_UPLOADS).unwrap().imported, 4);
    assert_eq!(std::fs::read_dir(target_dir.path()).unwrap().count(), 0);

    // 2. Live import copies valid hot + archived CSVs, flags missing + corrupt, and keeps all 4 metadata rows.
    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, false),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    assert_eq!(report.table(RAILS_TABLE_CSV_UPLOADS).unwrap().imported, 4);
    assert_eq!(report.table(RAILS_TABLE_JOURNAL_ENTRIES).unwrap().imported, 1);

    let csv_flags: HashMap<i64, (&str, &str)> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_CSV_UPLOADS)
        .map(|f| (f.rails_id, (f.code.as_str(), f.reason.as_str())))
        .collect();
    assert_eq!(csv_flags.len(), 2, "unexpected flags: {csv_flags:?}");
    assert_eq!(csv_flags[&up_missing].0, "blob_copy_failed");
    assert!(csv_flags[&up_missing].1.contains("not found"));
    assert_eq!(csv_flags[&up_corrupt].0, "blob_copy_failed");
    assert!(csv_flags[&up_corrupt].1.contains("checksum mismatch"));

    let (hot_uuid, archived_uuid, missing_uuid, corrupt_uuid) = {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let hot_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_hot)
            .await
            .unwrap()
            .unwrap();
        let archived_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_archived)
            .await
            .unwrap()
            .unwrap();
        let missing_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_missing)
            .await
            .unwrap()
            .unwrap();
        let corrupt_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_CSV_UPLOADS, up_corrupt)
            .await
            .unwrap()
            .unwrap();

        let hot_row = csv_uploads::get_for_update_with_data(&mut tx, hot_uuid)
            .await
            .unwrap()
            .unwrap();
        let expected_hot_key = csv_import::blob_key(company_id, hot_uuid);
        assert_eq!(hot_row.upload.blob_key.as_deref(), Some(expected_hot_key.as_str()));
        assert_eq!(hot_row.upload.byte_size, hot_csv.len() as i64);
        assert!(hot_row.raw_csv.is_none());
        assert_eq!(
            std::fs::read(target_dir.path().join(&expected_hot_key)).unwrap(),
            hot_csv
        );

        let arch_row = csv_uploads::get_for_update_with_data(&mut tx, archived_uuid)
            .await
            .unwrap()
            .unwrap();
        let expected_arch_key = csv_import::blob_key(company_id, archived_uuid);
        assert_eq!(arch_row.upload.blob_key.as_deref(), Some(expected_arch_key.as_str()));
        assert_eq!(arch_row.upload.byte_size, archived_csv.len() as i64);
        assert!(arch_row.raw_csv.is_none());
        assert_eq!(
            std::fs::read(target_dir.path().join(&expected_arch_key)).unwrap(),
            archived_csv
        );

        let missing_row = csv_uploads::get(&mut tx, missing_uuid).await.unwrap().unwrap();
        assert_eq!(missing_row.blob_key, None);
        assert_eq!(missing_row.byte_size, 0);

        let corrupt_row = csv_uploads::get(&mut tx, corrupt_uuid).await.unwrap().unwrap();
        assert_eq!(corrupt_row.blob_key, None);
        assert_eq!(corrupt_row.byte_size, 0);

        // Journal entry kept its csv_upload_id provenance despite missing source blob.
        let je_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_JOURNAL_ENTRIES, je_id)
            .await
            .unwrap()
            .unwrap();
        let je = journal::get(&mut tx, je_uuid).await.unwrap().unwrap();
        assert_eq!(je.csv_upload_id, Some(missing_uuid));

        (hot_uuid, archived_uuid, missing_uuid, corrupt_uuid)
    };

    // 3. Re-running does not re-read already-copied blobs; once a previously missing object appears,
    //    re-running backfills its blob_key and byte_size cleanly.
    assert_eq!(primary.read_count(&key_hot), 1);
    assert_eq!(archive.read_count(&key_archived), 1);

    let restored_csv = b"date,account,debit,credit\n2026-01-12,1000,10.00,\n2026-01-12,4000,,10.00\n";
    let restored_sha = hex::encode(Sha256::digest(restored_csv));
    let restored_key = format!("books/csv_uploads/team/{team_id}/{restored_sha}.csv");
    sqlx::query("UPDATE rails.books_csv_uploads SET sha256 = $2, csv_blob_key = $3 WHERE id = $1")
        .bind(up_missing)
        .bind(&restored_sha)
        .bind(&restored_key)
        .execute(&db.pool)
        .await
        .unwrap();
    primary.insert(&restored_key, restored_csv);

    let rerun = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, false),
        default_importers_with_copier(Some(copier)),
    )
    .await
    .unwrap();
    assert_eq!(rerun.table(RAILS_TABLE_CSV_UPLOADS).unwrap().updated, 1);
    assert_eq!(rerun.table(RAILS_TABLE_CSV_UPLOADS).unwrap().skipped, 3);
    // Hot & archived uploads were NOT re-fetched.
    assert_eq!(primary.read_count(&key_hot), 1);
    assert_eq!(archive.read_count(&key_archived), 1);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let backfilled = csv_uploads::get(&mut tx, missing_uuid).await.unwrap().unwrap();
    let expected_missing_key = csv_import::blob_key(company_id, missing_uuid);
    assert_eq!(backfilled.blob_key.as_deref(), Some(expected_missing_key.as_str()));
    assert_eq!(backfilled.byte_size, restored_csv.len() as i64);
    assert_eq!(
        std::fs::read(target_dir.path().join(&expected_missing_key)).unwrap(),
        restored_csv
    );
    // Sanity check earlier ids unchanged.
    assert!(
        csv_uploads::get(&mut tx, hot_uuid)
            .await
            .unwrap()
            .unwrap()
            .blob_key
            .is_some()
    );
    assert!(
        csv_uploads::get(&mut tx, archived_uuid)
            .await
            .unwrap()
            .unwrap()
            .blob_key
            .is_some()
    );
    assert!(
        csv_uploads::get(&mut tx, corrupt_uuid)
            .await
            .unwrap()
            .unwrap()
            .blob_key
            .is_none()
    );
}
