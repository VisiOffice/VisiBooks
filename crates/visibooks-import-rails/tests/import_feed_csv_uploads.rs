//! Integration tests for importing Rails `books_feed_csv_uploads` (and copying
//! both original CSV files and normalized JSON artifacts) via `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::feed_csv::{self, FeedCsvUploadStatus};
use visibooks_import_rails::importers::feed_csv_uploads::RAILS_TABLE_FEED_CSV_UPLOADS;
use visibooks_import_rails::{
    BlobCopier, BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportOptions, LocalBlobTarget,
    VerifiedBlobCopier, default_importers, default_importers_with_copier, run_import_on_pools,
};
use visibooks_store::{Store, feed_csv_uploads, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(9000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 20, 10, 0, 0).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

struct MemoryBlobSource {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryBlobSource {
    fn new() -> Self {
        Self {
            blobs: Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, key: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        self.blobs.lock().unwrap().insert(key.into(), bytes.into());
    }
}

impl BlobSource for MemoryBlobSource {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        let found = self.blobs.lock().unwrap().get(key).cloned();
        Box::pin(async move { Ok(found) })
    }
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
            let name = format!("vbimpfeedcsv_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_connections (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            provider integer NOT NULL,
            status integer NOT NULL DEFAULT 0,
            external_ref varchar,
            credentials jsonb DEFAULT '{}'::jsonb,
            features jsonb NOT NULL DEFAULT '{\"feed\": true}'::jsonb,
            last_synced_at timestamp,
            last_error text,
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
            balance_error varchar,
            reconnected_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_feed_csv_uploads (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            feed_account_id bigint NOT NULL,
            created_by_user_id bigint,
            csv_blob_key varchar NOT NULL,
            filename varchar NOT NULL,
            sha256 varchar NOT NULL,
            status integer NOT NULL DEFAULT 0,
            column_mapping jsonb,
            row_count integer,
            imported_count integer DEFAULT 0,
            duplicate_count integer DEFAULT 0,
            error_count integer DEFAULT 0,
            min_date date,
            max_date date,
            confirm_digest varchar,
            normalized_sha256 varchar,
            normalized_blob_key varchar,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

async fn seed_team_user_and_feed(pool: &PgPool) -> (i64, i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let acct_id = next_id();
    let conn_id = next_id();
    let feed_id = next_id();
    let now = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Feed Csv Co {team_id}"))
    .bind(format!("feed-csv-co-{team_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Bookkeeper', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("user{user_id}@example.test"))
    .bind(format!("user-{user_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, NULL, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts
            (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '1010', 'Checking', 0, 'cash', 0, true, $3, $3)",
    )
    .bind(acct_id)
    .bind(team_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_connections
            (id, owner_type, owner_id, name, provider, status, features, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'CSV Import', 3, 0, '{\"feed\": true}'::jsonb, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts
            (id, connection_id, account_id, external_account_id, name, kind, currency, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'Checking', 0, 'USD', $5, $5)",
    )
    .bind(feed_id)
    .bind(conn_id)
    .bind(acct_id)
    .bind(format!("csv_{acct_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    (team_id, user_id, feed_id)
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        dry_run,
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_feed_csv_uploads_with_original_and_normalized_blobs_and_backfills() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id, feed_id) = seed_team_user_and_feed(&db.pool).await;
    let now = fixed_now().naive_utc();

    let csv_bytes = b"Date,Description,Amount\n2026-01-10,Coffee,-5.00\n2026-01-11,Deposit,100.00\n";
    let csv_sha = feed_csv::sha256_hex(csv_bytes);
    let norm_bytes = br#"{"rows":[],"fingerprint_tier":"row_hash"}"#;
    let norm_sha = feed_csv::sha256_hex(norm_bytes);
    let confirm_digest = feed_csv::compute_confirm_digest(&[0, 1]);

    let imported_rails_id = next_id();
    let archived_rails_id = next_id();
    let previewed_rails_id = next_id();

    let archived_csv_bytes = b"Date,Description,Amount\n2025-12-01,Old,-9.00\n";
    let archived_csv_sha = feed_csv::sha256_hex(archived_csv_bytes);

    let prev_csv_bytes = b"Date,Description,Amount\n2026-02-01,Pending,-12.00\n";
    let prev_csv_sha = feed_csv::sha256_hex(prev_csv_bytes);

    // 1. Imported upload (hot R2) with both raw CSV and normalized JSON artifact.
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, imported_count, duplicate_count, error_count,
             min_date, max_date, confirm_digest, normalized_sha256, normalized_blob_key, archived_at, created_at, updated_at)
         VALUES
            ($1, 'Team', $2, $3, $4, $5, 'jan.csv', $6,
             1, '{\"date\":0,\"description\":1,\"amount\":2}'::jsonb, 2, 2, 0, 0,
             '2026-01-10', '2026-01-11', $7, $8, $9, NULL, $10, $10)",
    )
    .bind(imported_rails_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(format!("books/feed_csv/team/{team_id}/{csv_sha}.csv"))
    .bind(&csv_sha)
    .bind(&confirm_digest)
    .bind(&norm_sha)
    .bind(format!("books/feed_csv/team/{team_id}/{norm_sha}.json"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Archived imported upload (in cold B2 archive bucket).
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, imported_count, duplicate_count, error_count,
             min_date, max_date, archived_at, created_at, updated_at)
         VALUES
            ($1, 'Team', $2, $3, $4, $5, 'dec.csv', $6,
             1, '{}'::jsonb, 1, 1, 0, 0, '2025-12-01', '2025-12-01', $7, $7, $7)",
    )
    .bind(archived_rails_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(format!("books/feed_csv/team/{team_id}/{archived_csv_sha}.csv"))
    .bind(&archived_csv_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Previewed upload (status = 0).
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES
            ($1, 'Team', $2, $3, $4, $5, 'feb.csv', $6, 0, '{}'::jsonb, 1, $7, $7)",
    )
    .bind(previewed_rails_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(format!("books/feed_csv/team/{team_id}/{prev_csv_sha}.csv"))
    .bind(&prev_csv_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // First run without blob copier imports all 3 metadata rows cleanly.
    let report1 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl1 = report1.table(RAILS_TABLE_FEED_CSV_UPLOADS).unwrap();
    assert_eq!(tbl1.imported, 3);
    assert_eq!(tbl1.skipped, 0);
    assert_eq!(tbl1.flagged, 0);
    assert!(report1.flagged.is_empty(), "unexpected flags: {:?}", report1.flagged);

    let company_id = report1.company_id;
    let (imported_uuid, archived_uuid, previewed_uuid) = {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let a = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FEED_CSV_UPLOADS, imported_rails_id)
            .await
            .unwrap()
            .unwrap();
        let b = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FEED_CSV_UPLOADS, archived_rails_id)
            .await
            .unwrap()
            .unwrap();
        let c = import::lookup_id(&mut tx, company_id, RAILS_TABLE_FEED_CSV_UPLOADS, previewed_rails_id)
            .await
            .unwrap()
            .unwrap();
        tx.commit().await.unwrap();
        (a, b, c)
    };

    // Second run WITH a VerifiedBlobCopier backfills both original CSVs and the normalized artifact!
    let primary_src = Arc::new(MemoryBlobSource::new());
    primary_src.insert(
        format!("books/feed_csv/team/{team_id}/{csv_sha}.csv"),
        csv_bytes.to_vec(),
    );
    primary_src.insert(
        format!("books/feed_csv/team/{team_id}/{norm_sha}.json"),
        norm_bytes.to_vec(),
    );
    primary_src.insert(
        format!("books/feed_csv/team/{team_id}/{prev_csv_sha}.csv"),
        prev_csv_bytes.to_vec(),
    );

    let archive_src = Arc::new(MemoryBlobSource::new());
    archive_src.insert(
        format!("books/feed_csv/team/{team_id}/{archived_csv_sha}.csv"),
        archived_csv_bytes.to_vec(),
    );

    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier: Arc<dyn BlobCopier> = Arc::new(VerifiedBlobCopier::new(primary_src, target).with_archive(archive_src));

    // Dry-run never writes blobs to disk.
    let dry = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, true),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    assert_eq!(dry.table(RAILS_TABLE_FEED_CSV_UPLOADS).unwrap().updated, 0);
    assert_eq!(std::fs::read_dir(target_dir.path()).unwrap().count(), 0);

    let report2 = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, false),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    let tbl2 = report2.table(RAILS_TABLE_FEED_CSV_UPLOADS).unwrap();
    assert_eq!(tbl2.updated, 3);
    assert_eq!(tbl2.flagged, 0);
    assert!(report2.flagged.is_empty(), "unexpected flags: {:?}", report2.flagged);

    // Third run is completely idempotent (`skipped == 3`, `imported == 0`, `updated == 0`).
    let report3 = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, false),
        default_importers_with_copier(Some(copier)),
    )
    .await
    .unwrap();
    let tbl3 = report3.table(RAILS_TABLE_FEED_CSV_UPLOADS).unwrap();
    assert_eq!(tbl3.skipped, 3);
    assert_eq!(tbl3.imported, 0);
    assert_eq!(tbl3.updated, 0);

    // Verify stored rows and copied files on disk!
    let mut tx = db.store.begin(company_id).await.unwrap();
    let row_imp = feed_csv_uploads::get(&mut tx, imported_uuid).await.unwrap().unwrap();
    let row_arch = feed_csv_uploads::get(&mut tx, archived_uuid).await.unwrap().unwrap();
    let row_prev = feed_csv_uploads::get(&mut tx, previewed_uuid).await.unwrap().unwrap();
    tx.commit().await.unwrap();

    assert_eq!(row_imp.status, FeedCsvUploadStatus::Imported);
    assert_eq!(row_imp.imported_count, 2);
    assert_eq!(row_imp.min_date, Some(d(2026, 1, 10)));
    assert_eq!(row_imp.max_date, Some(d(2026, 1, 11)));
    assert_eq!(row_imp.confirm_digest.as_deref(), Some(confirm_digest.as_str()));
    assert_eq!(row_imp.byte_size, csv_bytes.len() as i64);
    assert_eq!(
        row_imp.csv_blob_key.as_deref(),
        Some(feed_csv::raw_blob_key(company_id, &csv_sha).as_str())
    );
    assert_eq!(
        row_imp.normalized_blob_key.as_deref(),
        Some(feed_csv::normalized_blob_key(company_id, &norm_sha).as_str())
    );
    assert_eq!(row_arch.status, FeedCsvUploadStatus::Imported);
    assert!(row_arch.csv_blob_key.is_some());
    assert_eq!(row_prev.status, FeedCsvUploadStatus::Previewed);
    assert!(row_prev.csv_blob_key.is_some());

    // Confirm exact bytes landed in target blob storage.
    let copied_csv = std::fs::read(target_dir.path().join(row_imp.csv_blob_key.unwrap())).unwrap();
    assert_eq!(copied_csv, csv_bytes);
    let copied_norm = std::fs::read(target_dir.path().join(row_imp.normalized_blob_key.unwrap())).unwrap();
    assert_eq!(copied_norm, norm_bytes);
    let copied_arch = std::fs::read(target_dir.path().join(row_arch.csv_blob_key.unwrap())).unwrap();
    assert_eq!(copied_arch, archived_csv_bytes);
}

#[tokio::test]
async fn flags_bad_rows_and_checksum_mismatches_without_aborting_valid_rows() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id, feed_id) = seed_team_user_and_feed(&db.pool).await;
    let now = fixed_now().naive_utc();

    let good_csv = b"Date,Description,Amount\n2026-03-01,Good,-5.00\n";
    let good_sha = feed_csv::sha256_hex(good_csv);
    let bad_blob_sha = feed_csv::sha256_hex(b"expected content");

    let good_id = next_id();
    let unmapped_feed_id = next_id();
    let bad_status_id = next_id();
    let bad_sha_id = next_id();
    let bad_blob_id = next_id();

    // 1. Valid row
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'k/good.csv', 'good.csv', $5, 1, '{}'::jsonb, 1, $6, $6)",
    )
    .bind(good_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(&good_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Unmapped feed_account_id -> skipped + flagged
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, 999999999, $3, 'k/orphan.csv', 'orphan.csv', $4, 1, '{}'::jsonb, 1, $5, $5)",
    )
    .bind(unmapped_feed_id)
    .bind(team_id)
    .bind(user_id)
    .bind(&good_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Unknown status -> skipped + flagged
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'k/s.csv', 's.csv', $5, 99, '{}'::jsonb, 1, $6, $6)",
    )
    .bind(bad_status_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(&good_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Invalid sha256 -> skipped + flagged
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, $4, 'k/sha.csv', 'sha.csv', 'not-a-sha', 1, '{}'::jsonb, 1, $5, $5)",
    )
    .bind(bad_sha_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Valid metadata, but blob checksum mismatch + missing creator -> metadata still imports, both flagged!
    sqlx::query(
        "INSERT INTO rails.books_feed_csv_uploads
            (id, owner_type, owner_id, feed_account_id, created_by_user_id, csv_blob_key, filename, sha256,
             status, column_mapping, row_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 888888888, 'k/corrupt.csv', 'corrupt.csv', $4, 2, '{}'::jsonb, 1, $5, $5)",
    )
    .bind(bad_blob_id)
    .bind(team_id)
    .bind(feed_id)
    .bind(&bad_blob_sha)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let primary_src = Arc::new(MemoryBlobSource::new());
    primary_src.insert("k/good.csv", good_csv.to_vec());
    primary_src.insert("k/corrupt.csv", b"wrong bytes".to_vec());

    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier: Arc<dyn BlobCopier> = Arc::new(VerifiedBlobCopier::new(primary_src, target));

    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_id, false),
        default_importers_with_copier(Some(copier)),
    )
    .await
    .unwrap();

    let tbl = report.table(RAILS_TABLE_FEED_CSV_UPLOADS).unwrap();
    assert_eq!(tbl.imported, 2); // good_id + bad_blob_id (metadata only)
    assert_eq!(tbl.skipped, 3); // unmapped_feed + bad_status + bad_sha

    let flag_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_FEED_CSV_UPLOADS)
        .map(|f| f.code.as_str())
        .collect();
    assert!(flag_codes.contains(&"unmapped_feed_account"));
    assert!(flag_codes.contains(&"unknown_status"));
    assert!(flag_codes.contains(&"invalid_sha256"));
    assert!(flag_codes.contains(&"missing_creator"));
    assert!(flag_codes.contains(&"blob_copy_failed"));

    // Verify good row got its blob while bad_blob row kept metadata with csv_blob_key = None.
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let good_uuid = import::lookup_id(&mut tx, report.company_id, RAILS_TABLE_FEED_CSV_UPLOADS, good_id)
        .await
        .unwrap()
        .unwrap();
    let bad_blob_uuid = import::lookup_id(&mut tx, report.company_id, RAILS_TABLE_FEED_CSV_UPLOADS, bad_blob_id)
        .await
        .unwrap()
        .unwrap();
    let good_row = feed_csv_uploads::get(&mut tx, good_uuid).await.unwrap().unwrap();
    let bad_blob_row = feed_csv_uploads::get(&mut tx, bad_blob_uuid).await.unwrap().unwrap();
    tx.commit().await.unwrap();

    assert!(good_row.csv_blob_key.is_some());
    assert_eq!(bad_blob_row.status, FeedCsvUploadStatus::Cancelled);
    assert!(bad_blob_row.csv_blob_key.is_none());
    assert!(bad_blob_row.created_by.is_none());
}
