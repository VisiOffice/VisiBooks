//! Integration tests for importing Rails `books_receipt_documents` rows and
//! copying blobs via `BlobCopier` / `VerifiedBlobCopier` in `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use visibooks_domain::attachment::AllowedContentType;
use visibooks_domain::receipt::{self, MAX_RECEIPT_BYTES, ReceiptDocumentType, ReceiptSource, ReceiptStatus};
use visibooks_import_rails::importers::connections::{ConnectionsImporter, FeedAccountsImporter};
use visibooks_import_rails::importers::contacts::ContactsImporter;
use visibooks_import_rails::importers::imported_transactions::ImportedTransactionsImporter;
use visibooks_import_rails::importers::receipt_documents::{
    RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS, ReceiptDocumentsImporter,
};
use visibooks_import_rails::{
    BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, LocalBlobTarget,
    TableImporter, TableOutcome, VerifiedBlobCopier, default_importers, default_importers_with_copier,
    run_import_on_pools,
};
use visibooks_store::{Store, import, receipts};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(9000);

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
            let name = format!("vbimpreceipt_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_contacts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            contact_type integer NOT NULL DEFAULT 0,
            email varchar,
            email_recipients text[] DEFAULT '{}'::text[],
            phone varchar,
            billing_address jsonb DEFAULT '{}'::jsonb,
            tax_id text,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            external_source varchar,
            external_id varchar,
            archived_at timestamp,
            vendor_settings jsonb NOT NULL DEFAULT '{}'::jsonb,
            ap_owner varchar NOT NULL DEFAULT 'visibooks',
            insurance_required boolean NOT NULL DEFAULT false,
            insurance_status integer NOT NULL DEFAULT 0,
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
            last_synced_at timestamp,
            last_error text,
            features jsonb DEFAULT '{}'::jsonb,
            credentials text,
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
            balance_error text,
            reconnected_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_imported_transactions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            connection_id bigint,
            feed_account_id bigint,
            external_id varchar NOT NULL,
            posted_on date NOT NULL,
            description text,
            amount_minor bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            raw_payload jsonb DEFAULT '{}'::jsonb,
            memo varchar,
            contact_id bigint,
            journal_entry_id bigint,
            batch_ref varchar,
            status integer NOT NULL DEFAULT 0,
            resolution_type varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_receipt_documents (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            source_type integer NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 0,
            document_type varchar NOT NULL DEFAULT 'receipt',
            blob_key varchar NOT NULL,
            sha256 varchar NOT NULL,
            filename varchar,
            content_type varchar,
            file_size_bytes bigint,
            email_from varchar,
            email_subject varchar,
            email_received_at timestamp,
            generated_from varchar,
            classification_signals jsonb DEFAULT '{}'::jsonb,
            extracted_merchant_name varchar,
            extracted_transaction_date date,
            extracted_total_cents bigint,
            extracted_tax_cents bigint,
            extracted_currency varchar DEFAULT 'USD',
            extracted_card_last4 varchar,
            extraction_result jsonb DEFAULT '{}'::jsonb,
            extraction_method varchar,
            extraction_version integer DEFAULT 1,
            extraction_success boolean,
            extraction_duration_ms integer,
            page_count integer,
            missing_required_fields jsonb DEFAULT '[]'::jsonb,
            contact_id bigint,
            imported_transaction_id bigint,
            attached_at timestamp,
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
        rails_schema: Some("rails".to_owned()),
        target_url: url.to_owned(),
        rails_company_id: team_id,
        issuer: DEFAULT_ISSUER.to_owned(),
        dry_run,
        now: fixed_now(),
    }
}

async fn insert_team(pool: &PgPool, id: i64, slug: &str) {
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(id)
    .bind(format!("Company {id}"))
    .bind(slug)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_contact(pool: &PgPool, id: i64, team_id: i64, name: &str) {
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 1, $4, $4)",
    )
    .bind(id)
    .bind(team_id)
    .bind(name)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_connection_feed_txn(pool: &PgPool, team_id: i64, conn_id: i64, feed_id: i64, txn_id: i64) {
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, provider, name, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 3, 'CSV Feed', 0, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts (id, connection_id, external_account_id, name, kind, currency, created_at, updated_at)
         VALUES ($1, $2, $3, 'Checking', 0, 'USD', $4, $4)",
    )
    .bind(feed_id)
    .bind(conn_id)
    .bind(format!("feed-{feed_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_imported_transactions (
             id, owner_type, owner_id, connection_id, feed_account_id, external_id,
             posted_on, description, amount_minor, currency, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, 'BLUE BOTTLE COFFEE', -1875, 'USD', 0, $7, $7)",
    )
    .bind(txn_id)
    .bind(team_id)
    .bind(conn_id)
    .bind(feed_id)
    .bind(format!("txn-{txn_id}"))
    .bind(NaiveDate::from_ymd_opt(2026, 3, 13).unwrap())
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

