//! Integration tests for importing Rails `books_merchant_mappings` via
//! `visibooks-import-rails`, verifying:
//! - mapping `contact_id`, `default_account_id`, `created_by_user_id`, and
//!   `last_override_user_id` through `import_id_map`,
//! - preserving `use_count`, `override_count`, `confidence_score`, and all
//!   timestamps (`last_used_at`, `last_override_at`, `last_auto_applied_at`),
//! - flagging invalid/conflicting rows (blank name, negative counters,
//!   out-of-range confidence, duplicate normalized name after trim) and
//!   clearing unmapped references without aborting the batch,
//! - dry-run rollback, idempotent re-run, and incremental updates.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_import_rails::importers::merchant_mappings::RAILS_TABLE_MERCHANT_MAPPINGS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::events::ActorKind;
use visibooks_store::{Store, import, merchant_mappings};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_merch_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_merchant_mappings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            normalized_merchant_name varchar NOT NULL,
            contact_id bigint,
            default_account_id bigint,
            use_count integer NOT NULL DEFAULT 1,
            override_count integer NOT NULL DEFAULT 0,
            confidence_score numeric(3, 1) NOT NULL DEFAULT 1.0,
            last_used_at timestamp,
            last_override_at timestamp,
            last_auto_applied_at timestamp,
            created_by_user_id bigint,
            last_override_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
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

