//! Integration tests for importing Rails `books_tax_documents` rows and copying
//! blobs via `BlobCopier` / `VerifiedBlobCopier` in `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use visibooks_domain::tax_document::{self, MAX_TAX_DOCUMENT_BYTES, TaxDocumentContentType, TaxDocumentKind};
use visibooks_import_rails::importers::grants::GrantsImporter;
use visibooks_import_rails::importers::people::PeopleImporter;
use visibooks_import_rails::importers::tax_documents::{RAILS_TABLE_BOOKS_TAX_DOCUMENTS, TaxDocumentsImporter};
use visibooks_import_rails::{
    BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, LocalBlobTarget,
    TableImporter, TableOutcome, VerifiedBlobCopier, default_importers, default_importers_with_copier,
    run_import_on_pools,
};
use visibooks_store::{Store, import, tax_documents};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(7000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimptaxdoc_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_tax_documents (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            year integer NOT NULL,
            kind integer NOT NULL DEFAULT 0,
            counterparty varchar,
            description varchar,
            blob_key varchar NOT NULL,
            sha256 varchar NOT NULL,
            filename varchar NOT NULL,
            content_type varchar NOT NULL,
            file_size_bytes bigint NOT NULL,
            uploaded_by_id bigint NOT NULL,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

#[derive(Default)]
struct InMemorySource {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    reads: Mutex<Vec<String>>,
}

impl InMemorySource {
    fn seed(&self, key: &str, bytes: Vec<u8>) {
        self.objects.lock().unwrap().insert(key.to_owned(), bytes);
    }

    fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }
}

impl BlobSource for InMemorySource {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        let key_owned = key.to_owned();
        Box::pin(async move {
            self.reads.lock().unwrap().push(key_owned.clone());
            Ok(self.objects.lock().unwrap().get(&key_owned).cloned())
        })
    }
}

