//! Integration tests for importing Rails `books_events` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};
use visibooks_store::events::{self, ListEventsFilter};
use visibooks_store::{Store, import};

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
            let name = format!("vbimpev_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.books_events (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            actor_id bigint,
            event_type varchar NOT NULL,
            payload jsonb DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

async fn insert_rails_team(pool: &PgPool, id: i64, name: &str) {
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
}

async fn insert_rails_user(pool: &PgPool, id: i64, email: &str, name: Option<&str>) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(email)
    .bind(name)
    .bind(format!("user-{id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_rails_membership(pool: &PgPool, id: i64, team_id: i64, user_id: i64, books_role: i32) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, NULL, $5, $5)",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(books_role)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

struct RailsEventSeed<'a> {
    id: i64,
    owner_type: &'a str,
    owner_id: i64,
    actor_id: Option<i64>,
    event_type: &'a str,
    payload: Option<Value>,
    created_at: DateTime<Utc>,
}

async fn insert_rails_event(pool: &PgPool, ev: RailsEventSeed<'_>) {
    sqlx::query(
        "INSERT INTO rails.books_events (id, owner_type, owner_id, actor_id, event_type, payload, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(ev.id)
    .bind(ev.owner_type)
    .bind(ev.owner_id)
    .bind(ev.actor_id)
    .bind(ev.event_type)
    .bind(ev.payload)
    .bind(ev.created_at.naive_utc())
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
async fn imports_historic_books_events_preserving_kind_actor_payload_and_time() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let other_team_id = next_rails_id();
    let u_alice = next_rails_id();
    let m_alice = next_rails_id();

    let ev_posted = next_rails_id();
    let ev_system = next_rails_id();
    let ev_agent = next_rails_id();
    let ev_other_team = next_rails_id();
    let ev_user_owner = next_rails_id();

    let t1 = Utc.with_ymd_and_hms(2025, 1, 10, 9, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2025, 2, 15, 14, 30, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2025, 3, 20, 18, 45, 0).unwrap();

    insert_rails_team(&db.pool, team_id, "Ledger History Co").await;
    insert_rails_team(&db.pool, other_team_id, "Other Co").await;
    let alice_email = format!("alice-{u_alice}@example.test");
    insert_rails_user(&db.pool, u_alice, &alice_email, Some("Alice Controller")).await;
    insert_rails_membership(&db.pool, m_alice, team_id, u_alice, 4).await;

    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_posted,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_alice),
            event_type: "entry_posted",
            payload: Some(json!({ "journal_entry_id": 101, "memo": "Rent payment" })),
            created_at: t1,
        },
    )
    .await;
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_system,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: None,
            event_type: "recurring_entry_posted",
            payload: Some(json!({ "recurring_entry_name": "Monthly hosting", "scheduled_date": "2025-02-15" })),
            created_at: t2,
        },
    )
    .await;
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_agent,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_alice),
            event_type: "agent.proposal_executed",
            payload: Some(json!({ "proposal_id": 77, "summary": "Categorized expense" })),
            created_at: t3,
        },
    )
    .await;
    // Rows belonging to another team or a User owner must not be imported.
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_other_team,
            owner_type: "Team",
            owner_id: other_team_id,
            actor_id: None,
            event_type: "period_closed",
            payload: Some(json!({ "period_id": 9 })),
            created_at: t2,
        },
    )
    .await;
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_user_owner,
            owner_type: "User",
            owner_id: team_id,
            actor_id: Some(u_alice),
            event_type: "entry_posted",
            payload: Some(json!({ "journal_entry_id": 202 })),
            created_at: t2,
        },
    )
    .await;

    let report = run_import(&opts(&db, team_id, false)).await.unwrap();
    let table = report.table("books_events").expect("books_events table report");
    assert_eq!(table.imported, 3);
    assert_eq!(table.skipped, 0);
    assert_eq!(table.flagged, 0);
    assert!(report.flagged.is_empty());

    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let alice_person_id = import::lookup_id(&mut tx, report.company_id, "users", u_alice)
        .await
        .unwrap()
        .expect("alice mapped");

    let page = events::list(
        &mut tx,
        ListEventsFilter {
            limit: Some(20),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // 3 historic events + 1 import.rails_completed (newest first).
    assert_eq!(page.events.len(), 4);
    assert!(!page.has_more);

    assert_eq!(page.events[0].kind, "import.rails_completed");

    assert_eq!(page.events[1].kind, "agent.proposal_executed");
    assert_eq!(page.events[1].actor_kind, "person");
    assert_eq!(page.events[1].actor_id, Some(alice_person_id));
    assert_eq!(page.events[1].actor_name.as_deref(), Some("Alice Controller"));
    assert_eq!(page.events[1].actor_email.as_deref(), Some(alice_email.as_str()));
    assert_eq!(
        page.events[1].payload,
        json!({ "proposal_id": 77, "summary": "Categorized expense" })
    );
    assert_eq!(page.events[1].at, t3);
    assert_eq!(page.events[1].command, None);

    assert_eq!(page.events[2].kind, "recurring_entry_posted");
    assert_eq!(page.events[2].actor_kind, "system");
    assert_eq!(page.events[2].actor_id, None);
    assert_eq!(page.events[2].actor_name, None);
    assert_eq!(page.events[2].actor_email, None);
    assert_eq!(page.events[2].at, t2);

    assert_eq!(page.events[3].kind, "entry_posted");
    assert_eq!(page.events[3].actor_kind, "person");
    assert_eq!(page.events[3].actor_id, Some(alice_person_id));
    assert_eq!(
        page.events[3].payload,
        json!({ "journal_entry_id": 101, "memo": "Rent payment" })
    );
    assert_eq!(page.events[3].at, t1);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn books_events_import_is_idempotent_and_flags_bad_rows_without_aborting() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u_member = next_rails_id();
    let u_former = next_rails_id();
    let m_member = next_rails_id();

    let ev_good = next_rails_id();
    let ev_unmapped_actor = next_rails_id();
    let ev_null_payload = next_rails_id();
    let ev_blank_type = next_rails_id();

    let t1 = Utc.with_ymd_and_hms(2025, 4, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2025, 4, 2, 10, 0, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2025, 4, 3, 10, 0, 0).unwrap();
    let t4 = Utc.with_ymd_and_hms(2025, 4, 4, 10, 0, 0).unwrap();

    insert_rails_team(&db.pool, team_id, "Resilient Events Co").await;
    insert_rails_user(
        &db.pool,
        u_member,
        &format!("member-{u_member}@example.test"),
        Some("Current Member"),
    )
    .await;
    insert_rails_membership(&db.pool, m_member, team_id, u_member, 4).await;

    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_good,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_member),
            event_type: "period_closed",
            payload: Some(json!({ "period_id": 12 })),
            created_at: t1,
        },
    )
    .await;
    // Actor not in team memberships (not in import_id_map): still imported as system and flagged.
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_unmapped_actor,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_former),
            event_type: "entry_reversed",
            payload: Some(json!({ "journal_entry_id": 50, "reversal_id": 51 })),
            created_at: t2,
        },
    )
    .await;
    // SQL NULL payload: defaulted to {} and flagged.
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_null_payload,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: None,
            event_type: "period_reopened",
            payload: None,
            created_at: t3,
        },
    )
    .await;
    // Blank event_type: skipped and flagged.
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_blank_type,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_member),
            event_type: "   ",
            payload: Some(json!({})),
            created_at: t4,
        },
    )
    .await;

    let first = run_import(&opts(&db, team_id, false)).await.unwrap();
    let t = first.table("books_events").unwrap();
    assert_eq!(t.imported, 3);
    assert_eq!(t.skipped, 1);
    assert_eq!(t.flagged, 3);

    let flag_codes: Vec<(&str, i64)> = first
        .flagged
        .iter()
        .filter(|f| f.table == "books_events")
        .map(|f| (f.code.as_str(), f.rails_id))
        .collect();
    assert!(flag_codes.contains(&("unmapped_actor", ev_unmapped_actor)));
    assert!(flag_codes.contains(&("null_payload_defaulted", ev_null_payload)));
    assert!(flag_codes.contains(&("empty_event_type", ev_blank_type)));

    // Verify stored events: 3 imported + 1 import.rails_completed = 4.
    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let page = events::list(
        &mut tx,
        ListEventsFilter {
            limit: Some(20),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(page.events.len(), 4);
    assert_eq!(page.events[1].kind, "period_reopened");
    assert_eq!(page.events[1].payload, json!({}));
    assert_eq!(page.events[2].kind, "entry_reversed");
    assert_eq!(page.events[2].actor_kind, "system");
    assert_eq!(page.events[2].actor_id, None);
    tx.rollback().await.unwrap();

    // Rerun with no changes: all 3 imported rows are skipped, 0 new events appended.
    let second = run_import(&opts(&db, team_id, false)).await.unwrap();
    let t2_rep = second.table("books_events").unwrap();
    assert_eq!(t2_rep.imported, 0);
    assert_eq!(t2_rep.skipped, 4); // 3 already imported + 1 blank event_type

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    assert_eq!(
        events::list(
            &mut tx,
            ListEventsFilter {
                limit: Some(20),
                ..Default::default()
            }
        )
        .await
        .unwrap()
        .events
        .len(),
        4,
        "idempotent rerun must not duplicate events or emit another import.rails_completed"
    );
    tx.rollback().await.unwrap();

    // Add one new historic event in Rails and rerun: only the new event is imported.
    let ev_new = next_rails_id();
    let t5 = Utc.with_ymd_and_hms(2025, 5, 1, 10, 0, 0).unwrap();
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_new,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: Some(u_member),
            event_type: "ledger_export_generated",
            payload: Some(json!({ "format": "csv" })),
            created_at: t5,
        },
    )
    .await;

    let third = run_import(&opts(&db, team_id, false)).await.unwrap();
    let t3_rep = third.table("books_events").unwrap();
    assert_eq!(t3_rep.imported, 1);
    assert_eq!(t3_rep.skipped, 4);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let after = events::list(
        &mut tx,
        ListEventsFilter {
            kind: Some("ledger_export_generated"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(after.events.len(), 1);
    assert_eq!(after.events[0].payload, json!({ "format": "csv" }));
    assert_eq!(after.events[0].at, t5);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn dry_run_rolls_back_imported_events() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let ev_id = next_rails_id();
    let t1 = Utc.with_ymd_and_hms(2025, 6, 1, 12, 0, 0).unwrap();

    insert_rails_team(&db.pool, team_id, "Dry Run Events Co").await;
    insert_rails_event(
        &db.pool,
        RailsEventSeed {
            id: ev_id,
            owner_type: "Team",
            owner_id: team_id,
            actor_id: None,
            event_type: "entry_posted",
            payload: Some(json!({ "journal_entry_id": 1 })),
            created_at: t1,
        },
    )
    .await;

    let dry = run_import(&opts(&db, team_id, true)).await.unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.table("books_events").unwrap().imported, 1);

    let mut tx = db.store.begin(dry.company_id).await.unwrap();
    let page = events::list(&mut tx, ListEventsFilter::default()).await.unwrap();
    assert!(page.events.is_empty());
    tx.rollback().await.unwrap();
}
