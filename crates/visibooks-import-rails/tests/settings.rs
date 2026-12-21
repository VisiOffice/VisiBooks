//! Integration tests for importing Rails `books_settings` into VisiBooks
//! `company_settings` and `inbox_tokens`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::settings::AccountingBasis;
use visibooks_domain::stripe_connect::AcceptedPaymentMethod;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};
use visibooks_store::{Store, import, settings as store_settings, stripe_connect as store_stripe_connect};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(5000);

fn next_rails_id() -> i64 {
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
            let name = format!("vbimpset_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_settings (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            default_basis varchar NOT NULL DEFAULT 'accrual',
            books_kept_elsewhere boolean NOT NULL DEFAULT false,
            ai_enabled boolean NOT NULL DEFAULT false,
            ai_categorization_enabled boolean NOT NULL DEFAULT false,
            ai_narratives_enabled boolean NOT NULL DEFAULT false,
            agents_paused_at timestamp,
            agents_paused_by_id bigint,
            segmentation_enabled boolean NOT NULL DEFAULT false,
            require_full_classification boolean NOT NULL DEFAULT false,
            ledger_start_date date,
            stripe_connect_account_id varchar,
            stripe_connect_onboarded_at timestamp,
            online_payments_enabled boolean NOT NULL DEFAULT false,
            accepted_payment_methods jsonb NOT NULL DEFAULT '[\"card\"]'::jsonb,
            inbox_token text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

async fn insert_team_and_admin(pool: &PgPool, team_id: i64, user_id: i64, membership_id: i64, name: &str) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(name)
    .bind(format!("team-{team_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Admin User', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("admin-{user_id}@example.test"))
    .bind(format!("user-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, NULL, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

fn opts(db: &TestDb, rails_company_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id,
        dry_run,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_company_settings_and_plaintext_inbox_token_idempotently() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let user_id = next_rails_id();
    let membership_id = next_rails_id();
    let settings_id = next_rails_id();
    insert_team_and_admin(&db.pool, team_id, user_id, membership_id, "Settings Import Co").await;

    let paused_at = Utc.with_ymd_and_hms(2026, 5, 1, 8, 0, 0).unwrap();
    let start_date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let ts = fixed_now().naive_utc();
    let token_v1 = format!("plain-token-{team_id}-v1");

    sqlx::query(
        "INSERT INTO rails.books_settings (
             id, owner_type, owner_id, default_basis, books_kept_elsewhere,
             ai_enabled, ai_categorization_enabled, ai_narratives_enabled,
             agents_paused_at, agents_paused_by_id,
             segmentation_enabled, require_full_classification,
             ledger_start_date, inbox_token, created_at, updated_at
         )
         VALUES ($1, 'Team', $2, 'cash', true, true, false, true, $3, $4, true, true, $5, $6, $7, $7)",
    )
    .bind(settings_id)
    .bind(team_id)
    .bind(paused_at.naive_utc())
    .bind(user_id)
    .bind(start_date)
    .bind(&token_v1)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let first = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(first.table("books_settings").unwrap().imported, 1);
    assert_eq!(first.table("books_settings").unwrap().flagged, 0);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let person_id = import::lookup_id(&mut tx, first.company_id, "users", user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        import::lookup_id(&mut tx, first.company_id, "books_settings", settings_id)
            .await
            .unwrap(),
        Some(first.company_id)
    );
    let imported = store_settings::get(&mut tx, first.company_id)
        .await
        .unwrap()
        .expect("settings row imported");
    assert_eq!(imported.default_basis, AccountingBasis::Cash);
    assert!(imported.books_kept_elsewhere);
    assert!(imported.ai_enabled);
    assert!(!imported.ai_categorization_enabled);
    assert!(imported.ai_narratives_enabled);
    assert!(imported.agents_paused);
    assert_eq!(imported.agents_paused_by, Some(person_id));
    assert_eq!(imported.agents_paused_at, Some(paused_at));
    assert!(imported.segmentation_enabled);
    assert!(imported.require_full_classification);
    assert_eq!(imported.ledger_start_date, Some(start_date));
    tx.rollback().await.unwrap();

    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &token_v1)
            .await
            .unwrap(),
        Some(first.company_id)
    );
    unscoped.rollback().await.unwrap();

    // Unchanged rerun is idempotent.
    let second = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(second.table("books_settings").unwrap().imported, 0);
    assert_eq!(second.table("books_settings").unwrap().updated, 0);
    assert_eq!(second.table("books_settings").unwrap().skipped, 1);

    // Mutate Rails settings and rotate plaintext inbox_token; rerun updates cleanly.
    let token_v2 = format!("plain-token-{team_id}-v2");
    sqlx::query(
        "UPDATE rails.books_settings
         SET default_basis = 'accrual', agents_paused_at = NULL, agents_paused_by_id = NULL, inbox_token = $2
         WHERE id = $1",
    )
    .bind(settings_id)
    .bind(&token_v2)
    .execute(&db.pool)
    .await
    .unwrap();

    let third = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(third.table("books_settings").unwrap().updated, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let updated = store_settings::get(&mut tx, first.company_id).await.unwrap().unwrap();
    assert_eq!(updated.default_basis, AccountingBasis::Accrual);
    assert!(!updated.agents_paused);
    assert_eq!(updated.agents_paused_by, None);
    assert_eq!(updated.agents_paused_at, None);
    tx.rollback().await.unwrap();

    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &token_v1)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &token_v2)
            .await
            .unwrap(),
        Some(first.company_id)
    );
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn flags_invalid_basis_missing_paused_by_and_encrypted_inbox_token() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let user_id = next_rails_id();
    let membership_id = next_rails_id();
    let missing_user_id = next_rails_id();
    let settings_id = next_rails_id();
    insert_team_and_admin(&db.pool, team_id, user_id, membership_id, "Flagged Settings Co").await;

    let paused_at = Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap();
    let ts = fixed_now().naive_utc();
    let rails_encrypted_token = r#"{"p":"ciphertext==","h":{"iv":"abc==","at":"def=="}}"#;

    sqlx::query(
        "INSERT INTO rails.books_settings (
             id, owner_type, owner_id, default_basis,
             agents_paused_at, agents_paused_by_id,
             inbox_token, created_at, updated_at
         )
         VALUES ($1, 'Team', $2, 'hybrid', $3, $4, $5, $6, $6)",
    )
    .bind(settings_id)
    .bind(team_id)
    .bind(paused_at.naive_utc())
    .bind(missing_user_id)
    .bind(rails_encrypted_token)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let report = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(report.table("books_settings").unwrap().imported, 1);

    let codes: Vec<&str> = report.flagged.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"invalid_default_basis_defaulted"), "{codes:?}");
    assert!(codes.contains(&"missing_agents_paused_by"), "{codes:?}");
    assert!(codes.contains(&"encrypted_inbox_token_not_imported"), "{codes:?}");

    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let imported = store_settings::get(&mut tx, report.company_id).await.unwrap().unwrap();
    assert_eq!(imported.default_basis, AccountingBasis::Accrual);
    assert!(imported.agents_paused);
    assert_eq!(imported.agents_paused_by, None);
    assert_eq!(imported.agents_paused_at, Some(paused_at));
    assert!(
        store_settings::active_inbox_token(&mut tx, report.company_id)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn dry_run_and_missing_settings_row_behave_cleanly() {
    let Some(db) = setup_db().await else { return };

    // Team with no books_settings row imports cleanly with 0 settings rows.
    let empty_team = next_rails_id();
    insert_team_and_admin(&db.pool, empty_team, next_rails_id(), next_rails_id(), "No Settings Co").await;
    let rep_empty = run_import(&opts(&db, empty_team, false)).await.unwrap();
    assert_eq!(rep_empty.table("books_settings").unwrap().imported, 0);
    assert_eq!(rep_empty.table("books_settings").unwrap().flagged, 0);

    // Dry run reports imported=1 without persisting settings or inbox tokens.
    let dry_team = next_rails_id();
    insert_team_and_admin(&db.pool, dry_team, next_rails_id(), next_rails_id(), "Dry Settings Co").await;
    let dry_token = format!("dry-token-{dry_team}");
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, default_basis, inbox_token, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'cash', $3, $4, $4)",
    )
    .bind(next_rails_id())
    .bind(dry_team)
    .bind(&dry_token)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let rep_dry = run_import(&opts(&db, dry_team, true)).await.unwrap();
    assert!(rep_dry.dry_run);
    assert_eq!(rep_dry.table("books_settings").unwrap().imported, 1);

    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &dry_token)
            .await
            .unwrap(),
        None
    );
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn duplicate_inbox_token_across_companies_is_flagged_without_aborting() {
    let Some(db) = setup_db().await else { return };

    let team_a = next_rails_id();
    let team_b = next_rails_id();
    insert_team_and_admin(&db.pool, team_a, next_rails_id(), next_rails_id(), "Token Co A").await;
    insert_team_and_admin(&db.pool, team_b, next_rails_id(), next_rails_id(), "Token Co B").await;

    let shared_token = format!("shared-inbox-token-{team_a}");
    let ts = fixed_now().naive_utc();
    for tid in [team_a, team_b] {
        sqlx::query(
            "INSERT INTO rails.books_settings (id, owner_type, owner_id, default_basis, inbox_token, created_at, updated_at)
             VALUES ($1, 'Team', $2, 'cash', $3, $4, $4)",
        )
        .bind(next_rails_id())
        .bind(tid)
        .bind(&shared_token)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let rep_a = run_import(&opts(&db, team_a, false)).await.unwrap();
    assert_eq!(rep_a.table("books_settings").unwrap().flagged, 0);

    let rep_b = run_import(&opts(&db, team_b, false)).await.unwrap();
    assert_eq!(rep_b.table("books_settings").unwrap().imported, 1);
    assert!(
        rep_b.flagged.iter().any(|f| f.code == "duplicate_inbox_token"),
        "{:?}",
        rep_b.flagged
    );

    // Company B's settings still imported, while the token stays owned by Company A.
    let mut tx_b = db.store.begin(rep_b.company_id).await.unwrap();
    let s_b = store_settings::get(&mut tx_b, rep_b.company_id).await.unwrap().unwrap();
    assert_eq!(s_b.default_basis, AccountingBasis::Cash);
    assert!(
        store_settings::active_inbox_token(&mut tx_b, rep_b.company_id)
            .await
            .unwrap()
            .is_none()
    );
    tx_b.rollback().await.unwrap();

    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_settings::company_for_inbox_token(&mut unscoped, &shared_token)
            .await
            .unwrap(),
        Some(rep_a.company_id)
    );
    unscoped.rollback().await.unwrap();
}

