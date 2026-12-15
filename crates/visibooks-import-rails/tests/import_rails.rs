//! Integration tests for `visibooks-import-rails` against a real Postgres
//! database. Creates a fake `rails` schema inside the per-process test database
//! matching the Rails `teams`, `users`, `memberships`, `firm_entities`, and
//! `firm_memberships` tables, and imports from it into VisiBooks (`public`).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;
use visibooks_domain::permissions::Role;
use visibooks_import_rails::{
    BoxFuture, DEFAULT_ISSUER, ImportContext, ImportOptions, TableImporter, TableOutcome, default_importers,
    run_import, run_import_on_pools, run_import_with_importers,
};
use visibooks_store::{Store, access, events, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(1000);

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
            let name = format!("vbimp_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.firm_entities (
            id bigint PRIMARY KEY,
            firm_id bigint NOT NULL,
            team_id bigint NOT NULL,
            assigned_user_id bigint,
            status integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.firm_memberships (
            id bigint PRIMARY KEY,
            firm_id bigint NOT NULL,
            user_id bigint NOT NULL,
            role integer NOT NULL DEFAULT 2,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

async fn insert_rails_team(pool: &PgPool, id: i64, name: &str, currency: &str, fy_start: i32) {
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(id)
    .bind(name)
    .bind(format!("team-{id}"))
    .bind(currency)
    .bind(fy_start)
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

async fn insert_rails_membership(
    pool: &PgPool,
    id: i64,
    team_id: i64,
    user_id: i64,
    role: i32,
    books_role: Option<i32>,
    books_scopes: Option<&[&str]>,
) {
    let ts = fixed_now().naive_utc();
    let scopes: Option<Vec<String>> = books_scopes.map(|s| s.iter().map(|v| (*v).to_owned()).collect());
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(role)
    .bind(books_role)
    .bind(scopes)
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
async fn imports_company_people_and_grants_and_enforces_rls() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u_admin = next_rails_id();
    let u_controller = next_rails_id();
    let u_viewer = next_rails_id();
    let m1 = next_rails_id();
    let m2 = next_rails_id();
    let m3 = next_rails_id();

    insert_rails_team(&db.pool, team_id, "Northwind Books", "CAD", 4).await;
    insert_rails_user(
        &db.pool,
        u_admin,
        &format!("admin-{u_admin}@example.test"),
        Some("Alice Admin"),
    )
    .await;
    insert_rails_user(
        &db.pool,
        u_controller,
        &format!("ctrl-{u_controller}@example.test"),
        Some("Bob Controller"),
    )
    .await;
    insert_rails_user(&db.pool, u_viewer, &format!("view-{u_viewer}@example.test"), None).await;
    insert_rails_membership(&db.pool, m1, team_id, u_admin, 2, Some(4), None).await;
    insert_rails_membership(&db.pool, m2, team_id, u_controller, 1, Some(3), None).await;
    insert_rails_membership(&db.pool, m3, team_id, u_viewer, 0, None, None).await;

    let report = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.rails_company_id, team_id);
    assert_eq!(report.table("teams").unwrap().imported, 1);
    assert_eq!(report.table("users").unwrap().imported, 3);
    assert_eq!(report.table("memberships").unwrap().imported, 3);
    assert_eq!(report.totals.imported, 7);
    assert_eq!(report.totals.updated, 0);
    assert_eq!(report.totals.skipped, 0);
    assert_eq!(report.totals.flagged, 0);
    assert!(report.flagged.is_empty());

    // Verify VisiBooks target rows.
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let company = access::get_company(&mut tx, report.company_id)
        .await
        .unwrap()
        .expect("company exists");
    assert_eq!(company.name, "Northwind Books");
    assert_eq!(company.base_currency, "CAD");
    assert_eq!(company.fiscal_year_start_month, 4);

    let p_admin = import::lookup_id(&mut tx, report.company_id, "users", u_admin)
        .await
        .unwrap()
        .expect("admin mapped");
    let p_controller = import::lookup_id(&mut tx, report.company_id, "users", u_controller)
        .await
        .unwrap()
        .expect("controller mapped");
    let p_viewer = import::lookup_id(&mut tx, report.company_id, "users", u_viewer)
        .await
        .unwrap()
        .expect("viewer mapped");

    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_admin).await.unwrap(),
        Some(Role::Admin)
    );
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_controller).await.unwrap(),
        Some(Role::Accountant)
    );
    assert_eq!(
        access::role_of(&mut tx, report.company_id, p_viewer).await.unwrap(),
        Some(Role::Viewer)
    );

    let page = events::list(
        &mut tx,
        events::ListEventsFilter {
            limit: Some(10),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let evs = page.events;
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].kind, "import.rails_completed");
    assert_eq!(evs[0].actor_kind, "system");
    tx.rollback().await.unwrap();

    // Unscoped transaction sees zero rows in import_id_map (RLS enforced).
    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    let count: i64 = sqlx::query("SELECT count(*) AS n FROM import_id_map")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(count, 0);
    unscoped.rollback().await.unwrap();

    // Different company scope sees zero rows for this company.
    let mut other_tx = db.store.begin(Uuid::now_v7()).await.unwrap();
    let other_count: i64 = sqlx::query("SELECT count(*) AS n FROM import_id_map")
        .fetch_one(&mut *other_tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(other_count, 0);
    other_tx.rollback().await.unwrap();
}

