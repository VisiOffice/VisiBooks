//! Integration tests for importing Rails `books_attachments` rows and copying
//! blobs via `AttachmentBlobCopier` in `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::attachment::{AllowedContentType, MAX_ATTACHMENT_BYTES, RecordType};
use visibooks_import_rails::importers::attachments::{
    AttachmentBlobCopier, AttachmentsImporter, BlobCopyError, CopiedBlob, CopyBlobRequest,
    RAILS_TABLE_BOOKS_ATTACHMENTS,
};
use visibooks_import_rails::importers::grants::GrantsImporter;
use visibooks_import_rails::importers::journal_entries::{
    JournalEntriesImporter, RAILS_TABLE_ACCOUNTS, RAILS_TABLE_PERIODS,
};
use visibooks_import_rails::importers::people::PeopleImporter;
use visibooks_import_rails::{
    BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, LocalBlobTarget,
    TableImporter, TableOutcome, VerifiedBlobCopier, default_importers, default_importers_with_copier,
    run_import_on_pools,
};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::journal::ListFilter;
use visibooks_store::{Store, attachments, import, journal, periods};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(9000);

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
            let name = format!("vbimpatt_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_attachments (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            attachable_type varchar NOT NULL,
            attachable_id bigint NOT NULL,
            blob_key varchar NOT NULL,
            sha256 varchar NOT NULL,
            filename varchar NOT NULL,
            content_type varchar NOT NULL,
            file_size_bytes bigint NOT NULL,
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

#[derive(Debug, Clone)]
struct CopiedRecord {
    source_key: String,
    archived: bool,
    dest_key: String,
    content_type: String,
    expected_sha256: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct FakeBlobCopier {
    sources: Mutex<HashMap<String, Vec<u8>>>,
    copied: Mutex<Vec<CopiedRecord>>,
}

impl FakeBlobCopier {
    fn seed(&self, source_key: &str, bytes: Vec<u8>) {
        self.sources.lock().unwrap().insert(source_key.to_owned(), bytes);
    }

    fn copied(&self) -> Vec<CopiedRecord> {
        self.copied.lock().unwrap().clone()
    }
}

impl AttachmentBlobCopier for FakeBlobCopier {
    fn copy_blob<'a>(&'a self, req: CopyBlobRequest<'a>) -> BoxFuture<'a, Result<CopiedBlob, BlobCopyError>> {
        let source_key = req.source_key.to_owned();
        let archived = req.archived;
        let dest_key = req.dest_key.to_owned();
        let content_type = req.content_type.to_owned();
        let expected_sha256 = req.expected_sha256.to_owned();
        Box::pin(async move {
            let bytes = self
                .sources
                .lock()
                .unwrap()
                .get(&source_key)
                .cloned()
                .ok_or_else(|| BlobCopyError::NotFound(source_key.clone()))?;
            let byte_size = bytes.len() as u64;
            self.copied.lock().unwrap().push(CopiedRecord {
                source_key,
                archived,
                dest_key,
                content_type,
                expected_sha256,
                bytes,
            });
            Ok(CopiedBlob { byte_size })
        })
    }
}

async fn seed_company_with_journal_entry(db: &TestDb) -> (i64, Uuid, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Attachments Co {team_id}"))
    .bind(format!("att-co-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("owner-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 3, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bootstrap company + prereq period/accounts so JournalEntriesImporter can import an entry.
    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };
    let bootstrap = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let company_id = bootstrap.company_id;

    let rails_period_id = next_id();
    let rails_cash_id = next_id();
    let rails_rev_id = next_id();
    let mut tx = db.store.begin(company_id).await.unwrap();
    let period = periods::create(
        &mut tx,
        company_id,
        "Jan 2026",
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
            parent_id: None,
            cash_flow_category: None,
            is_1099_reportable: false,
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
            parent_id: None,
            cash_flow_category: None,
            is_1099_reportable: false,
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

    let rails_je_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type,
             source, kind, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, '2026-01-15', 'Imported JE', 1, 0, 0, 'normal', $4, $5, $5, $5)",
    )
    .bind(rails_je_id)
    .bind(team_id)
    .bind(rails_period_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();
    for (acct, debit, credit, pos) in [(rails_cash_id, 5_000i64, 0i64, 1i32), (rails_rev_id, 0, 5_000, 2)] {
        sqlx::query(
            "INSERT INTO rails.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(rails_je_id)
        .bind(acct)
        .bind(debit)
        .bind(credit)
        .bind(pos)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    (team_id, company_id, rails_je_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_attachment(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    attachable_type: &str,
    attachable_id: i64,
    blob_key: &str,
    sha256: &str,
    filename: &str,
    content_type: &str,
    file_size_bytes: i64,
    archived_at: Option<chrono::NaiveDateTime>,
) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_attachments (
             id, owner_type, owner_id, attachable_type, attachable_id,
             blob_key, sha256, filename, content_type, file_size_bytes,
             archived_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
    )
    .bind(id)
    .bind(team_id)
    .bind(attachable_type)
    .bind(attachable_id)
    .bind(blob_key)
    .bind(sha256)
    .bind(filename)
    .bind(content_type)
    .bind(file_size_bytes)
    .bind(archived_at)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

fn importers_with_copier(copier: Arc<FakeBlobCopier>) -> Vec<Box<dyn TableImporter>> {
    vec![
        Box::new(PeopleImporter),
        Box::new(GrantsImporter),
        Box::new(JournalEntriesImporter),
        Box::new(AttachmentsImporter::with_copier(copier)),
    ]
}

#[tokio::test]
async fn imports_attachments_copies_blobs_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, company_id, rails_je_id) = seed_company_with_journal_entry(&db).await;

    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);
    let sha_c = "c".repeat(64);
    let good_active = next_id();
    let good_archived = next_id();
    let missing_blob = next_id();
    let bad_type = next_id();
    let bad_parent = next_id();
    let bad_mime = next_id();
    let bad_size = next_id();
    let bad_sha = next_id();

    let legacy_key_a = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/{sha_a}.pdf");
    let legacy_key_b = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/{sha_b}.png");

    insert_rails_attachment(
        &db.pool,
        good_active,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &legacy_key_a,
        &sha_a,
        "receipt.pdf",
        "application/pdf",
        1024,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        good_archived,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &legacy_key_b,
        &sha_b,
        "archived-scan.png",
        "image/png",
        2048,
        Some(fixed_now().naive_utc()),
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        missing_blob,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        "books/attachments/missing.pdf",
        &sha_c,
        "missing.pdf",
        "application/pdf",
        512,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_type,
        team_id,
        "Books::Invoice",
        999,
        "books/attachments/inv.pdf",
        &sha_a,
        "inv.pdf",
        "application/pdf",
        100,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_parent,
        team_id,
        "Books::JournalEntry",
        888_888,
        "books/attachments/orphan.pdf",
        &sha_a,
        "orphan.pdf",
        "application/pdf",
        100,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_mime,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        "books/attachments/bad.html",
        &sha_a,
        "bad.html",
        "text/html",
        100,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_size,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        "books/attachments/huge.pdf",
        &sha_a,
        "huge.pdf",
        "application/pdf",
        (MAX_ATTACHMENT_BYTES as i64) + 1,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_sha,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        "books/attachments/badsha.pdf",
        "not-a-sha256",
        "badsha.pdf",
        "application/pdf",
        100,
        None,
    )
    .await;

    let copier = Arc::new(FakeBlobCopier::default());
    copier.seed(&legacy_key_a, b"%PDF-1.7 active".to_vec());
    copier.seed(&legacy_key_b, vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    // 1. Dry-run never calls copier and writes no rows.
    let dry_opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: true,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };
    let dry_report = run_import_on_pools(&db.pool, &db.store, &dry_opts, importers_with_copier(copier.clone()))
        .await
        .unwrap();
    assert!(copier.copied().is_empty(), "dry-run must not copy blobs");
    let dry_att = dry_report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .unwrap();
    // In dry-run, missing_blob isn't copied so 3 rows look valid (active, archived, missing_blob), 5 invalid.
    assert_eq!(dry_att.imported, 3);

    // 2. Real import copies the 2 existing blobs, flags the 6 bad/missing rows without aborting.
    let live_opts = ImportOptions {
        dry_run: false,
        ..dry_opts
    };
    let report = run_import_on_pools(&db.pool, &db.store, &live_opts, importers_with_copier(copier.clone()))
        .await
        .unwrap();
    let att_table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .unwrap();
    assert_eq!(att_table.imported, 2);
    assert_eq!(att_table.skipped, 6);

    let flag_codes: HashMap<i64, &str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .map(|f| (f.rails_id, f.code.as_str()))
        .collect();
    assert_eq!(flag_codes.get(&missing_blob), Some(&"blob_copy_failed"));
    assert_eq!(flag_codes.get(&bad_type), Some(&"unsupported_attachable_type"));
    assert_eq!(flag_codes.get(&bad_parent), Some(&"unmapped_attachable"));
    assert_eq!(flag_codes.get(&bad_mime), Some(&"unsupported_content_type"));
    assert_eq!(flag_codes.get(&bad_size), Some(&"invalid_file_size"));
    assert_eq!(flag_codes.get(&bad_sha), Some(&"invalid_sha256"));

    // Verify copied blobs used new attachment-id-keyed destination paths and preserved archived flag.
    let copied = copier.copied();
    assert_eq!(copied.len(), 2);
    let copied_active = copied.iter().find(|c| c.source_key == legacy_key_a).unwrap();
    let copied_archived = copied.iter().find(|c| c.source_key == legacy_key_b).unwrap();
    assert!(!copied_active.archived);
    assert!(copied_archived.archived);
    assert_ne!(copied_active.dest_key, legacy_key_a);
    assert!(
        copied_active
            .dest_key
            .starts_with(&format!("companies/{company_id}/attachments/journal_entry/"))
    );
    assert!(copied_active.dest_key.ends_with(".pdf"));
    assert_eq!(copied_active.content_type, "application/pdf");
    assert_eq!(copied_active.expected_sha256, sha_a);
    assert_eq!(copied_active.bytes, b"%PDF-1.7 active");
    assert!(copied_archived.dest_key.ends_with(".png"));
    assert_eq!(
        copied_archived.bytes,
        vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );

    // Verify DB rows and journal.list attachment_count = 2.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_je_id)
        .await
        .unwrap()
        .unwrap();
    let rows = attachments::list_for_record(&mut tx, RecordType::JournalEntry, je_uuid)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|r| r.filename == "receipt.pdf" && r.content_type == AllowedContentType::Pdf)
    );
    assert!(
        rows.iter()
            .any(|r| r.filename == "archived-scan.png" && r.content_type == AllowedContentType::Png)
    );

    let list_items = journal::list(&mut tx, ListFilter::default()).await.unwrap();
    assert_eq!(list_items.len(), 1);
    assert_eq!(list_items[0].attachment_count, 2);
    tx.rollback().await.unwrap();

    // 3. Idempotent re-run does not duplicate rows or call copier again.
    let rerun = run_import_on_pools(&db.pool, &db.store, &live_opts, importers_with_copier(copier.clone()))
        .await
        .unwrap();
    let rerun_att = rerun
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .unwrap();
    assert_eq!(rerun_att.imported, 0);
    assert_eq!(
        copier.copied().len(),
        2,
        "re-run must not re-copy already-imported blobs"
    );
}

#[tokio::test]
async fn default_importer_imports_metadata_and_flags_unconfigured_blob_copier() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, company_id, rails_je_id) = seed_company_with_journal_entry(&db).await;

    let att_id = next_id();
    let sha = "d".repeat(64);
    insert_rails_attachment(
        &db.pool,
        att_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        "books/attachments/team/1/journal_entry/2/legacy.pdf",
        &sha,
        "meta-only.pdf",
        "application/pdf",
        420,
        None,
    )
    .await;

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };
    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .unwrap();
    let att_table = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .unwrap();
    assert_eq!(att_table.imported, 1);
    assert!(report.flagged.iter().any(|f| f.table == RAILS_TABLE_BOOKS_ATTACHMENTS
        && f.rails_id == att_id
        && f.code == "blob_copy_unconfigured"));

    let mut tx = db.store.begin(company_id).await.unwrap();
    let je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_je_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        attachments::count_for_record(&mut tx, RecordType::JournalEntry, je_uuid)
            .await
            .unwrap(),
        1
    );
}

