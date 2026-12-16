//! Integration tests for importing Rails `books_categorization_rules` and
//! `books_rule_versions` (`Books::CategorizationRule`) via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sqlx::{PgPool, Row};
use visibooks_domain::Cents;
use visibooks_domain::rule::{AmountMatch, RAILS_RULE_TYPE_CATEGORIZATION, RuleAction};
use visibooks_import_rails::importers::rules::{
    RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT, RAILS_TABLE_CATEGORIZATION_RULES,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, bank_transactions, rules};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimprul_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            closed_at timestamp,
            closed_by_user_id bigint,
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
            csv_upload_id bigint,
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
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_imported_transactions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            connection_id bigint NOT NULL,
            feed_account_id bigint NOT NULL,
            external_id varchar NOT NULL,
            posted_on date NOT NULL,
            description text,
            amount_minor bigint NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            raw_payload jsonb NOT NULL DEFAULT '{}'::jsonb,
            memo text,
            contact_id bigint,
            journal_entry_id bigint,
            batch_ref varchar,
            status integer NOT NULL DEFAULT 0,
            resolution_type varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_transaction_postings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            imported_transaction_id bigint NOT NULL,
            journal_entry_id bigint NOT NULL,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_type varchar,
            created_by_id bigint,
            ended_by_type varchar,
            ended_by_id bigint,
            ended_at timestamp,
            end_reason text,
            mutation_decision_id bigint,
            rule_type varchar,
            rule_id bigint,
            rule_version integer,
            rule_version_id bigint,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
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
        "CREATE TABLE IF NOT EXISTS rails.books_rule_versions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            rule_type varchar NOT NULL,
            rule_id bigint NOT NULL,
            version_number integer NOT NULL,
            definition_sha256 varchar NOT NULL,
            snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
            source varchar NOT NULL,
            created_by_user_id bigint,
            created_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_categorization_rules_versions_preserving_digests_and_posting_links() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();
    let naive_now = now.naive_utc();

    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let bank_acct_id = next_id();
    let exp_acct_id = next_id();
    let contact_id = next_id();
    let conn_id = next_id();
    let feed_id = next_id();
    let period_id = next_id();
    let je_id = next_id();
    let txn_id = next_id();
    let posting_id = next_id();

    let rule_cat_id = next_id();
    let rule_ign_id = next_id();
    let rule_bad_assign_id = next_id();
    let rule_bad_missing_acct_id = next_id();

    let rv1_id = next_id();
    let rv2_id = next_id();
    let rv_bad_sha_id = next_id();
    let rv_orphan_id = next_id();

    let sha_v1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_v2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Rules Import Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("rules-import-{team_id}"))
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Ada', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("ada-{user_id}@example.test"))
    .bind(format!("ada-{user_id}"))
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 2, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES
           ($1, 'Team', $3, '1010', 'Checking', 0, 'bank', 0, true, $4, $4),
           ($2, 'Team', $3, '5010', 'Software', 4, NULL, 0, true, $4, $4)",
    )
    .bind(bank_acct_id)
    .bind(exp_acct_id)
    .bind(team_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'AWS Inc', 1, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_connections (id, owner_type, owner_id, provider, name, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 3, 'CSV Feed', 0, $3, $3)",
    )
    .bind(conn_id)
    .bind(team_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_feed_accounts (id, connection_id, account_id, external_account_id, name, kind, created_at, updated_at)
         VALUES ($1, $2, $3, 'csv-1', 'Main Checking', 0, $4, $4)",
    )
    .bind(feed_id)
    .bind(conn_id)
    .bind(bank_acct_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'September 2026', '2026-09-01', '2026-09-30', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (id, owner_type, owner_id, period_id, entry_date, memo, status, source, entry_type, created_by_user_id, posted_at, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-09-10', 'AWS charge', 1, 2, 0, $4, $5, $5, $5)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(user_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
         VALUES
           ($1, $3, $4, 12500, 0, 1, $6, $6),
           ($2, $3, $5, 0, 12500, 2, $6, $6)",
    )
    .bind(next_id())
    .bind(next_id())
    .bind(je_id)
    .bind(exp_acct_id)
    .bind(bank_acct_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Good categorize rule (between bounds), good ignore rule (equals), plus 2 bad rules to flag/skip.
    sqlx::query(
        "INSERT INTO rails.books_categorization_rules (
             id, owner_type, owner_id, name, description_pattern, action, amount_match,
             amount_value_minor, amount_max_minor, category_account_id, feed_account_id, contact_id,
             active, auto_apply, applied_count, created_at, updated_at
         ) VALUES
           ($1, 'Team', $5, 'AWS Software', 'AWS', 0, 2, 1000, 50000, $6, $7, $8, true, true, 7, $9, $9),
           ($2, 'Team', $5, 'Ignore Test', 'TEST HOLD', 1, 1, 100, NULL, NULL, NULL, NULL, false, false, 3, $9, $9),
           ($3, 'Team', $5, 'Bad Assign', 'ASSIGN', 2, 0, NULL, NULL, NULL, NULL, NULL, true, false, 0, $9, $9),
           ($4, 'Team', $5, 'Missing Acct', 'BROKEN', 0, 0, NULL, NULL, 9999999, NULL, NULL, true, false, 0, $9, $9)",
    )
    .bind(rule_cat_id)
    .bind(rule_ign_id)
    .bind(rule_bad_assign_id)
    .bind(rule_bad_missing_acct_id)
    .bind(team_id)
    .bind(exp_acct_id)
    .bind(feed_id)
    .bind(contact_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Two valid rule versions + 1 bad sha + 1 orphan version.
    sqlx::query(
        "INSERT INTO rails.books_rule_versions (
             id, owner_type, owner_id, rule_type, rule_id, version_number,
             definition_sha256, snapshot, evidence, source, created_by_user_id, created_at
         ) VALUES
           ($1, 'Team', $5, $6, $7, 1, $8, $9, '{}'::jsonb, 'books_api', $10, $11),
           ($2, 'Team', $5, $6, $7, 2, $12, $13, '{\"proposal_id\": 42}'::jsonb, 'agent_approval', $10, $11),
           ($3, 'Team', $5, $6, $7, 3, 'not-a-sha', '{}'::jsonb, '{}'::jsonb, 'books_api', $10, $11),
           ($4, 'Team', $5, $6, 8888888, 1, $8, '{}'::jsonb, '{}'::jsonb, 'books_api', $10, $11)",
    )
    .bind(rv1_id)
    .bind(rv2_id)
    .bind(rv_bad_sha_id)
    .bind(rv_orphan_id)
    .bind(team_id)
    .bind(RAILS_RULE_TYPE_CATEGORIZATION)
    .bind(rule_cat_id)
    .bind(sha_v1)
    .bind(json!({
        "name": "AWS Software v1",
        "category_account_id": exp_acct_id,
        "feed_account_id": feed_id,
        "contact_id": contact_id
    }))
    .bind(user_id)
    .bind(naive_now)
    .bind(sha_v2)
    .bind(json!({
        "name": "AWS Software",
        "category_account_id": exp_acct_id,
        "feed_account_id": feed_id,
        "contact_id": contact_id
    }))
    .execute(&db.pool)
    .await
    .unwrap();

    // Imported transaction + posting referencing the categorization rule & version 2.
    sqlx::query(
        "INSERT INTO rails.books_imported_transactions (
             id, owner_type, owner_id, connection_id, feed_account_id, external_id,
             posted_on, description, amount_minor, status, journal_entry_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'aws-1', '2026-09-10', 'AWS charge', -12500, 1, $5, $6, $6)",
    )
    .bind(txn_id)
    .bind(team_id)
    .bind(conn_id)
    .bind(feed_id)
    .bind(je_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_transaction_postings (
             id, owner_type, owner_id, imported_transaction_id, journal_entry_id,
             lifecycle_status, created_by_type, created_by_id,
             rule_type, rule_id, rule_version, rule_version_id, evidence, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 0, 'User', $5, $6, $7, 2, $8, '{}'::jsonb, $9, $9)",
    )
    .bind(posting_id)
    .bind(team_id)
    .bind(txn_id)
    .bind(je_id)
    .bind(user_id)
    .bind(RAILS_RULE_TYPE_CATEGORIZATION)
    .bind(rule_cat_id)
    .bind(rv2_id)
    .bind(naive_now)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        issuer: DEFAULT_ISSUER.to_owned(),
        rails_schema: Some("rails".to_owned()),
        dry_run: false,
        now,
    };

    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import succeeds");

    let rules_tbl = report.table(RAILS_TABLE_CATEGORIZATION_RULES).unwrap();
    assert_eq!(rules_tbl.imported, 2);
    assert_eq!(rules_tbl.skipped, 2);
    assert_eq!(rules_tbl.flagged, 2);

    let rv_tbl = report.table(RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT).unwrap();
    assert_eq!(rv_tbl.imported, 2);
    assert_eq!(rv_tbl.skipped, 2);
    assert_eq!(rv_tbl.flagged, 2);

    // Inspect imported rules, versions (with recorded digests preserved), and posting link!
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let all_rules = rules::list(&mut tx, &rules::ListRulesFilter::default()).await.unwrap();
    assert_eq!(all_rules.len(), 2);

    let aws_rule = all_rules.iter().find(|r| r.name == "AWS Software").unwrap();
    assert_eq!(aws_rule.rule_action, RuleAction::Categorize);
    assert_eq!(aws_rule.amount_match, AmountMatch::Between);
    assert_eq!(aws_rule.amount_value_cents, Some(Cents(1000)));
    assert_eq!(aws_rule.amount_max_cents, Some(Cents(50000)));
    assert_eq!(aws_rule.applied_count, 7);
    assert!(aws_rule.active);
    assert!(aws_rule.auto_apply);
    assert_eq!(aws_rule.rule_version, Some(2));
    assert!(aws_rule.category_account_id.is_some());
    assert!(aws_rule.feed_account_id.is_some());
    assert!(aws_rule.contact_id.is_some());

    let versions = rules::list_versions(&mut tx, aws_rule.id).await.unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].version_number, 2);
    // Rails digest preserved exactly as recorded (lowercased), NOT recomputed!
    assert_eq!(versions[0].definition_sha256, sha_v2.to_ascii_lowercase());
    assert_eq!(versions[0].source, "agent_approval");
    assert_eq!(
        versions[0].snapshot["category_account_id"].as_str(),
        Some(aws_rule.category_account_id.unwrap().to_string().as_str())
    );
    assert_eq!(versions[1].version_number, 1);
    assert_eq!(versions[1].definition_sha256, sha_v1);
    assert_eq!(aws_rule.current_rule_version_id, Some(versions[0].id));

    let ign_rule = all_rules.iter().find(|r| r.name == "Ignore Test").unwrap();
    assert_eq!(ign_rule.rule_action, RuleAction::Ignore);
    assert_eq!(ign_rule.amount_match, AmountMatch::Equals);
    assert_eq!(ign_rule.amount_value_cents, Some(Cents(100)));
    assert!(!ign_rule.active);
    assert!(!ign_rule.auto_apply);

    // Transaction posting linked both rule_id AND rule_version_id!
    let imported_txn_uuid: uuid::Uuid = sqlx::query("SELECT id FROM imported_transactions LIMIT 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("id");
    let postings = bank_transactions::list_postings_for_transaction(&mut tx, imported_txn_uuid)
        .await
        .unwrap();
    assert_eq!(postings.len(), 1);
    assert_eq!(postings[0].rule_id, Some(aws_rule.id));
    assert_eq!(postings[0].rule_version, Some(2));
    assert_eq!(postings[0].rule_version_id, Some(versions[0].id));
    tx.rollback().await.unwrap();

    // Idempotent re-run: 0 inserted, 0 updated.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("re-import succeeds");
    let rerun_rules = rerun.table(RAILS_TABLE_CATEGORIZATION_RULES).unwrap();
    assert_eq!(rerun_rules.imported, 0);
    assert_eq!(rerun_rules.updated, 0);
    let rerun_rv = rerun.table(RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT).unwrap();
    assert_eq!(rerun_rv.imported, 0);
    assert_eq!(rerun_rv.updated, 0);
}
