//! Integration tests for importing Rails `books_company_policies` and
//! `books_company_policy_documents` rows (with blob copy verification) in
//! `visibooks-import-rails`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::insurance_policy::{
    PaymentFrequency, PolicyDocumentContentType, PolicyDocumentKind, PolicyStatus, PolicyType,
};
use visibooks_import_rails::importers::accounts::AccountsImporter;
use visibooks_import_rails::importers::company_policies::{
    CompanyPoliciesImporter, CompanyPolicyDocumentsImporter, RAILS_TABLE_BOOKS_COMPANY_POLICIES,
    RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS,
};
use visibooks_import_rails::importers::grants::GrantsImporter;
use visibooks_import_rails::importers::people::PeopleImporter;
use visibooks_import_rails::importers::rules::CategorizationRulesImporter;
use visibooks_import_rails::{
    BlobSource, BlobStorageError, BoxFuture, DEFAULT_ISSUER, ImportOptions, LocalBlobTarget, TableImporter,
    VerifiedBlobCopier, default_importers, default_importers_with_copier, run_import_on_pools,
};
use visibooks_store::{Store, company_policies};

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
            let name = format!("vbimppol_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            cash_flow_category varchar,
            active boolean NOT NULL DEFAULT true,
            is_1099_reportable boolean NOT NULL DEFAULT false,
            parent_id bigint,
            counterparty_entity_id bigint,
            faces_owner boolean NOT NULL DEFAULT false,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_categorization_rules (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            description_pattern varchar NOT NULL,
            action integer NOT NULL DEFAULT 0,
            amount_match integer NOT NULL DEFAULT 0,
            amount_value_minor bigint,
            amount_max_minor bigint,
            category_account_id bigint,
            feed_account_id bigint,
            contact_id bigint,
            allocation_entity_id bigint,
            allocation_account_id bigint,
            active boolean NOT NULL DEFAULT true,
            auto_apply boolean NOT NULL DEFAULT false,
            applied_count integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_company_policies (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            policy_type integer NOT NULL,
            status integer NOT NULL DEFAULT 0,
            carrier_name varchar NOT NULL,
            carrier_am_best_rating varchar,
            admitted boolean,
            surplus_lines_state varchar,
            broker_name varchar,
            broker_email varchar,
            broker_phone varchar,
            agency_name varchar,
            policy_number varchar NOT NULL,
            prior_policy_number varchar,
            effective_date date NOT NULL,
            expiration_date date NOT NULL,
            annual_premium_cents bigint NOT NULL,
            base_premium_cents bigint,
            taxes_and_fees_cents bigint,
            total_premium_cents bigint,
            payment_frequency integer NOT NULL DEFAULT 0,
            minimum_earned_pct numeric(5, 2),
            deductible_cents bigint,
            per_occurrence_limit_cents bigint,
            aggregate_limit_cents bigint,
            limits jsonb NOT NULL DEFAULT '{}'::jsonb,
            endorsements jsonb NOT NULL DEFAULT '[]'::jsonb,
            exclusions jsonb NOT NULL DEFAULT '[]'::jsonb,
            locations jsonb NOT NULL DEFAULT '[]'::jsonb,
            class_codes jsonb NOT NULL DEFAULT '[]'::jsonb,
            premium_taxes jsonb NOT NULL DEFAULT '[]'::jsonb,
            named_insureds text,
            notes text,
            charge_pattern varchar,
            expense_account_id bigint,
            prepaid_account_id bigint,
            company_rule_id bigint,
            personal_rule_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_company_policy_documents (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            company_policy_id bigint NOT NULL,
            document_type integer NOT NULL DEFAULT 0,
            blob_key varchar NOT NULL,
            sha256 varchar,
            filename varchar,
            content_type varchar,
            file_size_bytes bigint,
            label varchar,
            extraction_result jsonb,
            extraction_method varchar,
            extraction_version integer,
            extraction_duration_ms integer,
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
}

impl InMemorySource {
    fn seed(&self, key: &str, bytes: Vec<u8>) {
        self.objects.lock().unwrap().insert(key.to_owned(), bytes);
    }
}

impl BlobSource for InMemorySource {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        let key_owned = key.to_owned();
        Box::pin(async move { Ok(self.objects.lock().unwrap().get(&key_owned).cloned()) })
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
    .bind(format!("Policy Co {team_id}"))
    .bind(format!("policy-co-{team_id}"))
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

#[tokio::test]
async fn imports_policies_and_documents_with_blobs_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let team_id = next_id();
    let user_id = next_id();
    seed_team_and_owner(&db.pool, team_id, user_id).await;

    let ts = fixed_now().naive_utc();
    let exp_acct_id = next_id();
    let prep_acct_id = next_id();
    let rule_id = next_id();
    let policy_id = next_id();
    let doc_id = next_id();

    // Seed expense + prepaid accounts and company categorization rule
    sqlx::query(
        "INSERT INTO rails.books_accounts
         (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES
         ($1, 'Team', $3, '6600', 'Insurance Expense', 4, 'other_expense', 0, true, $4, $4),
         ($2, 'Team', $3, '1300', 'Prepaid Insurance', 0, 'prepaid', 0, true, $4, $4)",
    )
    .bind(exp_acct_id)
    .bind(prep_acct_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_categorization_rules
         (id, owner_type, owner_id, name, description_pattern, action, amount_match, category_account_id, active, auto_apply, applied_count, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Insurance premium: Acme GL-100', 'ACME INS', 0, 0, $3, true, true, 3, $4, $4)",
    )
    .bind(rule_id)
    .bind(team_id)
    .bind(exp_acct_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_company_policies (
             id, owner_type, owner_id, policy_type, status,
             carrier_name, carrier_am_best_rating, admitted, surplus_lines_state,
             broker_name, broker_email, broker_phone, agency_name,
             policy_number, prior_policy_number,
             effective_date, expiration_date,
             annual_premium_cents, base_premium_cents, taxes_and_fees_cents, total_premium_cents,
             payment_frequency, minimum_earned_pct,
             deductible_cents, per_occurrence_limit_cents, aggregate_limit_cents,
             limits, endorsements, exclusions, locations, class_codes, premium_taxes,
             named_insureds, notes, charge_pattern,
             expense_account_id, prepaid_account_id, company_rule_id, personal_rule_id,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 0, 1,
             'Acme Mutual Insurance', 'A+', true, NULL,
             'Jane Broker', 'jane@broker.test', '555-0100', 'Harbor Agency',
             'GL-2026-100', 'GL-2025-100',
             '2026-04-01', '2027-04-01',
             240000, 220000, 20000, 240000,
             3, 25.50,
             100000, 100000000, 200000000,
             '{\"each_occurrence\": 100000000, \"general_aggregate\": 200000000}'::jsonb,
             '[{\"form_number\": \"CG 20 10 04 13\", \"description\": \"Additional Insured\"}]'::jsonb,
             '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
             'Acme Builders LLC', 'Standard GL policy', 'ACME INS',
             $3, $4, $5, 77777,
             $6, $6
         )",
    )
    .bind(policy_id)
    .bind(team_id)
    .bind(exp_acct_id)
    .bind(prep_acct_id)
    .bind(rule_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let pdf_bytes = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF".to_vec();
    let sha = hex::encode(Sha256::digest(&pdf_bytes));
    let source_key = format!("books/company_insurance/team/{team_id}/{policy_id}/{sha}.pdf");

    sqlx::query(
        "INSERT INTO rails.books_company_policy_documents (
             id, owner_type, owner_id, company_policy_id, document_type,
             blob_key, sha256, filename, content_type, file_size_bytes, label,
             extraction_result, extraction_method, extraction_version, extraction_duration_ms,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, 4,
             $4, $5, 'gl-policy.pdf', 'application/pdf', $6, 'Full policy',
             '{\"carrier_name\": \"Acme Mutual Insurance\"}'::jsonb, 'regex_v1', 1, 420,
             $7, $7
         )",
    )
    .bind(doc_id)
    .bind(team_id)
    .bind(policy_id)
    .bind(&source_key)
    .bind(&sha)
    .bind(pdf_bytes.len() as i64)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let hot = Arc::new(InMemorySource::default());
    hot.seed(&source_key, pdf_bytes.clone());
    let dest_dir = tempfile::tempdir().unwrap();
    let target = Arc::new(LocalBlobTarget::new(dest_dir.path()));
    let copier = Arc::new(VerifiedBlobCopier::new(hot, target));

    let make_importers = || -> Vec<Box<dyn TableImporter>> {
        vec![
            Box::new(PeopleImporter),
            Box::new(GrantsImporter),
            Box::new(AccountsImporter),
            Box::new(CategorizationRulesImporter),
            Box::new(CompanyPoliciesImporter),
            Box::new(CompanyPolicyDocumentsImporter::with_copier(copier.clone())),
        ]
    };

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), make_importers())
        .await
        .expect("import succeeds");

    let pol_outcome = report.table(RAILS_TABLE_BOOKS_COMPANY_POLICIES).unwrap();
    assert_eq!(pol_outcome.imported, 1);
    assert_eq!(pol_outcome.skipped, 0);
    assert_eq!(pol_outcome.flagged, 1);
    let pol_flags: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_COMPANY_POLICIES)
        .map(|f| f.code.as_str())
        .collect();
    assert_eq!(pol_flags, vec!["personal_rule_unimported"]);

    let doc_outcome = report.table(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS).unwrap();
    assert_eq!(doc_outcome.imported, 1);
    assert_eq!(doc_outcome.skipped, 0);
    assert_eq!(doc_outcome.flagged, 0);

    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let policies = company_policies::list(&mut tx, Default::default()).await.unwrap();
    assert_eq!(policies.len(), 1);
    let p = &policies[0];
    assert_eq!(p.policy_type, Some(PolicyType::GeneralLiability));
    assert_eq!(p.status, PolicyStatus::Active);
    assert_eq!(p.carrier_name.as_deref(), Some("Acme Mutual Insurance"));
    assert_eq!(p.policy_number.as_deref(), Some("GL-2026-100"));
    assert_eq!(p.effective_date, Some(NaiveDate::from_ymd_opt(2026, 4, 1).unwrap()));
    assert_eq!(p.expiration_date, Some(NaiveDate::from_ymd_opt(2027, 4, 1).unwrap()));
    assert_eq!(p.annual_premium_cents, Some(Cents(240_000)));
    assert_eq!(p.payment_frequency, PaymentFrequency::Monthly);
    assert_eq!(p.minimum_earned_millipercent, Some(25_500));
    assert_eq!(p.charge_pattern.as_deref(), Some("ACME INS"));
    assert!(p.expense_account_id.is_some());
    assert!(p.prepaid_account_id.is_some());
    assert!(p.company_rule_id.is_some());
    assert_eq!(p.documents_count, 1);

    let docs = company_policies::list_documents(&mut tx, p.id).await.unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].kind, PolicyDocumentKind::FullPolicy);
    assert_eq!(docs[0].content_type, PolicyDocumentContentType::Pdf);
    assert_eq!(docs[0].sha256, sha);
    assert_eq!(docs[0].extraction_method.as_deref(), Some("regex_v1"));
    assert_eq!(
        docs[0].extraction_result,
        Some(json!({"carrier_name": "Acme Mutual Insurance"}))
    );
    // Verify blob was physically copied to LocalBlobTarget
    let dest_path = dest_dir.path().join(&docs[0].blob_key);
    assert_eq!(std::fs::read(&dest_path).unwrap(), pdf_bytes);
    tx.commit().await.unwrap();

    // Re-running is idempotent: everything skipped, no duplicates
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), make_importers())
        .await
        .expect("re-run succeeds");
    assert_eq!(rerun.table(RAILS_TABLE_BOOKS_COMPANY_POLICIES).unwrap().skipped, 1);
    assert_eq!(
        rerun.table(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS).unwrap().skipped,
        1
    );
}