#[tokio::test]
async fn imports_stripe_connect_settings_idempotently_and_flags_bad_rows() {
    let Some(db) = setup_db().await else { return };

    let team_ok = next_rails_id();
    let team_dup = next_rails_id();
    let team_bad = next_rails_id();
    for (tid, name) in [
        (team_ok, "Stripe Import OK Co"),
        (team_dup, "Stripe Import Dup Co"),
        (team_bad, "Stripe Import Bad Co"),
    ] {
        insert_team_and_admin(&db.pool, tid, next_rails_id(), next_rails_id(), name).await;
    }

    let onboarded_at = Utc.with_ymd_and_hms(2026, 4, 20, 15, 30, 0).unwrap();
    let ts = fixed_now().naive_utc();
    let acct_id = format!("acct_rails_import_{team_ok}");

    // 1. Valid connected company with card + ach enabled.
    let ok_settings_id = next_rails_id();
    sqlx::query(
        "INSERT INTO rails.books_settings (
             id, owner_type, owner_id, default_basis,
             stripe_connect_account_id, stripe_connect_onboarded_at,
             online_payments_enabled, accepted_payment_methods,
             created_at, updated_at
         )
         VALUES ($1, 'Team', $2, 'accrual', $3, $4, true, '[\"ach\", \"card\"]'::jsonb, $5, $5)",
    )
    .bind(ok_settings_id)
    .bind(team_ok)
    .bind(&acct_id)
    .bind(onboarded_at.naive_utc())
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let first = run_import(&opts(&db, team_ok, false)).await.unwrap();
    assert_eq!(first.table("books_settings").unwrap().imported, 1);
    assert_eq!(first.table("books_settings").unwrap().flagged, 0);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let s = store_settings::get(&mut tx, first.company_id).await.unwrap().unwrap();
    assert_eq!(s.stripe_connect_account_id.as_deref(), Some(acct_id.as_str()));
    assert_eq!(s.stripe_connect_onboarded_at, Some(onboarded_at));
    assert!(s.online_payments_enabled);
    assert_eq!(
        s.accepted_payment_methods,
        vec![AcceptedPaymentMethod::Card, AcceptedPaymentMethod::Ach]
    );
    tx.rollback().await.unwrap();

    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    assert_eq!(
        store_stripe_connect::company_for_account_id(&mut unscoped, &acct_id)
            .await
            .unwrap(),
        Some(first.company_id)
    );
    unscoped.rollback().await.unwrap();

    // Idempotent second run -> skipped (unchanged).
    let second = run_import(&opts(&db, team_ok, false)).await.unwrap();
    assert_eq!(second.table("books_settings").unwrap().skipped, 1);

    // Updating online_payments_enabled & methods -> updated on re-import.
    sqlx::query(
        "UPDATE rails.books_settings
         SET online_payments_enabled = false, accepted_payment_methods = '[\"ach\"]'::jsonb
         WHERE id = $1",
    )
    .bind(ok_settings_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let third = run_import(&opts(&db, team_ok, false)).await.unwrap();
    assert_eq!(third.table("books_settings").unwrap().updated, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let s = store_settings::get(&mut tx, first.company_id).await.unwrap().unwrap();
    assert!(!s.online_payments_enabled);
    assert_eq!(s.accepted_payment_methods, vec![AcceptedPaymentMethod::Ach]);
    tx.rollback().await.unwrap();

    // 2. Duplicate stripe_connect_account_id across companies -> flagged without aborting.
    sqlx::query(
        "INSERT INTO rails.books_settings (
             id, owner_type, owner_id, default_basis,
             stripe_connect_account_id, stripe_connect_onboarded_at,
             online_payments_enabled, accepted_payment_methods,
             created_at, updated_at
         )
         VALUES ($1, 'Team', $2, 'cash', $3, $4, true, '[\"card\"]'::jsonb, $5, $5)",
    )
    .bind(next_rails_id())
    .bind(team_dup)
    .bind(&acct_id)
    .bind(onboarded_at.naive_utc())
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let dup_rep = run_import(&opts(&db, team_dup, false)).await.unwrap();
    assert_eq!(dup_rep.table("books_settings").unwrap().imported, 1);
    assert!(
        dup_rep
            .flagged
            .iter()
            .any(|f| f.code == "duplicate_stripe_connect_account_id"),
        "{:?}",
        dup_rep.flagged
    );
    let mut tx = db.store.begin(dup_rep.company_id).await.unwrap();
    let s_dup = store_settings::get(&mut tx, dup_rep.company_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s_dup.stripe_connect_account_id, None);
    assert_eq!(s_dup.stripe_connect_onboarded_at, None);
    assert!(!s_dup.online_payments_enabled);
    tx.rollback().await.unwrap();

    // 3. Dangling onboarded_at, online_payments_enabled without account, and invalid methods -> flagged & repaired.
    sqlx::query(
        "INSERT INTO rails.books_settings (
             id, owner_type, owner_id, default_basis,
             stripe_connect_account_id, stripe_connect_onboarded_at,
             online_payments_enabled, accepted_payment_methods,
             created_at, updated_at
         )
         VALUES ($1, 'Team', $2, 'accrual', NULL, $3, true, '[\"bogus\"]'::jsonb, $4, $4)",
    )
    .bind(next_rails_id())
    .bind(team_bad)
    .bind(onboarded_at.naive_utc())
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let bad_rep = run_import(&opts(&db, team_bad, false)).await.unwrap();
    assert_eq!(bad_rep.table("books_settings").unwrap().imported, 1);
    for expected_code in [
        "dangling_stripe_connect_onboarded_at",
        "online_payments_without_stripe_account",
        "invalid_accepted_payment_methods",
    ] {
        assert!(
            bad_rep.flagged.iter().any(|f| f.code == expected_code),
            "missing {expected_code} in {:?}",
            bad_rep.flagged
        );
    }
    let mut tx = db.store.begin(bad_rep.company_id).await.unwrap();
    let s_bad = store_settings::get(&mut tx, bad_rep.company_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s_bad.stripe_connect_account_id, None);
    assert_eq!(s_bad.stripe_connect_onboarded_at, None);
    assert!(!s_bad.online_payments_enabled);
    assert_eq!(s_bad.accepted_payment_methods, vec![AcceptedPaymentMethod::Card]);
    tx.rollback().await.unwrap();
}