#[derive(Default)]
struct InMemorySource {
    objects: Mutex<HashMap<String, Vec<u8>>>,
}

impl InMemorySource {
    fn insert(&self, key: &str, bytes: &[u8]) {
        self.objects.lock().unwrap().insert(key.to_owned(), bytes.to_vec());
    }
}

impl BlobSource for InMemorySource {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        let key = key.to_owned();
        Box::pin(async move { Ok(self.objects.lock().unwrap().get(&key).cloned()) })
    }
}

struct FailingImporter;

impl TableImporter for FailingImporter {
    fn table_name(&self) -> &'static str {
        "simulated_failure"
    }

    fn import<'a>(&'a self, _cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async { anyhow::bail!("simulated downstream failure") })
    }
}

#[tokio::test]
async fn verified_blob_copier_verifies_sha256_and_size_uses_archive_fallback_and_cleans_up_on_rollback() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, company_id, rails_je_id) = seed_company_with_journal_entry(&db).await;

    let pdf_bytes = b"%PDF-1.7 verified hot attachment";
    let pdf_sha = hex::encode(Sha256::digest(pdf_bytes));

    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let png_sha = hex::encode(Sha256::digest(&png_bytes));

    let jpg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
    let jpg_sha = hex::encode(Sha256::digest(&jpg_bytes));

    let bad_sha_bytes = b"%PDF-1.7 tampered bytes";
    let expected_different_sha = "f".repeat(64);

    let bad_size_bytes = b"%PDF-1.7 wrong length";
    let bad_size_sha = hex::encode(Sha256::digest(bad_size_bytes));

    let hot_id = next_id();
    let cold_id = next_id();
    let fallback_id = next_id();
    let missing_id = next_id();
    let bad_sha_id = next_id();
    let bad_size_id = next_id();

    let key_hot = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/hot.pdf");
    let key_cold = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/cold.png");
    let key_fallback = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/fallback.jpg");
    let key_missing = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/missing.pdf");
    let key_bad_sha = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/bad-sha.pdf");
    let key_bad_size = format!("books/attachments/team/{team_id}/journal_entry/{rails_je_id}/bad-size.pdf");

    insert_rails_attachment(
        &db.pool,
        hot_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_hot,
        &pdf_sha,
        "hot.pdf",
        "application/pdf",
        pdf_bytes.len() as i64,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        cold_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_cold,
        &png_sha,
        "cold.png",
        "image/png",
        png_bytes.len() as i64,
        Some(fixed_now().naive_utc()),
    )
    .await;
    // Unflagged archived blob: archived_at IS NULL in Rails DB, yet object lives in cold archive bucket.
    insert_rails_attachment(
        &db.pool,
        fallback_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_fallback,
        &jpg_sha,
        "fallback.jpg",
        "image/jpeg",
        jpg_bytes.len() as i64,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        missing_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_missing,
        &pdf_sha,
        "missing.pdf",
        "application/pdf",
        128,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_sha_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_bad_sha,
        &expected_different_sha,
        "tampered.pdf",
        "application/pdf",
        bad_sha_bytes.len() as i64,
        None,
    )
    .await;
    insert_rails_attachment(
        &db.pool,
        bad_size_id,
        team_id,
        "Books::JournalEntry",
        rails_je_id,
        &key_bad_size,
        &bad_size_sha,
        "wrong-size.pdf",
        "application/pdf",
        (bad_size_bytes.len() as i64) + 50,
        None,
    )
    .await;

    let primary = Arc::new(InMemorySource::default());
    let archive = Arc::new(InMemorySource::default());
    primary.insert(&key_hot, pdf_bytes);
    primary.insert(&key_bad_sha, bad_sha_bytes);
    primary.insert(&key_bad_size, bad_size_bytes);
    archive.insert(&key_cold, &png_bytes);
    archive.insert(&key_fallback, &jpg_bytes);

    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier: Arc<dyn AttachmentBlobCopier> =
        Arc::new(VerifiedBlobCopier::new(primary, target).with_archive(archive));

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };

    // 1. If a downstream importer fails, transaction rolls back AND copied target blobs are cleaned up.
    let mut failing_importers = default_importers_with_copier(Some(copier.clone()));
    failing_importers.push(Box::new(FailingImporter));
    let err = run_import_on_pools(&db.pool, &db.store, &opts, failing_importers)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("simulated_failure"));

    // Verify no files remain in target_dir after rollback cleanup.
    let mut remaining_files = Vec::new();
    let mut stack = vec![target_dir.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                remaining_files.push(path);
            }
        }
    }
    assert!(
        remaining_files.is_empty(),
        "rollback must delete copied target blobs, found: {remaining_files:?}"
    );

    // 2. Real import copies all 3 valid blobs and flags missing, checksum mismatch, and size mismatch.
    let report = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts,
        default_importers_with_copier(Some(copier.clone())),
    )
    .await
    .unwrap();

    let att_table = report.table(RAILS_TABLE_BOOKS_ATTACHMENTS).unwrap();
    assert_eq!(att_table.imported, 3);
    assert_eq!(att_table.skipped, 3);

    let flags: HashMap<i64, (&str, &str)> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_ATTACHMENTS)
        .map(|f| (f.rails_id, (f.code.as_str(), f.reason.as_str())))
        .collect();
    assert_eq!(flags.get(&missing_id).map(|v| v.0), Some("blob_copy_failed"));
    assert!(flags[&missing_id].1.contains("not found"));
    assert_eq!(flags.get(&bad_sha_id).map(|v| v.0), Some("blob_copy_failed"));
    assert!(flags[&bad_sha_id].1.contains("checksum mismatch"));
    assert_eq!(flags.get(&bad_size_id).map(|v| v.0), Some("blob_copy_failed"));
    assert!(flags[&bad_size_id].1.contains("byte size mismatch"));

    // Verify all 3 imported attachments exist in DB AND their target files match on disk.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let je_uuid = import::lookup_id(&mut tx, company_id, "books_journal_entries", rails_je_id)
        .await
        .unwrap()
        .unwrap();
    let rows = attachments::list_for_record(&mut tx, RecordType::JournalEntry, je_uuid)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    for row in &rows {
        let on_disk = std::fs::read(target_dir.path().join(&row.blob_key)).unwrap();
        assert_eq!(on_disk.len() as i64, row.file_size_bytes);
        assert_eq!(hex::encode(Sha256::digest(&on_disk)), row.sha256);
    }
    tx.rollback().await.unwrap();
}