struct SeedReceipt<'a> {
    id: i64,
    team_id: i64,
    source_type: i32,
    status: i32,
    document_type: &'a str,
    blob_key: &'a str,
    sha256: &'a str,
    filename: Option<&'a str>,
    content_type: Option<&'a str>,
    file_size_bytes: Option<i64>,
    merchant: Option<&'a str>,
    txn_date: Option<NaiveDate>,
    total_cents: Option<i64>,
    tax_cents: Option<i64>,
    currency: Option<&'a str>,
    card_last4: Option<&'a str>,
    contact_id: Option<i64>,
    imported_transaction_id: Option<i64>,
    attached_at: Option<DateTime<Utc>>,
    archived_at: Option<DateTime<Utc>>,
    extraction_result: Value,
}

async fn insert_rails_receipt(pool: &PgPool, r: SeedReceipt<'_>) {
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_receipt_documents (
             id, owner_type, owner_id, source_type, status, document_type, blob_key, sha256,
             filename, content_type, file_size_bytes,
             extracted_merchant_name, extracted_transaction_date, extracted_total_cents,
             extracted_tax_cents, extracted_currency, extracted_card_last4,
             extraction_result, extraction_version, contact_id, imported_transaction_id,
             attached_at, archived_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, $4, $5, $6, $7,
             $8, $9, $10,
             $11, $12, $13,
             $14, $15, $16,
             $17, 3, $18, $19,
             $20, $21, $22, $22
         )",
    )
    .bind(r.id)
    .bind(r.team_id)
    .bind(r.source_type)
    .bind(r.status)
    .bind(r.document_type)
    .bind(r.blob_key)
    .bind(r.sha256)
    .bind(r.filename)
    .bind(r.content_type)
    .bind(r.file_size_bytes)
    .bind(r.merchant)
    .bind(r.txn_date)
    .bind(r.total_cents)
    .bind(r.tax_cents)
    .bind(r.currency)
    .bind(r.card_last4)
    .bind(r.extraction_result)
    .bind(r.contact_id)
    .bind(r.imported_transaction_id)
    .bind(r.attached_at.map(|t| t.naive_utc()))
    .bind(r.archived_at.map(|t| t.naive_utc()))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn imports_receipt_documents_copies_hot_and_cold_blobs_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let contact_id = next_id();
    let conn_id = next_id();
    let feed_id = next_id();
    let txn_id = next_id();
    insert_team(&db.pool, team_id, &format!("receipts-{team_id}")).await;
    insert_contact(&db.pool, contact_id, team_id, "Blue Bottle Coffee").await;
    insert_connection_feed_txn(&db.pool, team_id, conn_id, feed_id, txn_id).await;

    let hot_bytes = b"%PDF-1.7\nhot-receipt-pdf".to_vec();
    let hot_sha = hex::encode(Sha256::digest(&hot_bytes));
    let cold_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let cold_sha = hex::encode(Sha256::digest(&cold_bytes));
    let unlinked_bytes = b"%PDF-1.7\nunknown-doc".to_vec();
    let unlinked_sha = hex::encode(Sha256::digest(&unlinked_bytes));

    let hot_key = format!("books/receipts/team/{team_id}/{hot_sha}.pdf");
    let cold_key = format!("books/receipts/team/{team_id}/{cold_sha}.png");
    let unlinked_key = format!("books/receipts/team/{team_id}/{unlinked_sha}.pdf");

    let hot_src = Arc::new(InMemorySource::default());
    let cold_src = Arc::new(InMemorySource::default());
    hot_src.seed(&hot_key, hot_bytes.clone());
    hot_src.seed(&unlinked_key, unlinked_bytes.clone());
    cold_src.seed(&cold_key, cold_bytes.clone());

    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier = Arc::new(VerifiedBlobCopier::new(hot_src.clone(), target).with_archive(cold_src.clone()));

    // 1. Valid hot attached receipt with contact + transaction link.
    let id_hot = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_hot,
            team_id,
            source_type: 0,
            status: 4,
            document_type: "receipt",
            blob_key: &hot_key,
            sha256: &hot_sha,
            filename: Some("coffee.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(hot_bytes.len() as i64),
            merchant: Some("Blue Bottle Coffee"),
            txn_date: Some(NaiveDate::from_ymd_opt(2026, 3, 13).unwrap()),
            total_cents: Some(1875),
            tax_cents: Some(150),
            currency: Some("usd"),
            card_last4: Some("4242"),
            contact_id: Some(contact_id),
            imported_transaction_id: Some(txn_id),
            attached_at: Some(fixed_now()),
            archived_at: None,
            extraction_result: json!({"total": {"value": 1875}}),
        },
    )
    .await;

    // 2. Valid cold archived email receipt with unknown type + missing filename fallback.
    let id_cold = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_cold,
            team_id,
            source_type: 1,
            status: 2,
            document_type: "unknown",
            blob_key: &cold_key,
            sha256: &cold_sha,
            filename: None,
            content_type: Some("image/png"),
            file_size_bytes: Some(cold_bytes.len() as i64),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: None,
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: Some(fixed_now()),
            extraction_result: json!({}),
        },
    )
    .await;

    // 3. Row marked attached in Rails but pointing at an unmapped transaction -> link cleared, status recomputed.
    let id_orphan_txn = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_orphan_txn,
            team_id,
            source_type: 0,
            status: 4,
            document_type: "receipt",
            blob_key: &unlinked_key,
            sha256: &unlinked_sha,
            filename: Some("orphan-link.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(unlinked_bytes.len() as i64),
            merchant: Some("Home Depot"),
            txn_date: Some(NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()),
            total_cents: Some(5000),
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: Some(999_999_999),
            attached_at: Some(fixed_now()),
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    // 4. Bad rows that must be skipped & flagged without aborting the import:
    //    (a) missing blob, (b) unsupported content_type, (c) bad sha256, (d) oversized.
    let id_missing_blob = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_missing_blob,
            team_id,
            source_type: 0,
            status: 0,
            document_type: "receipt",
            blob_key: "books/receipts/missing.pdf",
            sha256: &"a".repeat(64),
            filename: Some("missing.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(100),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    let id_bad_mime = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_bad_mime,
            team_id,
            source_type: 0,
            status: 0,
            document_type: "receipt",
            blob_key: "books/receipts/bad.html",
            sha256: &"b".repeat(64),
            filename: Some("bad.html"),
            content_type: Some("text/html"),
            file_size_bytes: Some(100),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    let id_bad_size = next_id();
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_bad_size,
            team_id,
            source_type: 0,
            status: 0,
            document_type: "receipt",
            blob_key: "books/receipts/huge.pdf",
            sha256: &"c".repeat(64),
            filename: Some("huge.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(MAX_RECEIPT_BYTES as i64 + 1),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    let make_importers = || -> Vec<Box<dyn TableImporter>> {
        vec![
            Box::new(ContactsImporter),
            Box::new(ConnectionsImporter),
            Box::new(FeedAccountsImporter),
            Box::new(ImportedTransactionsImporter),
            Box::new(ReceiptDocumentsImporter::with_copier(copier.clone())),
        ]
    };

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), make_importers())
        .await
        .expect("import succeeds");

    let rec_outcome = report
        .table(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS)
        .expect("receipt table outcome");
    assert_eq!(rec_outcome.imported, 3);
    assert_eq!(rec_outcome.skipped, 3);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_cold && f.code == "missing_filename")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_orphan_txn && f.code == "missing_imported_transaction")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_orphan_txn && f.code == "status_recomputed")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_missing_blob && f.code == "blob_copy_failed")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_bad_mime && f.code == "unsupported_content_type")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_bad_size && f.code == "invalid_file_size")
    );

    // Cold blob was read from cold_src (not hot_src).
    assert!(cold_src.reads().contains(&cold_key));
    assert!(!hot_src.reads().contains(&cold_key));

    // Verify rows in target database and target blobs on disk.
    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let mapped_hot = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS, id_hot)
        .await
        .unwrap()
        .unwrap();
    let mapped_cold = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS, id_cold)
        .await
        .unwrap()
        .unwrap();
    let mapped_orphan = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS, id_orphan_txn)
        .await
        .unwrap()
        .unwrap();
    let mapped_contact = import::lookup_id(&mut tx, company_id, "books_contacts", contact_id)
        .await
        .unwrap()
        .unwrap();
    let mapped_txn = import::lookup_id(&mut tx, company_id, "books_imported_transactions", txn_id)
        .await
        .unwrap()
        .unwrap();

    let hot_row = receipts::get(&mut tx, mapped_hot).await.unwrap().unwrap();
    assert_eq!(hot_row.source_type, ReceiptSource::Upload);
    assert_eq!(hot_row.status, ReceiptStatus::Attached);
    assert_eq!(hot_row.document_type, ReceiptDocumentType::Receipt);
    assert_eq!(hot_row.content_type, AllowedContentType::Pdf);
    assert_eq!(hot_row.extracted_currency, "USD");
    assert_eq!(hot_row.extracted_card_last4.as_deref(), Some("4242"));
    assert_eq!(hot_row.contact_id, Some(mapped_contact));
    assert_eq!(hot_row.imported_transaction_id, Some(mapped_txn));
    assert_eq!(
        hot_row.blob_key,
        receipt::blob_key(company_id, &hot_sha, AllowedContentType::Pdf)
    );
    assert_eq!(
        std::fs::read(target_dir.path().join(&hot_row.blob_key)).unwrap(),
        hot_bytes
    );

    let cold_row = receipts::get(&mut tx, mapped_cold).await.unwrap().unwrap();
    assert_eq!(cold_row.source_type, ReceiptSource::Email);
    assert_eq!(cold_row.status, ReceiptStatus::NeedsReview);
    assert_eq!(cold_row.document_type, ReceiptDocumentType::Unknown);
    assert_eq!(cold_row.filename, "receipt.png");
    assert!(cold_row.archived_at.is_some());
    assert_eq!(
        std::fs::read(target_dir.path().join(&cold_row.blob_key)).unwrap(),
        cold_bytes
    );

    let orphan_row = receipts::get(&mut tx, mapped_orphan).await.unwrap().unwrap();
    assert_eq!(orphan_row.imported_transaction_id, None);
    assert_eq!(orphan_row.attached_at, None);
    assert_eq!(orphan_row.status, ReceiptStatus::Ready);

    tx.commit().await.unwrap();

    // Running import a second time is idempotent (0 newly imported).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), make_importers())
        .await
        .expect("re-import succeeds");
    let rerun_outcome = rerun.table(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS).unwrap();
    assert_eq!(rerun_outcome.imported, 0);
    assert_eq!(rerun_outcome.skipped, 6);
}

