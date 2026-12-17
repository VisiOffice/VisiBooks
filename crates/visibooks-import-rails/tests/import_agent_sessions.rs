//! Integration tests for importing Rails `books_agent_sessions` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use visibooks_domain::agent_session::{
    AgentKind, MAX_DECISIONS, MAX_OPEN_ITEMS, SUMMARY_MAX, SessionClient, SessionStatus,
};
use visibooks_import_rails::importers::agent_sessions::RAILS_TABLE_AGENT_SESSIONS;
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::agent_sessions::{self, AgentSessionFilter};
use visibooks_store::{Store, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(60_000);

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
            let name = format!("vbimpsess_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_agent_sessions (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            user_id bigint,
            agent varchar NOT NULL,
            client varchar NOT NULL DEFAULT 'desktop',
            status varchar NOT NULL DEFAULT 'open',
            external_session_id varchar,
            started_at timestamp NOT NULL,
            ended_at timestamp,
            summary text,
            decisions jsonb NOT NULL DEFAULT '[]'::jsonb,
            open_items jsonb NOT NULL DEFAULT '[]'::jsonb,
            change_summary jsonb NOT NULL DEFAULT '{}'::jsonb,
            turns integer NOT NULL DEFAULT 0,
            tool_calls integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
}

async fn insert_team(pool: &PgPool, name: &str) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(format!("team-{id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_user(pool: &PgPool, name: &str) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(format!("user{id}@example.test"))
    .bind(name)
    .bind(format!("user-{id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_membership(pool: &PgPool, team_id: i64, user_id: i64) {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_session(
    pool: &PgPool,
    team_id: i64,
    user_id: Option<i64>,
    agent: &str,
    client: &str,
    status: &str,
    external_session_id: Option<&str>,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    summary: Option<&str>,
    decisions: &Value,
    open_items: &Value,
    change_summary: &Value,
    turns: i32,
    tool_calls: i32,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_agent_sessions (
             id, owner_type, owner_id, user_id, agent, client, status,
             external_session_id, started_at, ended_at, summary,
             decisions, open_items, change_summary, turns, tool_calls,
             created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, $4, $5, $6,
             $7, $8, $9, $10,
             $11, $12, $13, $14, $15,
             $16, $16
         )",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(agent)
    .bind(client)
    .bind(status)
    .bind(external_session_id)
    .bind(started_at.naive_utc())
    .bind(ended_at.map(|t| t.naive_utc()))
    .bind(summary)
    .bind(decisions)
    .bind(open_items)
    .bind(change_summary)
    .bind(turns)
    .bind(tool_calls)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        issuer: DEFAULT_ISSUER.to_owned(),
        rails_schema: Some("rails".to_owned()),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_agent_sessions_idempotently_with_updates_and_user_mapping() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = insert_team(&db.pool, "Northwind Books").await;
    let other_team_id = insert_team(&db.pool, "Other Books").await;
    let alice_id = insert_user(&db.pool, "Alice Bookkeeper").await;
    insert_membership(&db.pool, team_id, alice_id).await;

    let t1 = fixed_now() - Duration::hours(4);
    let t1_end = fixed_now() - Duration::hours(3);
    let t2 = fixed_now() - Duration::hours(1);

    let s1 = insert_session(
        &db.pool,
        team_id,
        Some(alice_id),
        "claude",
        "desktop",
        "ended",
        Some("sess-100"),
        t1,
        Some(t1_end),
        Some("Categorized 8 Acme rows. Left 1 for review."),
        &json!(["Acme rows go to Office Supplies"]),
        &json!(["Check invoice 44"]),
        &json!({ "categorized": 8 }),
        4,
        11,
    )
    .await;

    let s2 = insert_session(
        &db.pool,
        team_id,
        None,
        "codex",
        "web",
        "open",
        None,
        t2,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!({}),
        1,
        2,
    )
    .await;

    // Session on another team must not be imported for `team_id`.
    insert_session(
        &db.pool,
        other_team_id,
        None,
        "gemini",
        "connector",
        "open",
        Some("other-sess"),
        t2,
        None,
        Some("Foreign session"),
        &json!([]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // Dry run succeeds without committing rows.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_tbl = dry.table(RAILS_TABLE_AGENT_SESSIONS).unwrap();
    assert_eq!(dry_tbl.imported, 2);
    assert_eq!(dry_tbl.skipped, 0);

    // First real run inserts both sessions.
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = first.company_id;
    let first_tbl = first.table(RAILS_TABLE_AGENT_SESSIONS).unwrap();
    assert_eq!(first_tbl.imported, 2);
    assert_eq!(first_tbl.updated, 0);
    assert_eq!(first_tbl.skipped, 0);
    assert_eq!(first_tbl.flagged, 0);

    // Verify stored rows and user resolution via store::agent_sessions.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let user_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_USERS, alice_id)
        .await
        .unwrap()
        .unwrap();
    let s1_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_AGENT_SESSIONS, s1)
        .await
        .unwrap()
        .unwrap();
    let s2_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_AGENT_SESSIONS, s2)
        .await
        .unwrap()
        .unwrap();

    let rows = agent_sessions::list(
        &mut tx,
        AgentSessionFilter {
            since: None,
            agent: None,
            limit: 30,
        },
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    // Newest first: s2 then s1.
    assert_eq!(rows[0].id, s2_uuid);
    assert_eq!(rows[0].agent, AgentKind::Codex);
    assert_eq!(rows[0].client, SessionClient::Web);
    assert_eq!(rows[0].status, SessionStatus::Open);
    assert_eq!(rows[0].person_id, None);
    assert_eq!(rows[0].person_name, None);

    assert_eq!(rows[1].id, s1_uuid);
    assert_eq!(rows[1].agent, AgentKind::Claude);
    assert_eq!(rows[1].client, SessionClient::Desktop);
    assert_eq!(rows[1].status, SessionStatus::Ended);
    assert_eq!(rows[1].person_id, Some(user_uuid));
    assert_eq!(rows[1].person_name.as_deref(), Some("Alice Bookkeeper"));
    assert_eq!(rows[1].external_session_id.as_deref(), Some("sess-100"));
    assert_eq!(rows[1].ended_at, Some(t1_end));
    assert_eq!(rows[1].decisions, vec!["Acme rows go to Office Supplies"]);
    assert_eq!(rows[1].open_items, vec!["Check invoice 44"]);
    assert_eq!(rows[1].change_summary, json!({ "categorized": 8 }));
    assert_eq!(rows[1].turns, 4);
    assert_eq!(rows[1].tool_calls, 11);
    tx.commit().await.unwrap();

    // Idempotent second run reports both skipped (unchanged).
    let second = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let second_tbl = second.table(RAILS_TABLE_AGENT_SESSIONS).unwrap();
    assert_eq!(second_tbl.imported, 0);
    assert_eq!(second_tbl.updated, 0);
    assert_eq!(second_tbl.skipped, 2);

    // Mutate s2 in Rails and re-run: s2 updated, s1 unchanged.
    let end2 = fixed_now();
    sqlx::query(
        "UPDATE rails.books_agent_sessions
         SET status = 'ended', ended_at = $2, summary = 'Wrapped up.', turns = 5, updated_at = $2
         WHERE id = $1",
    )
    .bind(s2)
    .bind(end2.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let third_tbl = third.table(RAILS_TABLE_AGENT_SESSIONS).unwrap();
    assert_eq!(third_tbl.imported, 0);
    assert_eq!(third_tbl.updated, 1);
    assert_eq!(third_tbl.skipped, 1);

    let mut tx = db.store.begin(company_id).await.unwrap();
    let refreshed = agent_sessions::get(&mut tx, s2_uuid).await.unwrap().unwrap();
    assert_eq!(refreshed.status, SessionStatus::Ended);
    assert_eq!(refreshed.ended_at, Some(end2));
    assert_eq!(refreshed.summary.as_deref(), Some("Wrapped up."));
    assert_eq!(refreshed.turns, 5);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn flags_and_skips_bad_rows_without_aborting_and_flags_unmapped_user() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = insert_team(&db.pool, "Flagged Sessions Co").await;
    let t = fixed_now();

    // Good row referencing a user_id that has no membership/import mapping -> imported with person_id = null and flagged.
    let unmapped_user_session = insert_session(
        &db.pool,
        team_id,
        Some(999_999),
        "grok",
        "connector",
        "ended",
        Some("sess-unmapped"),
        t,
        None,
        Some("Valid ended session without ended_at."),
        &json!(["Decision 1"]),
        &json!([]),
        &json!({}),
        2,
        3,
    )
    .await;

    // Bad agent.
    let bad_agent = insert_session(
        &db.pool,
        team_id,
        None,
        "skynet",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // Bad client.
    let bad_client = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "mobile",
        "open",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // Bad status.
    let bad_status = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "aborted",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // Summary over 4000 chars.
    let long_summary = "x".repeat(SUMMARY_MAX + 1);
    let bad_summary = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        Some(&long_summary),
        &json!([]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // > 50 decisions.
    let too_many_decisions: Vec<String> = (0..=MAX_DECISIONS).map(|i| format!("d{i}")).collect();
    let bad_decisions = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!(too_many_decisions),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    // > 50 open_items.
    let too_many_open: Vec<String> = (0..=MAX_OPEN_ITEMS).map(|i| format!("o{i}")).collect();
    let bad_open_items = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!(too_many_open),
        &json!({}),
        0,
        0,
    )
    .await;

    // Non-object change_summary.
    let bad_change_summary = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!(["not", "an", "object"]),
        0,
        0,
    )
    .await;

    // Negative turns.
    let bad_turns = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!([]),
        &json!([]),
        &json!({}),
        -1,
        0,
    )
    .await;

    // Non-string element in decisions.
    let bad_decision_type = insert_session(
        &db.pool,
        team_id,
        None,
        "claude",
        "desktop",
        "open",
        None,
        t,
        None,
        None,
        &json!([123]),
        &json!([]),
        &json!({}),
        0,
        0,
    )
    .await;

    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let tbl = report.table(RAILS_TABLE_AGENT_SESSIONS).unwrap();

    assert_eq!(tbl.imported, 1);
    assert_eq!(tbl.skipped, 9);
    assert_eq!(tbl.flagged, 10);

    let flag_code = |id: i64| -> Option<&str> {
        report
            .flagged
            .iter()
            .find(|f| f.table == RAILS_TABLE_AGENT_SESSIONS && f.rails_id == id)
            .map(|f| f.code.as_str())
    };
    assert_eq!(flag_code(unmapped_user_session), Some("unmapped_user"));
    assert_eq!(flag_code(bad_agent), Some("invalid_agent"));
    assert_eq!(flag_code(bad_client), Some("invalid_client"));
    assert_eq!(flag_code(bad_status), Some("invalid_status"));
    assert_eq!(flag_code(bad_summary), Some("summary_too_long"));
    assert_eq!(flag_code(bad_decisions), Some("too_many_decisions"));
    assert_eq!(flag_code(bad_open_items), Some("too_many_open_items"));
    assert_eq!(flag_code(bad_change_summary), Some("invalid_change_summary"));
    assert_eq!(flag_code(bad_turns), Some("invalid_turns"));
    assert_eq!(flag_code(bad_decision_type), Some("invalid_decisions"));

    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let rows = agent_sessions::list(
        &mut tx,
        AgentSessionFilter {
            since: None,
            agent: None,
            limit: 30,
        },
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].person_id, None);
    assert_eq!(rows[0].status, SessionStatus::Ended);
    assert_eq!(rows[0].ended_at, None);
    tx.commit().await.unwrap();
}