#[tokio::test]
async fn flags_bad_rows_without_aborting_and_registers_in_default_importers() {
    let Some(db) = setup_db().await else { return };
    let team_id = next_id();
    let user_id = next_id();
    seed_team_and_owner(&db.pool, team_id, user_id).await;

    let ts = fixed_now().naive_utc();
    let good_policy = next_id();
    let bad_type_policy = next_id();
    let bad_dates_policy = next_id();
    let dup_num_policy = next_id();
    let good_doc = next_id();
    let dup_doc = next_id();
    let orphan_doc = next_id();

    // Good policy with short charge_pattern (cleared + flagged) and missing account (nulled + flagged)
    sqlx::query(
        "INSERT INTO rails.books_company_policies (
             id, owner_type, owner_id, policy_type, status,
             carrier_name, policy_number, effective_date, expiration_date,
             annual_premium_cents, payment_frequency, charge_pattern, expense_account_id,
             created_at, updated_at
         ) VALUES
         ($1, 'Team', $5, 2, 1, 'State Nat', 'PL-1', '2026-01-01', '2027-01-01', 100000, 0, 'AB', 999999, $6, $6),
         ($2, 'Team', $5, 42, 1, 'Bad Type Co', 'PL-BAD-TYPE', '2026-01-01', '2027-01-01', 100000, 0, NULL, NULL, $6, $6),
         ($3, 'Team', $5, 0, 1, 'Bad Dates Co', 'PL-BAD-DATE', '2027-01-01', '2026-01-01', 100000, 0, NULL, NULL, $6, $6),
         ($4, 'Team', $5, 0, 1, 'Dup Num Co', 'PL-1', '2026-01-01', '2027-01-01', 100000, 0, NULL, NULL, $6, $6)",
    )
    .bind(good_policy)
    .bind(bad_type_policy)
    .bind(bad_dates_policy)
    .bind(dup_num_policy)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let sha = "a".repeat(64);
    sqlx::query(
        "INSERT INTO rails.books_company_policy_documents (
             id, owner_type, owner_id, company_policy_id, document_type,
             blob_key, sha256, filename, content_type, file_size_bytes,
             created_at, updated_at
         ) VALUES
         ($1, 'Team', $4, $5, 3, 'books/k1.pdf', $6, 'dec.pdf', 'application/pdf', 1024, $7, $7),
         ($2, 'Team', $4, $5, 3, 'books/k2.pdf', $6, 'dec2.pdf', 'application/pdf', 1024, $7, $7),
         ($3, 'Team', $4, 888888, 3, 'books/k3.pdf', $6, 'orphan.pdf', 'application/pdf', 1024, $7, $7)",
    )
    .bind(good_doc)
    .bind(dup_doc)
    .bind(orphan_doc)
    .bind(team_id)
    .bind(good_policy)
    .bind(&sha)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Verify default_importers() includes both importers
    let defaults = default_importers();
    assert!(
        defaults
            .iter()
            .any(|i| i.table_name() == RAILS_TABLE_BOOKS_COMPANY_POLICIES)
    );
    assert!(
        defaults
            .iter()
            .any(|i| i.table_name() == RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS)
    );
    let with_none = default_importers_with_copier(None);
    assert!(
        with_none
            .iter()
            .any(|i| i.table_name() == RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS)
    );

    let importers: Vec<Box<dyn TableImporter>> = vec![
        Box::new(PeopleImporter),
        Box::new(GrantsImporter),
        Box::new(CompanyPoliciesImporter),
        Box::new(CompanyPolicyDocumentsImporter::new()),
    ];

    let report = run_import_on_pools(&db.pool, &db.store, &opts(&db.url, team_id, false), importers)
        .await
        .expect("bad rows flagged without aborting");

    let pol_outcome = report.table(RAILS_TABLE_BOOKS_COMPANY_POLICIES).unwrap();
    assert_eq!(pol_outcome.imported, 1);
    assert_eq!(pol_outcome.skipped, 3);
    let pol_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_COMPANY_POLICIES)
        .map(|f| f.code.as_str())
        .collect();
    assert!(pol_codes.contains(&"charge_pattern_too_short"), "{pol_codes:?}");
    assert!(pol_codes.contains(&"missing_expense_account"), "{pol_codes:?}");
    assert!(pol_codes.contains(&"unknown_policy_type"), "{pol_codes:?}");
    assert!(pol_codes.contains(&"invalid_dates"), "{pol_codes:?}");
    assert!(pol_codes.contains(&"duplicate_policy_number"), "{pol_codes:?}");

    let doc_outcome = report.table(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS).unwrap();
    assert_eq!(doc_outcome.imported, 1);
    assert_eq!(doc_outcome.skipped, 2);
    let doc_codes: Vec<&str> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS)
        .map(|f| f.code.as_str())
        .collect();
    assert!(doc_codes.contains(&"blob_copy_unconfigured"), "{doc_codes:?}");
    assert!(doc_codes.contains(&"duplicate_document"), "{doc_codes:?}");
    assert!(doc_codes.contains(&"missing_policy"), "{doc_codes:?}");
}
