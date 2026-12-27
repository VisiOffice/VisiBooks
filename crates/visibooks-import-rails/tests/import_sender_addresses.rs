//! Integration tests for importing learned vendor sender addresses from Rails
//! `books_contacts.vendor_settings->'sender_addresses'` (#101).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sqlx::PgPool;
use visibooks_domain::sender_resolution::SenderResolution;
use visibooks_import_rails::importers::contacts::RAILS_TABLE_CONTACTS;
use visibooks_import_rails::importers::sender_addresses::RAILS_TABLE_SENDER_ADDRESSES;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};
use visibooks_store::{Store, import, sender_resolution};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(101_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap()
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
            let name = format!("vbimpsndr_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            vendor_settings jsonb NOT NULL DEFAULT '{}'::jsonb,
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
    .bind(format!("owner-{user_id}@northwind.example"))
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
async fn imports_learned_sender_addresses_idempotently_and_flags_bad_entries() {
    let Some(db) = setup_db().await else { return };
    let ts = fixed_now().naive_utc();

    let team_id = next_id();
    insert_team(&db.pool, team_id, "Northwind Builders").await;

    let c_vendor = next_id();
    let c_both = next_id();
    let c_customer = next_id();
    let c_bad_shape = next_id();

    for (cid, name, ctype, vs) in [
        (
            c_vendor,
            "Metro Dumpster",
            1, // vendor
            json!({
                "sender_addresses": [
                    "Billing <AP@MetroDumpster.Example>",
                    "ap@metrodumpster.example", // duplicate after normalization
                    "dispatch@metrodumpster.example",
                    "not-an-email"
                ]
            }),
        ),
        (
            c_both,
            "Harbor Hauling",
            2, // both
            json!({
                "sender_addresses": ["invoices@harborhauling.example"]
            }),
        ),
        (
            c_customer,
            "Cedar Retail",
            0, // customer-only -> skipped and flagged
            json!({
                "sender_addresses": ["buyer@cedar.example"]
            }),
        ),
        (
            c_bad_shape,
            "Summit Logistics",
            1,
            json!({
                "sender_addresses": "not-an-array"
            }),
        ),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, vendor_settings, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $6)",
        )
        .bind(cid)
        .bind(team_id)
        .bind(name)
        .bind(ctype)
        .bind(vs)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let first = run_import(&opts(&db, team_id)).await.unwrap();
    assert_eq!(first.table(RAILS_TABLE_CONTACTS).unwrap().imported, 4);
    let sa_report = first.table(RAILS_TABLE_SENDER_ADDRESSES).unwrap();
    assert_eq!(sa_report.imported, 3); // 2 on c_vendor + 1 on c_both
    assert_eq!(sa_report.skipped, 3); // 1 invalid addr + 1 customer + 1 non-array

    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_SENDER_ADDRESSES && f.rails_id == c_vendor && f.code == "invalid_sender_address"
    }));
    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_SENDER_ADDRESSES
            && f.rails_id == c_customer
            && f.code == "customer_sender_addresses_skipped"
    }));
    assert!(first.flagged.iter().any(|f| {
        f.table == RAILS_TABLE_SENDER_ADDRESSES && f.rails_id == c_bad_shape && f.code == "invalid_sender_addresses"
    }));

    // Verify stored addresses resolve via the single sender resolver.
    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let vendor_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_vendor)
        .await
        .unwrap()
        .unwrap();
    let both_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_CONTACTS, c_both)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        sender_resolution::resolve(&mut tx, "Sam <AP@MetroDumpster.Example>")
            .await
            .unwrap(),
        SenderResolution::Resolved(vendor_uuid)
    );
    assert_eq!(
        sender_resolution::resolve(&mut tx, "dispatch@metrodumpster.example")
            .await
            .unwrap(),
        SenderResolution::Resolved(vendor_uuid)
    );
    assert_eq!(
        sender_resolution::resolve(&mut tx, "invoices@harborhauling.example")
            .await
            .unwrap(),
        SenderResolution::Resolved(both_uuid)
    );
    assert_eq!(
        sender_resolution::resolve(&mut tx, "buyer@cedar.example")
            .await
            .unwrap(),
        SenderResolution::Unknown
    );
    tx.rollback().await.unwrap();

    // Idempotent rerun: 0 newly imported.
    let second = run_import(&opts(&db, team_id)).await.unwrap();
    let sa_second = second.table(RAILS_TABLE_SENDER_ADDRESSES).unwrap();
    assert_eq!(sa_second.imported, 0);
    assert_eq!(sa_second.updated, 0);
}