#[tokio::test]
async fn rerun_is_idempotent_and_updates_when_rails_data_changes() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u1 = next_rails_id();
    let u2 = next_rails_id();
    let m1 = next_rails_id();
    let m2 = next_rails_id();

    insert_rails_team(&db.pool, team_id, "Idempotent Co", "USD", 1).await;
    insert_rails_user(&db.pool, u1, &format!("u1-{u1}@example.test"), Some("First Name")).await;
    insert_rails_user(&db.pool, u2, &format!("u2-{u2}@example.test"), Some("Second Name")).await;
    insert_rails_membership(&db.pool, m1, team_id, u1, 2, Some(4), None).await;
    insert_rails_membership(&db.pool, m2, team_id, u2, 0, Some(0), None).await;

    let first = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(first.totals.imported, 5);
    assert_eq!(first.totals.updated, 0);
    assert_eq!(first.totals.skipped, 0);

    // Second run without changes: completely idempotent, no extra events.
    let second = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(second.company_id, first.company_id);
    assert_eq!(second.totals.imported, 0);
    assert_eq!(second.totals.updated, 0);
    assert_eq!(second.totals.skipped, 5);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let p1_before = import::lookup_id(&mut tx, first.company_id, "users", u1)
        .await
        .unwrap()
        .unwrap();
    let p2_before = import::lookup_id(&mut tx, first.company_id, "users", u2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events::list(
            &mut tx,
            events::ListEventsFilter {
                limit: Some(10),
                ..Default::default()
            }
        )
        .await
        .unwrap()
        .events
        .len(),
        1
    );
    tx.rollback().await.unwrap();

    // Mutate Rails data and rerun: updates in place with same UUIDs.
    sqlx::query("UPDATE rails.teams SET name = 'Idempotent Co Renamed', currency = 'EUR' WHERE id = $1")
        .bind(team_id)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.users SET name = 'Updated Name' WHERE id = $1")
        .bind(u1)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rails.memberships SET books_role = 3 WHERE id = $1")
        .bind(m2)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert_eq!(third.company_id, first.company_id);
    assert_eq!(third.table("teams").unwrap().updated, 1);
    assert_eq!(third.table("users").unwrap().updated, 1);
    assert_eq!(third.table("users").unwrap().skipped, 1);
    assert_eq!(third.table("memberships").unwrap().updated, 1);
    assert_eq!(third.table("memberships").unwrap().skipped, 1);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let company = access::get_company(&mut tx, first.company_id).await.unwrap().unwrap();
    assert_eq!(company.name, "Idempotent Co Renamed");
    assert_eq!(company.base_currency, "EUR");
    assert_eq!(
        import::lookup_id(&mut tx, first.company_id, "users", u1).await.unwrap(),
        Some(p1_before)
    );
    assert_eq!(
        import::lookup_id(&mut tx, first.company_id, "users", u2).await.unwrap(),
        Some(p2_before)
    );
    assert_eq!(
        access::role_of(&mut tx, first.company_id, p2_before).await.unwrap(),
        Some(Role::Accountant)
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn dry_run_produces_report_without_writing_to_target() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u1 = next_rails_id();
    let m1 = next_rails_id();
    insert_rails_team(&db.pool, team_id, "Dry Run Co", "USD", 1).await;
    insert_rails_user(&db.pool, u1, &format!("dry-{u1}@example.test"), Some("Dry User")).await;
    insert_rails_membership(&db.pool, m1, team_id, u1, 2, Some(4), None).await;

    let dry = run_import(&opts(&db, team_id, true)).await.unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.totals.imported, 3);

    // Nothing should have been committed to VisiBooks.
    let mut tx = db.store.begin_unscoped().await.unwrap();
    assert!(access::get_company(&mut tx, dry.company_id).await.unwrap().is_none());
    assert!(
        import::find_company_by_rails_id(&mut tx, "teams", team_id)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();

    // Real run afterward imports cleanly.
    let real = run_import(&opts(&db, team_id, false)).await.unwrap();
    assert!(!real.dry_run);
    assert_eq!(real.totals.imported, 3);
}

