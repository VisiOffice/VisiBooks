//! Integration tests for importing Rails `books_connections` and
//! `books_feed_accounts` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sqlx::{PgPool, Row};
use visibooks_domain::Cents;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};
use visibooks_import_rails::importers::connections::{RAILS_TABLE_CONNECTIONS, RAILS_TABLE_FEED_ACCOUNTS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, connections};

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
            let name = format!("vbimpconn_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            active boolean NOT NULL DEFAULT true,
            cash_flow_category varchar,
            is_1099_reportable boolean NOT NULL DEFAULT false,
            parent_id bigint,
            counterparty_entity_id bigint,
            faces_owner boolean NOT NULL DEFAULT false,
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
            credentials jsonb DEFAULT '{}'::jsonb,
            features jsonb NOT NULL DEFAULT '{}'::jsonb,
            last_synced_at timestamp,
            last_error text,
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
            balance_error varchar,
            reconnected_at timestamp,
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
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_supported_connections_skips_legacy_providers_omits_credentials_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();
    let now_naive = fixed_now().naive_utc();

    sqlx::query("INSERT INTO rails.teams (id, name, slug, created_at, updated_at) VALUES ($1, 'Acme', $2, $3, $3)")
        .bind(team_id)
        .bind(format!("acme-{team_id}"))
        .bind(now_naive)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at) VALUES ($1, $2, 'Alice', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("alice-{user_id}"))
    .bind(now_naive)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now_naive)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed GL accounts: cash (asset=0, debit=0), credit card (liability=1, credit=1), expense (expense=4, debit=0).
    let cash_id = next_id();
    let card_id = next_id();
    let expense_id = next_id();
    for (aid, num, name, acct_type, sub_type, nb) in [
        (cash_id, "1000", "Checking", 0i32, Some("cash"), 0i32),
        (card_id, "2100", "Corp Card", 1i32, Some("credit_card"), 1i32),
        (expense_id, "6000", "Supplies", 4i32, None, 0i32),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (
                 id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(acct_type)
        .bind(sub_type)
        .bind(nb)
        .bind(now_naive)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Seed connections:
    // - stripe (2) -> stripe_fc
    // - csv (3) -> csv
    // - mercury (4) -> mercury (with fake credentials that MUST NOT be imported!)
    // - ramp (5) -> ramp
    // - stripe_bal_txn (6) -> stripe_balance
    // - plaid (0), teller (1), rentvine (7) -> skipped with unsupported_provider flag
    // - personal (owner_type='User') and other team -> ignored
    let stripe_conn_id = next_id();
    let csv_conn_id = next_id();
    let mercury_conn_id = next_id();
    let ramp_conn_id = next_id();
    let stripe_bal_conn_id = next_id();
    let plaid_conn_id = next_id();
    let teller_conn_id = next_id();
    let rentvine_conn_id = next_id();
    let personal_conn_id = next_id();
    let other_team_conn_id = next_id();

    for (cid, owner_type, owner_id, name, provider, status, ext_ref, creds, features) in [
        (
            stripe_conn_id,
            "Team",
            team_id,
            "Stripe Bank",
            2i32,
            0i32,
            Some("fcs_1"),
            json!({}),
            json!({ "feed": true }),
        ),
        (
            csv_conn_id,
            "Team",
            team_id,
            "CSV Import",
            3,
            0,
            Some("  "),
            json!({}),
            json!({ "feed": true }),
        ),
        (
            mercury_conn_id,
            "Team",
            team_id,
            "Mercury",
            4,
            3,
            None,
            json!({ "api_key": "fake-rails-mercury-secret" }),
            json!({ "feed": true, "statements": true }),
        ),
        (
            ramp_conn_id,
            "Team",
            team_id,
            "Ramp",
            5,
            0,
            None,
            json!({ "client_id": "fake-id", "client_secret": "fake-secret" }),
            json!({ "feed": true }),
        ),
        (
            stripe_bal_conn_id,
            "Team",
            team_id,
            "Stripe Payouts",
            6,
            2,
            None,
            json!({ "api_key": "fake-rails-stripe-secret" }),
            json!({ "feed": true }),
        ),
        (
            plaid_conn_id,
            "Team",
            team_id,
            "Old Plaid",
            0,
            1,
            None,
            json!({}),
            json!({}),
        ),
        (
            teller_conn_id,
            "Team",
            team_id,
            "Old Teller",
            1,
            1,
            None,
            json!({}),
            json!({}),
        ),
        (
            rentvine_conn_id,
            "Team",
            team_id,
            "Rentvine",
            7,
            0,
            None,
            json!({}),
            json!({}),
        ),
        (
            personal_conn_id,
            "User",
            user_id,
            "Personal",
            3,
            0,
            None,
            json!({}),
            json!({}),
        ),
        (
            other_team_conn_id,
            "Team",
            other_team_id,
            "Other Team",
            3,
            0,
            None,
            json!({}),
            json!({}),
        ),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_connections (
                 id, owner_type, owner_id, name, provider, status, external_ref,
                 credentials, features, last_synced_at, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $10)",
        )
        .bind(cid)
        .bind(owner_type)
        .bind(owner_id)
        .bind(name)
        .bind(provider)
        .bind(status)
        .bind(ext_ref)
        .bind(creds)
        .bind(features)
        .bind(now_naive)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Seed feed accounts:
    // - valid bank feed on Mercury mapped to Checking (balance_minor = 123456)
    // - valid credit_card feed on Ramp mapped to Corp Card
    // - bank feed on Stripe mapped to Expense (type mismatch -> imported unmapped + flagged!)
    // - feed on skipped Plaid connection -> skipped + flagged connection_not_imported
    let fa_merc = next_id();
    let fa_ramp = next_id();
    let fa_mismatch = next_id();
    let fa_plaid = next_id();

    let ext_merc = format!("merc_imp_{fa_merc}");
    let ext_ramp = format!("ramp_card:ent_{fa_ramp}");
    let ext_stripe = format!("fca_imp_{fa_mismatch}");

    for (fid, cid, aid, ext_id, name, kind, mask, bal) in [
        (
            fa_merc,
            mercury_conn_id,
            Some(cash_id),
            ext_merc.as_str(),
            Some("Mercury Checking"),
            0i32,
            Some("1111"),
            Some(123_456i64),
        ),
        (
            fa_ramp,
            ramp_conn_id,
            Some(card_id),
            ext_ramp.as_str(),
            Some("Ramp Card"),
            1i32,
            Some("2222"),
            Some(-45_000i64),
        ),
        (
            fa_mismatch,
            stripe_conn_id,
            Some(expense_id),
            ext_stripe.as_str(),
            None,
            0i32,
            Some("3333"),
            None,
        ),
        (
            fa_plaid,
            plaid_conn_id,
            Some(cash_id),
            "plaid_legacy_1",
            Some("Plaid"),
            0i32,
            None,
            None,
        ),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_feed_accounts (
                 id, connection_id, account_id, external_account_id, name, kind, mask,
                 currency, balance_minor, balance_as_of, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'USD', $8, $9, $9, $9)",
        )
        .bind(fid)
        .bind(cid)
        .bind(aid)
        .bind(ext_id)
        .bind(name)
        .bind(kind)
        .bind(mask)
        .bind(bal)
        .bind(now_naive)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Dry-run commits nothing.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert!(dry.dry_run);

    // Real import.
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();

    let conn_report = first.table(RAILS_TABLE_CONNECTIONS).expect("connections table report");
    assert_eq!(conn_report.imported, 5);
    assert_eq!(conn_report.updated, 0);
    assert_eq!(conn_report.skipped, 3); // plaid, teller, rentvine

    // Unsupported providers flagged.
    let unsupported: Vec<i64> = first
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_CONNECTIONS && f.code == "unsupported_provider")
        .map(|f| f.rails_id)
        .collect();
    assert_eq!(unsupported, vec![plaid_conn_id, teller_conn_id, rentvine_conn_id]);

    // Credentialed providers flagged to re-enter credentials at cutover.
    let cred_flags: Vec<_> = first
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_CONNECTIONS && f.code == "credentials_not_imported")
        .collect();
    assert_eq!(cred_flags.len(), 3); // mercury, ramp, stripe_balance
    for f in &cred_flags {
        assert!(f.reason.contains("re-enter credentials at cutover"), "{}", f.reason);
    }

    let fa_report = first
        .table(RAILS_TABLE_FEED_ACCOUNTS)
        .expect("feed_accounts table report");
    assert_eq!(fa_report.imported, 3);
    assert_eq!(fa_report.updated, 0);
    assert_eq!(fa_report.skipped, 1); // plaid child feed
    assert!(first.flagged.iter().any(|f| f.table == RAILS_TABLE_FEED_ACCOUNTS
        && f.rails_id == fa_plaid
        && f.code == "connection_not_imported"));
    assert!(first.flagged.iter().any(|f| f.table == RAILS_TABLE_FEED_ACCOUNTS
        && f.rails_id == fa_mismatch
        && f.code == "feed_account_type_mismatch"));

    // Verify target database contents.
    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let imported_conns = connections::list_connections(&mut tx, None, None).await.unwrap();
    assert_eq!(imported_conns.len(), 5);

    // Zero credentials rows exist for this company.
    let cred_count: i64 = sqlx::query("SELECT count(*) AS n FROM connection_credentials")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("n");
    assert_eq!(cred_count, 0);

    let merc = imported_conns.iter().find(|c| c.provider == Provider::Mercury).unwrap();
    assert_eq!(merc.status, ConnectionStatus::PendingData);
    assert_eq!(merc.features.get("statements"), Some(&true));
    let merc_feeds = connections::list_feed_accounts_for_connection(&mut tx, merc.id)
        .await
        .unwrap();
    assert_eq!(merc_feeds.len(), 1);
    assert_eq!(merc_feeds[0].kind, FeedAccountKind::Bank);
    assert_eq!(merc_feeds[0].balance_cents, Some(Cents(123_456)));
    assert!(merc_feeds[0].account_id.is_some());

    let stripe = imported_conns
        .iter()
        .find(|c| c.provider == Provider::StripeFc)
        .unwrap();
    let stripe_feeds = connections::list_feed_accounts_for_connection(&mut tx, stripe.id)
        .await
        .unwrap();
    assert_eq!(stripe_feeds.len(), 1);
    // Mismatched GL account was imported unmapped, and null name fell back to external_account_id.
    assert!(stripe_feeds[0].account_id.is_none());
    assert_eq!(stripe_feeds[0].name, ext_stripe);

    let csv_conn = imported_conns.iter().find(|c| c.provider == Provider::Csv).unwrap();
    assert!(csv_conn.external_ref.is_none());
    tx.rollback().await.unwrap();

    // Idempotent rerun: 0 imported, 0 updated, 8 skipped (5 unchanged + 3 unsupported) for connections,
    // and 0 imported, 0 updated, 4 skipped (3 unchanged + 1 unimported-parent) for feed_accounts.
    let second = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let conn_report2 = second.table(RAILS_TABLE_CONNECTIONS).unwrap();
    assert_eq!(conn_report2.imported, 0);
    assert_eq!(conn_report2.updated, 0);
    assert_eq!(conn_report2.skipped, 8);

    let fa_report2 = second.table(RAILS_TABLE_FEED_ACCOUNTS).unwrap();
    assert_eq!(fa_report2.imported, 0);
    assert_eq!(fa_report2.updated, 0);
    assert_eq!(fa_report2.skipped, 4);
}