#[tokio::test]
async fn default_importers_registers_receipt_documents_and_flags_unconfigured_copier() {
    assert!(
        default_importers()
            .iter()
            .any(|i| i.table_name() == RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS)
    );
    assert!(
        default_importers_with_copier(None)
            .iter()
            .any(|i| i.table_name() == RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS)
    );

    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    insert_team(&db.pool, team_id, &format!("receipts-nocopier-{team_id}")).await;
    let id_doc = next_id();
    let sha = "d".repeat(64);
    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: id_doc,
            team_id,
            source_type: 0,
            status: 0,
            document_type: "receipt",
            blob_key: &format!("books/receipts/team/{team_id}/{sha}.pdf"),
            sha256: &sha,
            filename: Some("unconfigured.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(256),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    let importers: Vec<Box<dyn TableImporter>> = vec![Box::new(ReceiptDocumentsImporter::new())];
    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), importers)
        .await
        .expect("import without copier succeeds");

    let rec_outcome = report.table(RAILS_TABLE_BOOKS_RECEIPT_DOCUMENTS).unwrap();
    assert_eq!(rec_outcome.imported, 1);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.rails_id == id_doc && f.code == "blob_copy_unconfigured")
    );
}

struct DummyFailingImporter;

impl TableImporter for DummyFailingImporter {
    fn table_name(&self) -> &'static str {
        "dummy_fail"
    }

    fn import<'a>(&'a self, _cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async { Err(anyhow::anyhow!("forced rollback")) })
    }
}