fn opts(url: &str, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: url.to_owned(),
        target_url: url.to_owned(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

async fn seed_team_and_owner(pool: &PgPool, team_id: i64, user_id: i64) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Tax Co {team_id}"))
    .bind(format!("tax-co-{team_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("Owner {user_id}"))
    .bind(format!("owner-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_tax_doc(
    pool: &PgPool,
    id: i64,
    owner_type: &str,
    owner_id: i64,
    year: i32,
    kind: i32,
    counterparty: Option<&str>,
    description: Option<&str>,
    blob_key: &str,
    sha256: &str,
    filename: &str,
    content_type: &str,
    file_size_bytes: i64,
    uploaded_by_id: i64,
    archived_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO rails.books_tax_documents (
             id, owner_type, owner_id, year, kind, counterparty, description,
             blob_key, sha256, filename, content_type, file_size_bytes,
             uploaded_by_id, archived_at, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $15)",
    )
    .bind(id)
    .bind(owner_type)
    .bind(owner_id)
    .bind(year)
    .bind(kind)
    .bind(counterparty)
    .bind(description)
    .bind(blob_key)
    .bind(sha256)
    .bind(filename)
    .bind(content_type)
    .bind(file_size_bytes)
    .bind(uploaded_by_id)
    .bind(archived_at.map(|t| t.naive_utc()))
    .bind(created_at.naive_utc())
    .execute(pool)
    .await
    .unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn imports_tax_documents_with_hot_and_cold_blobs_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let team_id = next_id();
    let other_team_id = next_id();
    let owner_id = next_id();
    seed_team_and_owner(&db.pool, team_id, owner_id).await;

    let hot_source = Arc::new(InMemorySource::default());
    let cold_source = Arc::new(InMemorySource::default());
    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier =
        Arc::new(VerifiedBlobCopier::new(hot_source.clone(), target.clone()).with_archive(cold_source.clone()));

    let pdf_body = b"%PDF-1.7\nform-1099-body".to_vec();
    let csv_body = b"vendor,total\nAcme,5000.00\n".to_vec();
    let jpg_body = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    let png_body = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
    let archived_body = b"%PDF-1.7\narchived-w2-body".to_vec();

    let key_pdf = format!("books/tax-documents/team/{team_id}/2025/{}.pdf", sha256_hex(&pdf_body));
    let key_csv = format!("books/tax-documents/team/{team_id}/2025/{}.csv", sha256_hex(&csv_body));
    let key_jpg = format!("books/tax-documents/team/{team_id}/2025/{}.jpg", sha256_hex(&jpg_body));
    let key_png = format!("books/tax-documents/team/{team_id}/w9/{}.png", sha256_hex(&png_body));
    let key_arch = format!(
        "books/tax-documents/team/{team_id}/2024/{}.pdf",
        sha256_hex(&archived_body)
    );

    hot_source.seed(&key_pdf, pdf_body.clone());
    hot_source.seed(&key_csv, csv_body.clone());
    hot_source.seed(&key_jpg, jpg_body.clone());
    hot_source.seed(&key_png, png_body.clone());
    cold_source.seed(&key_arch, archived_body.clone());

    let t0 = Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap();
    let arch_ts = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();

    let id_pdf = next_id();
    let id_csv = next_id();
    let id_jpg = next_id();
    let id_png = next_id();
    let id_arch = next_id();
    let id_dup_pdf = next_id();
    let id_other_team = next_id();

    // 5 kinds: form_1099(1), other(0), form_1098(2), w9(3), w2(4) + duplicate SHA-256 row.
    insert_rails_tax_doc(
        &db.pool,
        id_pdf,
        "Team",
        team_id,
        2025,
        1,
        Some("Acme Corp"),
        Some("1099-NEC"),
        &key_pdf,
        &sha256_hex(&pdf_body),
        "acme-1099.pdf",
        "application/pdf",
        pdf_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    insert_rails_tax_doc(
        &db.pool,
        id_csv,
        "Team",
        team_id,
        2025,
        0,
        Some("  "),
        Some("Ledger CSV"),
        &key_csv,
        &sha256_hex(&csv_body),
        "summary.csv",
        "text/csv",
        csv_body.len() as i64,
        owner_id,
        None,
        t0 + chrono::Duration::seconds(1),
    )
    .await;
    insert_rails_tax_doc(
        &db.pool,
        id_jpg,
        "Team",
        team_id,
        2025,
        2,
        Some("Lender Bank"),
        None,
        &key_jpg,
        &sha256_hex(&jpg_body),
        "1098.jpg",
        "image/jpeg",
        jpg_body.len() as i64,
        owner_id,
        None,
        t0 + chrono::Duration::seconds(2),
    )
    .await;
    insert_rails_tax_doc(
        &db.pool,
        id_png,
        "Team",
        team_id,
        2025,
        3,
        Some("Contractor Jane"),
        Some("Signed W-9"),
        &key_png,
        &sha256_hex(&png_body),
        "w9.png",
        "image/png",
        png_body.len() as i64,
        owner_id,
        None,
        t0 + chrono::Duration::seconds(3),
    )
    .await;
    insert_rails_tax_doc(
        &db.pool,
        id_arch,
        "Team",
        team_id,
        2024,
        4,
        Some("Payroll Co"),
        Some("2024 W-2"),
        &key_arch,
        &sha256_hex(&archived_body),
        "w2-2024.pdf",
        "application/pdf",
        archived_body.len() as i64,
        owner_id,
        Some(arch_ts),
        t0 + chrono::Duration::seconds(4),
    )
    .await;
    // Duplicate SHA-256 in the same year must also import cleanly.
    insert_rails_tax_doc(
        &db.pool,
        id_dup_pdf,
        "Team",
        team_id,
        2025,
        1,
        Some("Acme Corp Copy"),
        None,
        &key_pdf,
        &sha256_hex(&pdf_body),
        "acme-1099-copy.pdf",
        "application/pdf",
        pdf_body.len() as i64,
        owner_id,
        None,
        t0 + chrono::Duration::seconds(5),
    )
    .await;
    // Different team row must never be imported.
    insert_rails_tax_doc(
        &db.pool,
        id_other_team,
        "Team",
        other_team_id,
        2025,
        1,
        Some("Other Co"),
        None,
        &key_pdf,
        &sha256_hex(&pdf_body),
        "other.pdf",
        "application/pdf",
        pdf_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;

    // Dry-run imports nothing and copies no blobs.
    let dry_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db.url, team_id, true),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    let dry_table = dry_report.table(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).unwrap();
    assert_eq!(dry_table.imported, 6);
    assert!(hot_source.reads().is_empty(), "dry-run must not read blobs");
    assert!(cold_source.reads().is_empty(), "dry-run must not read archive blobs");

    // Real import copies blobs and inserts all 6 rows.
    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db.url, team_id, false),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    let table = report.table(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).unwrap();
    assert_eq!(table.imported, 6);
    assert_eq!(table.skipped, 0);
    assert_eq!(table.flagged, 0, "unexpected flags: {:?}", report.flagged);

    // Cold archive was queried for the archived 2024 W-2.
    assert!(cold_source.reads().contains(&key_arch));

    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let docs_2025 = tax_documents::list_for_year(&mut tx, 2025, None, true).await.unwrap();
    assert_eq!(docs_2025.len(), 5);
    let docs_2024 = tax_documents::list_for_year(&mut tx, 2024, None, true).await.unwrap();
    assert_eq!(docs_2024.len(), 1);
    assert_eq!(docs_2024[0].kind, TaxDocumentKind::W2);
    assert_eq!(docs_2024[0].archived_at, Some(arch_ts));

    // Tax package query excludes the archived 2024 W-2.
    let pkg_2024 = tax_documents::list_for_tax_package(&mut tx, 2024).await.unwrap();
    assert!(pkg_2024.is_empty());
    let pkg_2025 = tax_documents::list_for_tax_package(&mut tx, 2025).await.unwrap();
    assert_eq!(pkg_2025.len(), 5);

    // Verify mapped uploader, kinds, counterparty trimming, and copied blob bytes on disk.
    let owner_person_id = import::lookup_id(&mut tx, company_id, "users", owner_id)
        .await
        .unwrap()
        .unwrap();
    let imported_csv_id = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BOOKS_TAX_DOCUMENTS, id_csv)
        .await
        .unwrap()
        .unwrap();
    let csv_row = tax_documents::get(&mut tx, imported_csv_id).await.unwrap().unwrap();
    assert_eq!(csv_row.kind, TaxDocumentKind::Other);
    assert_eq!(csv_row.counterparty, None);
    assert_eq!(csv_row.description.as_deref(), Some("Ledger CSV"));
    assert_eq!(csv_row.uploaded_by, Some(owner_person_id));
    assert_eq!(
        csv_row.blob_key,
        tax_document::blob_key(company_id, 2025, &sha256_hex(&csv_body), TaxDocumentContentType::Csv)
    );
    let disk_csv = tokio::fs::read(target_dir.path().join(&csv_row.blob_key))
        .await
        .unwrap();
    assert_eq!(disk_csv, csv_body);
    let disk_arch = tokio::fs::read(target_dir.path().join(&docs_2024[0].blob_key))
        .await
        .unwrap();
    assert_eq!(disk_arch, archived_body);
    drop(tx);

    // Re-running import is idempotent and skips all 6 rows without re-reading blobs.
    let reads_before = hot_source.reads().len() + cold_source.reads().len();
    let rerun = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db.url, team_id, false),
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();
    let rerun_table = rerun.table(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).unwrap();
    assert_eq!(rerun_table.imported, 0);
    assert_eq!(rerun_table.skipped, 6);
    assert_eq!(hot_source.reads().len() + cold_source.reads().len(), reads_before);
}

#[tokio::test]
async fn flags_bad_rows_missing_uploader_and_unconfigured_copier_without_aborting() {
    let Some(db) = setup_db().await else { return };
    let team_id = next_id();
    let owner_id = next_id();
    let ghost_user_id = next_id();
    seed_team_and_owner(&db.pool, team_id, owner_id).await;

    let hot_source = Arc::new(InMemorySource::default());
    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier = Arc::new(VerifiedBlobCopier::new(hot_source.clone(), target.clone()));

    let good_body = b"%PDF-1.7\nvalid-doc".to_vec();
    let good_sha = sha256_hex(&good_body);
    let good_key = format!("books/tax-documents/team/{team_id}/2025/{good_sha}.pdf");
    hot_source.seed(&good_key, good_body.clone());

    let bad_checksum_key = format!("books/tax-documents/team/{team_id}/2025/corrupt.pdf");
    hot_source.seed(&bad_checksum_key, b"%PDF-1.7\ndifferent-bytes".to_vec());

    let t0 = fixed_now();
    // 1. Valid doc with unknown uploader -> imported with uploaded_by=None and flagged missing_uploader.
    let id_missing_uploader = next_id();
    insert_rails_tax_doc(
        &db.pool,
        id_missing_uploader,
        "Team",
        team_id,
        2025,
        1,
        Some("Vendor A"),
        None,
        &good_key,
        &good_sha,
        "valid.pdf",
        "application/pdf",
        good_body.len() as i64,
        ghost_user_id,
        None,
        t0,
    )
    .await;
    // 2. Invalid year.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        1999,
        1,
        None,
        None,
        &good_key,
        &good_sha,
        "old.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 3. Unknown kind.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        99,
        None,
        None,
        &good_key,
        &good_sha,
        "kind.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 4. Unsupported content type.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        &good_key,
        &good_sha,
        "notes.txt",
        "text/plain",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 5. Invalid file size (> 20 MB).
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        &good_key,
        &good_sha,
        "huge.pdf",
        "application/pdf",
        (MAX_TAX_DOCUMENT_BYTES as i64) + 1,
        owner_id,
        None,
        t0,
    )
    .await;
    // 6. Invalid sha256.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        &good_key,
        "not-a-sha256",
        "badsha.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 7. Invalid filename.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        &good_key,
        &good_sha,
        "../escape.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 8. Blank blob_key.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        "   ",
        &good_sha,
        "blank.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 9. Checksum mismatch on blob copy.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        &bad_checksum_key,
        &good_sha,
        "corrupt.pdf",
        "application/pdf",
        b"%PDF-1.7\ndifferent-bytes".len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;
    // 10. Missing source blob.
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        0,
        None,
        None,
        "books/tax-documents/team/missing.pdf",
        &good_sha,
        "missing.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner_id,
        None,
        t0,
    )
    .await;

    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db.url, team_id, false),
        default_importers_with_copier(Some(copier)),
    )
    .await
    .unwrap();
    let table = report.table(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).unwrap();
    assert_eq!(table.imported, 1);
    assert_eq!(table.skipped, 9);

    let codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_TAX_DOCUMENTS)
        .map(|f| f.code.as_str())
        .collect();
    for expected in [
        "missing_uploader",
        "invalid_year",
        "unknown_kind",
        "unsupported_content_type",
        "invalid_file_size",
        "invalid_sha256",
        "invalid_filename",
        "empty_source_blob_key",
        "blob_copy_failed",
    ] {
        assert!(codes.contains(&expected), "expected flag {expected:?} in {codes:?}");
    }

    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let doc_uuid = import::lookup_id(
        &mut tx,
        report.company_id,
        RAILS_TABLE_BOOKS_TAX_DOCUMENTS,
        id_missing_uploader,
    )
    .await
    .unwrap()
    .unwrap();
    let row = tax_documents::get(&mut tx, doc_uuid).await.unwrap().unwrap();
    assert_eq!(row.uploaded_by, None);
    drop(tx);

    // Without a copier (default_importers), metadata imports with blob_copy_unconfigured flag.
    let team2 = next_id();
    let owner2 = next_id();
    seed_team_and_owner(&db.pool, team2, owner2).await;
    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team2,
        2025,
        3,
        Some("Vendor B"),
        None,
        &good_key,
        &good_sha,
        "w9.pdf",
        "application/pdf",
        good_body.len() as i64,
        owner2,
        None,
        t0,
    )
    .await;
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team2, false), default_importers())
        .await
        .unwrap();
    let table2 = report2.table(RAILS_TABLE_BOOKS_TAX_DOCUMENTS).unwrap();
    assert_eq!(table2.imported, 1);
    assert_eq!(table2.flagged, 1);
    let doc_flags: Vec<_> = report2
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_TAX_DOCUMENTS)
        .collect();
    assert_eq!(doc_flags.len(), 1);
    assert_eq!(doc_flags[0].code, "blob_copy_unconfigured");
}