#[tokio::test]
async fn imports_merchant_mappings_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let acct_id = next_id();
    let contact_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, 'Acme LLC', $2, $3, $3), ($4, 'Other Co', $5, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("acme-{team_id}"))
    .bind(now)
    .bind(other_team_id)
    .bind(format!("other-{other_team_id}"))
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Alice Admin', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("alice-{user_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts (id, owner_type, owner_id, number, name, account_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '5100', 'Cloud Hosting', 4, 0, true, $3, $3)",
    )
    .bind(acct_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'AWS', 1, $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    let good_id = next_id();
    let contactless_id = next_id();
    let unmapped_refs_id = next_id();
    let dup_name_id = next_id();
    let blank_name_id = next_id();
    let neg_use_id = next_id();
    let bad_conf_id = next_id();
    let other_team_mapping_id = next_id();

    let last_used = Utc.with_ymd_and_hms(2026, 9, 25, 10, 0, 0).unwrap().naive_utc();
    let last_override = Utc.with_ymd_and_hms(2026, 9, 20, 8, 30, 0).unwrap().naive_utc();
    let last_auto = Utc.with_ymd_and_hms(2026, 9, 24, 9, 0, 0).unwrap().naive_utc();

    // 1. Complete valid mapping with all timestamps and user links.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, contact_id, default_account_id,
             use_count, override_count, confidence_score,
             last_used_at, last_override_at, last_auto_applied_at,
             created_by_user_id, last_override_user_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'AMAZON WEB SERVICES', $3, $4,
                 12, 1, 0.9, $5, $6, $7, $8, $8, $9, $9)",
    )
    .bind(good_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(acct_id)
    .bind(last_used)
    .bind(last_override)
    .bind(last_auto)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Contact-less mapping (category only).
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, contact_id, default_account_id,
             use_count, override_count, confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'COSTCO WHSE', NULL, $3, 3, 0, 1.0, $4, $4)",
    )
    .bind(contactless_id)
    .bind(team_id)
    .bind(acct_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. References unmapped contact, account, and users -> imported with those cleared & flagged.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, contact_id, default_account_id,
             use_count, override_count, confidence_score,
             created_by_user_id, last_override_user_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'MYSTERY SHOP', 999991, 999992, 1, 0, 1.0, 999993, 999994, $3, $3)",
    )
    .bind(unmapped_refs_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Duplicate normalized_merchant_name (after trim) -> skipped & flagged.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, use_count, override_count,
             confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, '  AMAZON WEB SERVICES  ', 1, 0, 1.0, $3, $3)",
    )
    .bind(dup_name_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Blank name -> skipped & flagged.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, use_count, override_count,
             confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, '   ', 1, 0, 1.0, $3, $3)",
    )
    .bind(blank_name_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 6. Negative use_count -> skipped & flagged.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, use_count, override_count,
             confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'NEG USE', -1, 0, 1.0, $3, $3)",
    )
    .bind(neg_use_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 7. Out-of-range confidence_score -> skipped & flagged.
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, use_count, override_count,
             confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'BAD CONF', 1, 0, 1.5, $3, $3)",
    )
    .bind(bad_conf_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 8. Another team's mapping (must not be imported for `team_id`).
    sqlx::query(
        "INSERT INTO rails.books_merchant_mappings
            (id, owner_type, owner_id, normalized_merchant_name, use_count, override_count,
             confidence_score, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'OTHER TEAM VENDOR', 5, 0, 1.0, $3, $3)",
    )
    .bind(other_team_mapping_id)
    .bind(other_team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls back completely.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_tbl = dry.table(RAILS_TABLE_MERCHANT_MAPPINGS).unwrap();
    assert_eq!(dry_tbl.imported, 3);
    assert_eq!(dry_tbl.skipped, 4);

    // Live import.
    let live = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = live.company_id;
    let tbl = live.table(RAILS_TABLE_MERCHANT_MAPPINGS).unwrap();
    assert_eq!(tbl.imported, 3);
    assert_eq!(tbl.updated, 0);
    assert_eq!(tbl.skipped, 4);

    let has_flag = |report: &visibooks_import_rails::ImportReport, rails_id: i64, code: &str| {
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_MERCHANT_MAPPINGS && f.rails_id == rails_id && f.code == code)
    };
    assert!(has_flag(&live, unmapped_refs_id, "missing_contact"));
    assert!(has_flag(&live, unmapped_refs_id, "missing_default_account"));
    assert!(has_flag(&live, unmapped_refs_id, "unmapped_actor"));
    assert!(has_flag(&live, dup_name_id, "duplicate_merchant_name"));
    assert!(has_flag(&live, blank_name_id, "missing_merchant_name"));
    assert!(has_flag(&live, neg_use_id, "negative_use_count"));
    assert!(has_flag(&live, bad_conf_id, "invalid_confidence_score"));

    // Verify stored rows inside RLS-scoped transaction.
    {
        let mut tx = db.store.begin(company_id).await.unwrap();
        let all = merchant_mappings::list(&mut tx).await.unwrap();
        assert_eq!(all.len(), 3);

        let aws_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_MERCHANT_MAPPINGS, good_id)
            .await
            .unwrap()
            .expect("good mapping recorded in import_id_map");
        let aws = merchant_mappings::get_by_id(&mut tx, aws_uuid).await.unwrap().unwrap();
        assert_eq!(aws.normalized_merchant_name, "AMAZON WEB SERVICES");
        assert_eq!(aws.contact_name.as_deref(), Some("AWS"));
        assert_eq!(aws.default_account_name.as_deref(), Some("Cloud Hosting"));
        assert_eq!(aws.use_count, 12);
        assert_eq!(aws.override_count, 1);
        assert!((aws.confidence_score - 0.9).abs() < 1e-9);
        assert_eq!(
            aws.last_used_at,
            Some(DateTime::<Utc>::from_naive_utc_and_offset(last_used, Utc))
        );
        assert_eq!(
            aws.last_override_at,
            Some(DateTime::<Utc>::from_naive_utc_and_offset(last_override, Utc))
        );
        assert_eq!(
            aws.last_auto_applied_at,
            Some(DateTime::<Utc>::from_naive_utc_and_offset(last_auto, Utc))
        );
        assert_eq!(aws.created_by_kind, Some(ActorKind::Person));
        assert_eq!(aws.created_by_name.as_deref(), Some("Alice Admin"));
        assert_eq!(aws.last_override_by_kind, Some(ActorKind::Person));
        assert_eq!(aws.last_override_by_name.as_deref(), Some("Alice Admin"));
        assert!(aws.auto_apply_eligible());

        let costco = merchant_mappings::get_by_normalized_name(&mut tx, "COSTCO WHSE")
            .await
            .unwrap()
            .unwrap();
        assert!(costco.contact_id.is_none());
        assert_eq!(costco.default_account_name.as_deref(), Some("Cloud Hosting"));
        assert_eq!(costco.use_count, 3);
        assert!(costco.auto_apply_eligible());

        let mystery = merchant_mappings::get_by_normalized_name(&mut tx, "MYSTERY SHOP")
            .await
            .unwrap()
            .unwrap();
        assert!(mystery.contact_id.is_none());
        assert!(mystery.default_account_id.is_none());
        assert!(mystery.created_by_kind.is_none());
        assert!(mystery.last_override_by_kind.is_none());
    }

    // Re-running import is idempotent (0 imported, 0 updated, 7 skipped = 3 unchanged + 4 invalid).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let rerun_tbl = rerun.table(RAILS_TABLE_MERCHANT_MAPPINGS).unwrap();
    assert_eq!(rerun_tbl.imported, 0);
    assert_eq!(rerun_tbl.updated, 0);
    assert_eq!(rerun_tbl.skipped, 7);

    // Updating a Rails row propagates cleanly on next import.
    sqlx::query("UPDATE rails.books_merchant_mappings SET use_count = 20, confidence_score = 1.0 WHERE id = $1")
        .bind(good_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let updated_run = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let updated_tbl = updated_run.table(RAILS_TABLE_MERCHANT_MAPPINGS).unwrap();
    assert_eq!(updated_tbl.imported, 0);
    assert_eq!(updated_tbl.updated, 1);
    assert_eq!(updated_tbl.skipped, 6);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let aws = merchant_mappings::get_by_normalized_name(&mut tx, "AMAZON WEB SERVICES")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(aws.use_count, 20);
    assert!((aws.confidence_score - 1.0).abs() < 1e-9);
}
