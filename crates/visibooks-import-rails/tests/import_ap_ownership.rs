//! Integration tests for importing AP ownership (`books_contacts.ap_owner` and
//! `books_settings.payvy_inbound_address`) via `visibooks-import-rails` (#97).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::ap_ownership::ApOwner;
use visibooks_import_rails::importers::contacts::RAILS_TABLE_CONTACTS;
use visibooks_import_rails::importers::settings::RAILS_TABLE_BOOKS_SETTINGS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};
use visibooks_store::{Store, contacts, import, settings};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(97_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimpap_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            payvy_inbound_address varchar,
            inbox_token text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_contacts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar,
            contact_type integer NOT NULL DEFAULT 0,
            email varchar,
            email_recipients varchar[] DEFAULT '{}',
            phone varchar,
            billing_address jsonb,
            tax_id varchar,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            external_source varchar,
            external_id varchar,
            ap_owner varchar NOT NULL DEFAULT 'visibooks',
            archived_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails schema");
    }
}

async fn insert_team(pool: &PgPool, team_id: i64, name: &str) {
    let ts = fixed_now().naive_utc();
    let user_id = next_id();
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
         VALUES ($1, $2, 'Pat Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("user-{user_id}"))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, books_scopes, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, NULL, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

fn opts(db: &TestDb, rails_company_id: i64) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id,
        dry_run: false,
        rails_schema: Some("rails".to_owned()),
        issuer: DEFAULT_ISSUER.to_owned(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_ap_owner_and_payvy_inbound_address_idempotently_and_flags_bad_values() {
    let Some(db) = setup_db().await else { return };
    let ts = fixed_now().naive_utc();

    let team_ok = next_id();
    insert_team(&db.pool, team_ok, "Northwind Builders").await;

    let settings_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, payvy_inbound_address, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'northwind@in.payvy.example', $3, $3)",
    )
    .bind(settings_id)
    .bind(team_ok)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let c_payvy_vendor = next_id();
    let c_visibooks_both = next_id();
    let c_customer_payvy = next_id();
    let c_invalid_owner = next_id();

    for (cid, name, ctype, ap_owner) in [
        (c_payvy_vendor, "Metro Dumpster", 1, "payvy"),
        (c_visibooks_both, "Harbor Logistics", 2, "visibooks"),
        (c_customer_payvy, "Cedar Retail", 0, "payvy"),
        (c_invalid_owner, "Summit Hauling", 1, "other_system"),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, ap_owner, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $6)",
        )
        .bind(cid)
        .bind(team_ok)
        .bind(name)
        .bind(ctype)
        .bind(ap_owner)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let first = run_import(&opts(&db, team_ok)).await.unwrap();
    assert_eq!(first.table(RAILS_TABLE_BOOKS_SETTINGS).unwrap().imported, 1);
    assert_eq!(first.table(RAILS_TABLE_CONTACTS).unwrap().imported, 4);

    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_CONTACTS
            && f.rails_id == c_customer_payvy
            && f.code == "customer_payvy_ap_owner_defaulted"
    }));
    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_CONTACTS && f.rails_id == c_invalid_owner && f.code == "invalid_ap_owner_defaulted"
    }));

    {
        let mut tx = db.store.begin(first.company_id).await.unwrap();
        let s = settings::get(&mut tx, first.company_id).await.unwrap().unwrap();
        assert_eq!(s.payvy_inbound_address.as_deref(), Some("northwind@in.payvy.example"));

        let id_payvy = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_payvy_vendor)
            .await
            .unwrap()
            .unwrap();
        let id_both = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_visibooks_both)
            .await
            .unwrap()
            .unwrap();
        let id_cust = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_customer_payvy)
            .await
            .unwrap()
            .unwrap();
        let id_bad = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_invalid_owner)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            contacts::get_by_id(&mut tx, id_payvy).await.unwrap().unwrap().ap_owner,
            ApOwner::Payvy
        );
        assert_eq!(
            contacts::get_by_id(&mut tx, id_both).await.unwrap().unwrap().ap_owner,
            ApOwner::Visibooks
        );
        assert_eq!(
            contacts::get_by_id(&mut tx, id_cust).await.unwrap().unwrap().ap_owner,
            ApOwner::Visibooks
        );
        assert_eq!(
            contacts::get_by_id(&mut tx, id_bad).await.unwrap().unwrap().ap_owner,
            ApOwner::Visibooks
        );
    }

    // Idempotent re-run changes nothing.
    let second = run_import(&opts(&db, team_ok)).await.unwrap();
    assert_eq!(second.table(RAILS_TABLE_BOOKS_SETTINGS).unwrap().updated, 0);
    assert_eq!(second.table(RAILS_TABLE_CONTACTS).unwrap().updated, 0);

    // Updating ap_owner and payvy_inbound_address in Rails updates them in place.
    sqlx::query("UPDATE rails.books_contacts SET ap_owner = 'payvy' WHERE id = $1")
        .bind(c_visibooks_both)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE rails.books_settings SET payvy_inbound_address = 'northwind-v2@in.payvy.example' WHERE id = $1",
    )
    .bind(settings_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let third = run_import(&opts(&db, team_ok)).await.unwrap();
    assert_eq!(third.table(RAILS_TABLE_BOOKS_SETTINGS).unwrap().updated, 1);
    assert_eq!(third.table(RAILS_TABLE_CONTACTS).unwrap().updated, 1);

    {
        let mut tx = db.store.begin(first.company_id).await.unwrap();
        let s = settings::get(&mut tx, first.company_id).await.unwrap().unwrap();
        assert_eq!(
            s.payvy_inbound_address.as_deref(),
            Some("northwind-v2@in.payvy.example")
        );
        let id_both = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_visibooks_both)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            contacts::get_by_id(&mut tx, id_both).await.unwrap().unwrap().ap_owner,
            ApOwner::Payvy
        );
    }

    // Malformed payvy_inbound_address is flagged and cleared without aborting import.
    let team_bad = next_id();
    insert_team(&db.pool, team_bad, "Malformed Inbound Co").await;
    let bad_settings_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_settings (id, owner_type, owner_id, payvy_inbound_address, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'a@in.payvy.example, b@in.payvy.example', $3, $3)",
    )
    .bind(bad_settings_id)
    .bind(team_bad)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let bad = run_import(&opts(&db, team_bad)).await.unwrap();
    assert_eq!(bad.table(RAILS_TABLE_BOOKS_SETTINGS).unwrap().imported, 1);
    assert!(bad.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_BOOKS_SETTINGS
            && f.rails_id == bad_settings_id
            && f.code == "invalid_payvy_inbound_address"
    }));
    let mut tx = db.store.begin(bad.company_id).await.unwrap();
    let s = settings::get(&mut tx, bad.company_id).await.unwrap().unwrap();
    assert_eq!(s.payvy_inbound_address, None);
}