struct MutatingRailsImporter;

impl TableImporter for MutatingRailsImporter {
    fn table_name(&self) -> &'static str {
        "illegal_write"
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            sqlx::query("UPDATE teams SET name = 'hacked' WHERE id = $1")
                .bind(cx.rails_company_id)
                .execute(&mut *cx.rails_tx)
                .await?;
            Ok(TableOutcome::new(self.table_name()))
        })
    }
}

#[tokio::test]
async fn rails_transaction_is_strictly_read_only() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    insert_rails_team(&db.pool, team_id, "ReadOnly Check Co", "USD", 1).await;

    let err = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts(&db, team_id, false),
        vec![Box::new(MutatingRailsImporter)],
    )
    .await
    .unwrap_err();
    let msg = format!("{err:#}").to_lowercase();
    assert!(
        msg.contains("read-only"),
        "expected read-only transaction error, got: {msg}"
    );

    // Target transaction must also have rolled back cleanly.
    let mut tx = db.store.begin_unscoped().await.unwrap();
    assert!(
        import::find_company_by_rails_id(&mut tx, "teams", team_id)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn flags_bad_data_and_firm_access_without_silent_changes() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u_bookkeeper = next_rails_id();
    let u_bad_role = next_rails_id();
    let u_firm_manager = next_rails_id();
    let u_firm_assigned = next_rails_id();
    let u_firm_unassigned = next_rails_id();
    let m1 = next_rails_id();
    let m2 = next_rails_id();
    let firm_id = next_rails_id();
    let fe_id = next_rails_id();
    let fm_direct = next_rails_id();
    let fm_manager = next_rails_id();
    let fm_assigned = next_rails_id();
    let fm_unassigned = next_rails_id();
    let ts = fixed_now().naive_utc();

    insert_rails_team(&db.pool, team_id, "Anomalous Co", "us$", 99).await;
    insert_rails_user(&db.pool, u_bookkeeper, "", Some("Blank Email Bookkeeper")).await;
    insert_rails_user(
        &db.pool,
        u_bad_role,
        &format!("bad-{u_bad_role}@example.test"),
        Some("Bad Role"),
    )
    .await;
    insert_rails_user(
        &db.pool,
        u_firm_manager,
        &format!("fm-{u_firm_manager}@example.test"),
        Some("Firm Manager"),
    )
    .await;
    insert_rails_user(
        &db.pool,
        u_firm_assigned,
        &format!("fa-{u_firm_assigned}@example.test"),
        Some("Firm Assigned"),
    )
    .await;
    insert_rails_user(
        &db.pool,
        u_firm_unassigned,
        &format!("fu-{u_firm_unassigned}@example.test"),
        Some("Firm Unassigned"),
    )
    .await;

    // Bookkeeper with restricted books_scopes.
    insert_rails_membership(&db.pool, m1, team_id, u_bookkeeper, 1, Some(2), Some(&["ap", "gl"])).await;
    // Unknown books_role.
    insert_rails_membership(&db.pool, m2, team_id, u_bad_role, 0, Some(77), None).await;

    // Active firm entity assigned to u_firm_assigned.
    sqlx::query(
        "INSERT INTO rails.firm_entities (id, firm_id, team_id, assigned_user_id, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 0, $5, $5)",
    )
    .bind(fe_id)
    .bind(firm_id)
    .bind(team_id)
    .bind(u_firm_assigned)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Firm memberships:
    // - u_bookkeeper is also a firm manager, but already has a direct membership (should NOT be flagged as firm-only)
    // - u_firm_manager is firm manager (role=1) with no direct membership -> flagged
    // - u_firm_assigned is firm staff (role=2) assigned to this entity -> flagged
    // - u_firm_unassigned is firm staff (role=2) not assigned -> NOT flagged
    for (fm_id, uid, role) in [
        (fm_direct, u_bookkeeper, 1),
        (fm_manager, u_firm_manager, 1),
        (fm_assigned, u_firm_assigned, 2),
        (fm_unassigned, u_firm_unassigned, 2),
    ] {
        sqlx::query(
            "INSERT INTO rails.firm_memberships (id, firm_id, user_id, role, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(fm_id)
        .bind(firm_id)
        .bind(uid)
        .bind(role)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let report = run_import(&opts(&db, team_id, false)).await.unwrap();

    // Company defaulted safely and flagged both issues.
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let company = access::get_company(&mut tx, report.company_id).await.unwrap().unwrap();
    assert_eq!(company.base_currency, "USD");
    assert_eq!(company.fiscal_year_start_month, 1);

    // Only m1 created a grant; m2 was skipped; firm-only users were NOT granted access.
    let grant_count: i64 = sqlx::query("SELECT count(*) AS n FROM grants WHERE company_id = $1")
        .bind(report.company_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(grant_count, 1);
    tx.rollback().await.unwrap();

    assert_eq!(report.table("memberships").unwrap().imported, 1);
    assert_eq!(report.table("memberships").unwrap().skipped, 1);

    let codes: Vec<&str> = report.flagged.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"invalid_currency_defaulted"), "{codes:?}");
    assert!(
        codes.contains(&"invalid_fiscal_year_start_month_defaulted"),
        "{codes:?}"
    );
    assert!(codes.contains(&"empty_email"), "{codes:?}");
    assert!(codes.contains(&"role_broadened_bookkeeper_to_accountant"), "{codes:?}");
    assert!(codes.contains(&"books_scopes_not_supported"), "{codes:?}");
    assert!(codes.contains(&"unknown_books_role"), "{codes:?}");

    let firm_flags: Vec<i64> = report
        .flagged
        .iter()
        .filter(|f| f.code == "firm_access_not_imported")
        .map(|f| f.rails_id)
        .collect();
    assert_eq!(firm_flags, vec![fm_manager, fm_assigned]);
}

#[tokio::test]
async fn shared_user_across_two_companies_reuses_person_and_isolates_id_maps() {
    let Some(db) = setup_db().await else { return };

    let team_a = next_rails_id();
    let team_b = next_rails_id();
    let shared_user = next_rails_id();
    let m_a = next_rails_id();
    let m_b = next_rails_id();

    insert_rails_team(&db.pool, team_a, "Company Alpha", "USD", 1).await;
    insert_rails_team(&db.pool, team_b, "Company Beta", "USD", 1).await;
    insert_rails_user(
        &db.pool,
        shared_user,
        &format!("shared-{shared_user}@example.test"),
        Some("Shared Person"),
    )
    .await;
    insert_rails_membership(&db.pool, m_a, team_a, shared_user, 2, Some(4), None).await;
    insert_rails_membership(&db.pool, m_b, team_b, shared_user, 0, Some(0), None).await;

    let rep_a = run_import(&opts(&db, team_a, false)).await.unwrap();
    let rep_b = run_import(&opts(&db, team_b, false)).await.unwrap();

    assert_ne!(rep_a.company_id, rep_b.company_id);
    assert_eq!(rep_a.table("users").unwrap().imported, 1);
    assert_eq!(rep_b.table("users").unwrap().imported, 0);
    assert_eq!(rep_b.table("users").unwrap().skipped, 1);

    let mut tx_a = db.store.begin(rep_a.company_id).await.unwrap();
    let person_a = import::lookup_id(&mut tx_a, rep_a.company_id, "users", shared_user)
        .await
        .unwrap()
        .unwrap();
    assert!(
        import::lookup_id(&mut tx_a, rep_b.company_id, "users", shared_user)
            .await
            .unwrap()
            .is_none(),
        "RLS must prevent company A from seeing company B's id map"
    );
    tx_a.rollback().await.unwrap();

    let mut tx_b = db.store.begin(rep_b.company_id).await.unwrap();
    let person_b = import::lookup_id(&mut tx_b, rep_b.company_id, "users", shared_user)
        .await
        .unwrap()
        .unwrap();
    tx_b.rollback().await.unwrap();

    assert_eq!(person_a, person_b, "shared Rails user must map to one VisiBooks person");
}

struct CustomProbeImporter {
    expected_user_id: i64,
}

impl TableImporter for CustomProbeImporter {
    fn table_name(&self) -> &'static str {
        "custom_probe"
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut out = TableOutcome::new(self.table_name());
            let mapped = cx.lookup_id("users", self.expected_user_id).await?;
            assert!(mapped.is_some(), "subsequent importers can resolve prior id mappings");
            assert_eq!(cx.rails_owner_type, "Team");
            out.record_imported();
            out.flag(self.expected_user_id, "probe_notice", "custom importer ran");
            Ok(out)
        })
    }
}

#[tokio::test]
async fn custom_table_importer_integrates_into_pipeline() {
    let Some(db) = setup_db().await else { return };

    let team_id = next_rails_id();
    let u1 = next_rails_id();
    let m1 = next_rails_id();
    insert_rails_team(&db.pool, team_id, "Extensible Co", "USD", 1).await;
    insert_rails_user(&db.pool, u1, &format!("ext-{u1}@example.test"), Some("Ext User")).await;
    insert_rails_membership(&db.pool, m1, team_id, u1, 2, Some(4), None).await;

    let mut importers = default_importers();
    importers.push(Box::new(CustomProbeImporter { expected_user_id: u1 }));

    let report = run_import_with_importers(&opts(&db, team_id, false), importers)
        .await
        .unwrap();
    assert_eq!(report.table("custom_probe").unwrap().imported, 1);
    assert_eq!(report.table("custom_probe").unwrap().flagged, 1);
    assert!(report.flagged.iter().any(|f| f.code == "probe_notice"));
}

#[tokio::test]
async fn missing_rails_company_returns_error() {
    let Some(db) = setup_db().await else { return };

    let missing_id = next_rails_id();
    let err = run_import(&opts(&db, missing_id, false)).await.unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}