#[tokio::test]
async fn rollback_deletes_copied_receipt_blobs() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    insert_team(&db.pool, team_id, &format!("receipts-rb-{team_id}")).await;
    let bytes = b"%PDF-1.7\nrollback-me".to_vec();
    let sha = hex::encode(Sha256::digest(&bytes));
    let key = format!("books/receipts/team/{team_id}/{sha}.pdf");
    let src = Arc::new(InMemorySource::default());
    src.seed(&key, bytes.clone());
    let target_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(target_dir.path()));
    let copier = Arc::new(VerifiedBlobCopier::new(src, target));

    insert_rails_receipt(
        &db.pool,
        SeedReceipt {
            id: next_id(),
            team_id,
            source_type: 0,
            status: 0,
            document_type: "receipt",
            blob_key: &key,
            sha256: &sha,
            filename: Some("rb.pdf"),
            content_type: Some("application/pdf"),
            file_size_bytes: Some(bytes.len() as i64),
            merchant: None,
            txn_date: None,
            total_cents: None,
            tax_cents: None,
            currency: Some("USD"),
            card_last4: None,
            contact_id: None,
            imported_transaction_id: None,
            attached_at: None,
            archived_at: None,
            extraction_result: json!({}),
        },
    )
    .await;

    let importers: Vec<Box<dyn TableImporter>> = vec![
        Box::new(ReceiptDocumentsImporter::with_copier(copier)),
        Box::new(DummyFailingImporter),
    ];

    let err = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), importers)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("forced rollback"), "got: {err:#}");

    // Target directory must contain no leftover receipt files after rollback!
    let mut leftover = Vec::new();
    for entry in walk_files(target_dir.path()) {
        leftover.push(entry);
    }
    assert!(leftover.is_empty(), "leftover blobs after rollback: {leftover:?}");
}

fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}