struct FailingImporter;

impl TableImporter for FailingImporter {
    fn table_name(&self) -> &'static str {
        "failing_table"
    }

    fn import<'a>(&'a self, _cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async { Err(anyhow::anyhow!("simulated failure after tax document blob copy")) })
    }
}

#[tokio::test]
async fn rollback_deletes_copied_tax_document_blobs() {
    let Some(db) = setup_db().await else { return };
    let team_id = next_id();
    let owner_id = next_id();
    seed_team_and_owner(&db.pool, team_id, owner_id).await;

    let hot_source = Arc::new(InMemorySource::default());
    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier = Arc::new(VerifiedBlobCopier::new(hot_source.clone(), target.clone()));

    let body = b"%PDF-1.7\nrollback-me".to_vec();
    let sha = sha256_hex(&body);
    let src_key = format!("books/tax-documents/team/{team_id}/2025/{sha}.pdf");
    hot_source.seed(&src_key, body.clone());

    insert_rails_tax_doc(
        &db.pool,
        next_id(),
        "Team",
        team_id,
        2025,
        1,
        Some("Rollback Vendor"),
        None,
        &src_key,
        &sha,
        "rollback.pdf",
        "application/pdf",
        body.len() as i64,
        owner_id,
        None,
        fixed_now(),
    )
    .await;

    let importers: Vec<Box<dyn TableImporter>> = vec![
        Box::new(PeopleImporter),
        Box::new(GrantsImporter),
        Box::new(TaxDocumentsImporter::with_copier(copier)),
        Box::new(FailingImporter),
    ];

    let err = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), importers)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("simulated failure"), "got: {err:#}");

    // Target directory should have no leftover .pdf file after rollback cleanup.
    let mut found_pdf = false;
    for entry in walkdir(target_dir.path()) {
        if entry.extension().and_then(|s| s.to_str()) == Some("pdf") {
            found_pdf = true;
        }
    }
    assert!(!found_pdf, "copied tax document blob must be cleaned up on rollback");
}

fn walkdir(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
    }
    out
}
