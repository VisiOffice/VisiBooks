//! Integration tests for importing Rails `books_business_contexts` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;
use visibooks_domain::business_context::{AnswerSource, BusinessContextStatus, MemoryScope};
use visibooks_import_rails::importers::agent_keys::RAILS_TABLE_API_KEYS;
use visibooks_import_rails::importers::business_contexts::RAILS_TABLE_BUSINESS_CONTEXTS;
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, business_contexts, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(70_000);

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
            let name = format!("vbimpbc_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.api_keys (
            id bigint PRIMARY KEY,
            user_id bigint NOT NULL,
            name varchar NOT NULL,
            key_prefix varchar NOT NULL,
            key_digest varchar NOT NULL UNIQUE,
            scopes jsonb DEFAULT '[]'::jsonb,
            books_owner_type varchar,
            books_owner_id bigint,
            expires_at timestamp,
            paused_at timestamp,
            paused_by_id bigint,
            revoked_at timestamp,
            revoked_by_id bigint,
            last_used_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_business_contexts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            api_key_id bigint,
            answered_by_user_id bigint,
            context_key varchar NOT NULL,
            title varchar,
            question text NOT NULL,
            why_it_matters text,
            options jsonb NOT NULL DEFAULT '[]'::jsonb,
            resources jsonb NOT NULL DEFAULT '[]'::jsonb,
            answer text,
            status integer NOT NULL DEFAULT 0,
            memory_scope integer,
            answer_source integer,
            source_note text,
            answered_at timestamp,
            dismissed_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

async fn seed_company_user_and_key(pool: &PgPool) -> (i64, i64, i64) {
    let team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let api_key_id = next_id();
    let now = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Context Co {team_id}"))
    .bind(format!("context-co-{team_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind("Dana Owner")
    .bind(format!("dana-{user_id}"))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 3, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.api_keys (id, user_id, books_owner_type, books_owner_id, name, key_prefix, key_digest, scopes, created_at, updated_at)
         VALUES ($1, $2, 'Team', $3, 'Claude Bookkeeper', 'vbk_test', $4, '[\"agent:read\",\"agent:context\"]'::jsonb, $5, $5)",
    )
    .bind(api_key_id)
    .bind(user_id)
    .bind(team_id)
    .bind(format!("{:064x}", api_key_id))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    (team_id, user_id, api_key_id)
}

#[allow(clippy::too_many_arguments)]
async fn insert_rails_context(
    pool: &PgPool,
    team_id: i64,
    api_key_id: Option<i64>,
    answered_by_user_id: Option<i64>,
    context_key: &str,
    title: Option<&str>,
    question: &str,
    why_it_matters: Option<&str>,
    options: Value,
    resources: Value,
    answer: Option<&str>,
    status: i32,
    memory_scope: Option<i32>,
    answer_source: Option<i32>,
    source_note: Option<&str>,
    answered_at: Option<DateTime<Utc>>,
    dismissed_at: Option<DateTime<Utc>>,
) -> i64 {
    let id = next_id();
    let now = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_business_contexts (
             id, owner_type, owner_id, api_key_id, answered_by_user_id,
             context_key, title, question, why_it_matters,
             options, resources, answer, status, memory_scope, answer_source,
             source_note, answered_at, dismissed_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, $4,
             $5, $6, $7, $8,
             $9, $10, $11, $12, $13, $14,
             $15, $16, $17, $18, $18
         )",
    )
    .bind(id)
    .bind(team_id)
    .bind(api_key_id)
    .bind(answered_by_user_id)
    .bind(context_key)
    .bind(title)
    .bind(question)
    .bind(why_it_matters)
    .bind(options)
    .bind(resources)
    .bind(answer)
    .bind(status)
    .bind(memory_scope)
    .bind(answer_source)
    .bind(source_note)
    .bind(answered_at.map(|t| t.naive_utc()))
    .bind(dismissed_at.map(|t| t.naive_utc()))
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn imports_business_contexts_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };
    let (team_id, user_id, api_key_id) = seed_company_user_and_key(&db.pool).await;
    let answered_ts = Utc.with_ymd_and_hms(2026, 6, 10, 15, 30, 0).unwrap();
    let dismissed_ts = Utc.with_ymd_and_hms(2026, 6, 11, 9, 0, 0).unwrap();

    // 1. Pending question asked by an agent key.
    let pending_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(api_key_id),
        None,
        "merchant:home-depot:purpose",
        Some("Home Depot purchase"),
        "Was this Home Depot purchase for repairs or capital improvement?",
        Some("Determines expense vs fixed asset treatment."),
        json!(["Repair", "Capital improvement"]),
        json!([{ "type": "transaction", "id": 42, "label": "HOME DEPOT #104" }]),
        None,
        0, // pending
        None,
        None,
        None,
        None,
        None,
    )
    .await;

    // 2. Answered entity memory (owner_review) attributed to user.
    let owner_answered_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(api_key_id),
        Some(user_id),
        "target-orders",
        None,
        "Which entity do Target orders belong to?",
        None,
        json!([]),
        json!([]),
        Some("Ship-to Oak is Entity A."),
        1,       // answered
        Some(1), // entity
        Some(0), // owner_review
        Some("Confirmed by Dana Owner in the VisiBooks desktop assistant"),
        Some(answered_ts),
        None,
    )
    .await;

    // 3. Agent-reported once-only decision.
    let agent_reported_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(api_key_id),
        None,
        "merchant:figma:one-off",
        Some("Figma seat"),
        "Was the extra Figma charge a client pass-through?",
        Some("Changes reimbursable expense vs internal software."),
        json!([]),
        json!([]),
        Some("Yes, bill back to Acme."),
        1,       // answered
        Some(0), // once
        Some(1), // agent_reported
        Some("Owner confirmed in Claude chat 2026-06-10."),
        Some(answered_ts),
        None,
    )
    .await;

    // 4. Dismissed row.
    let dismissed_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(api_key_id),
        None,
        "stale:question",
        None,
        "Is this bank fee expected every month?",
        Some("Controls recurring rule creation."),
        json!([]),
        json!([]),
        None,
        2, // dismissed
        None,
        None,
        None,
        None,
        Some(dismissed_ts),
    )
    .await;

    // 5. Superseded row with unmapped api_key_id (imported with NULL + flagged, never aborts).
    let superseded_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(999_999),
        Some(888_888),
        "target-orders",
        None,
        "Which entity do Target orders belong to?",
        None,
        json!([]),
        json!([]),
        Some("Old rule."),
        3,       // superseded
        Some(1), // entity
        Some(0), // owner_review
        None,
        Some(answered_ts),
        None,
    )
    .await;

    // 6. Bad row: duplicate pending for same key -> hits partial unique index, flagged & skipped.
    let dup_pending_id = insert_rails_context(
        &db.pool,
        team_id,
        Some(api_key_id),
        None,
        "merchant:home-depot:purpose",
        None,
        "Duplicate pending question for same key?",
        Some("Should be skipped by partial unique index."),
        json!([]),
        json!([]),
        None,
        0,
        None,
        None,
        None,
        None,
        None,
    )
    .await;

    // 7. Bad row: incomplete answered row (missing answer) -> flagged & skipped.
    let bad_answered_id = insert_rails_context(
        &db.pool,
        team_id,
        None,
        None,
        "broken:answered",
        None,
        "Broken answered row without an answer?",
        None,
        json!([]),
        json!([]),
        None,
        1,
        Some(1),
        Some(0),
        None,
        None,
        None,
    )
    .await;

    // 8. Bad row: unknown status -> flagged & skipped.
    let bad_status_id = insert_rails_context(
        &db.pool,
        team_id,
        None,
        None,
        "broken:status",
        None,
        "Broken row with unknown status code?",
        None,
        json!([]),
        json!([]),
        None,
        99,
        None,
        None,
        None,
        None,
        None,
    )
    .await;

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        dry_run: false,
        now: fixed_now(),
    };

    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import succeeds");
    let company_uuid = report.company_id;

    let bc_report = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BUSINESS_CONTEXTS)
        .expect("business_contexts table report");
    assert_eq!(bc_report.imported, 5);
    assert_eq!(bc_report.skipped, 3);

    let flag_codes: Vec<(i64, &str)> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_BUSINESS_CONTEXTS)
        .map(|f| (f.rails_id, f.code.as_str()))
        .collect();
    assert!(flag_codes.contains(&(superseded_id, "unmapped_agent_key")));
    assert!(flag_codes.contains(&(superseded_id, "unmapped_answered_by")));
    assert!(flag_codes.contains(&(dup_pending_id, "upsert_failed")));
    assert!(flag_codes.contains(&(bad_answered_id, "incomplete_answered_context")));
    assert!(flag_codes.contains(&(bad_status_id, "unknown_status")));

    // Verify imported rows and foreign-key mappings inside RLS-scoped transaction.
    let mut tx = db.store.begin(company_uuid).await.unwrap();
    let bc_map = import::all_for_table(&mut tx, company_uuid, RAILS_TABLE_BUSINESS_CONTEXTS)
        .await
        .unwrap();
    let key_map = import::all_for_table(&mut tx, company_uuid, RAILS_TABLE_API_KEYS)
        .await
        .unwrap();
    let user_map = import::all_for_table(&mut tx, company_uuid, RAILS_TABLE_USERS)
        .await
        .unwrap();

    let expected_key_uuid: Uuid = *key_map.get(&api_key_id).unwrap();
    let expected_user_uuid: Uuid = *user_map.get(&user_id).unwrap();

    let p_row = business_contexts::get(&mut tx, bc_map[&pending_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p_row.status, BusinessContextStatus::Pending);
    assert_eq!(p_row.agent_key_id, Some(expected_key_uuid));
    assert_eq!(p_row.title.as_deref(), Some("Home Depot purchase"));
    assert_eq!(p_row.options, json!(["Repair", "Capital improvement"]));

    let oa_row = business_contexts::get(&mut tx, bc_map[&owner_answered_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(oa_row.status, BusinessContextStatus::Answered);
    assert_eq!(oa_row.memory_scope, Some(MemoryScope::Entity));
    assert_eq!(oa_row.answer_source, Some(AnswerSource::OwnerReview));
    assert_eq!(oa_row.answered_by, Some(expected_user_uuid));
    assert_eq!(oa_row.answered_by_name.as_deref(), Some("Dana Owner"));
    assert_eq!(oa_row.answered_at, Some(answered_ts));

    let ar_row = business_contexts::get(&mut tx, bc_map[&agent_reported_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ar_row.status, BusinessContextStatus::Answered);
    assert_eq!(ar_row.memory_scope, Some(MemoryScope::Once));
    assert_eq!(ar_row.answer_source, Some(AnswerSource::AgentReported));
    assert_eq!(ar_row.answered_by, None);

    let d_row = business_contexts::get(&mut tx, bc_map[&dismissed_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d_row.status, BusinessContextStatus::Dismissed);
    assert_eq!(d_row.dismissed_at, Some(dismissed_ts));

    let s_row = business_contexts::get(&mut tx, bc_map[&superseded_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s_row.status, BusinessContextStatus::Superseded);
    assert_eq!(s_row.agent_key_id, None);
    assert_eq!(s_row.answered_by, None);
    tx.commit().await.unwrap();

    // Re-running import without changes is idempotent (all 5 unchanged).
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("re-import succeeds");
    let rerun_bc = rerun
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BUSINESS_CONTEXTS)
        .unwrap();
    assert_eq!(rerun_bc.imported, 0);
    assert_eq!(rerun_bc.updated, 0);
    assert_eq!(rerun_bc.skipped, 8);

    // Mutate one Rails row and re-import -> 1 updated, 7 skipped (4 unchanged + 3 bad).
    sqlx::query("UPDATE rails.books_business_contexts SET answer = 'Updated answer' WHERE id = $1")
        .bind(owner_answered_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let rerun2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("re-import after update succeeds");
    let rerun2_bc = rerun2
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_BUSINESS_CONTEXTS)
        .unwrap();
    assert_eq!(rerun2_bc.imported, 0);
    assert_eq!(rerun2_bc.updated, 1);
    assert_eq!(rerun2_bc.skipped, 7);

    let mut tx2 = db.store.begin(company_uuid).await.unwrap();
    let updated_answer: String = sqlx::query("SELECT answer FROM business_contexts WHERE id = $1")
        .bind(bc_map[&owner_answered_id])
        .fetch_one(&mut *tx2)
        .await
        .unwrap()
        .get("answer");
    assert_eq!(updated_answer, "Updated answer");
    tx2.commit().await.unwrap();
}
