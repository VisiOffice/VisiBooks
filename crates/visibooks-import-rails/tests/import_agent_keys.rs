//! Integration tests for importing Rails `api_keys` and `api_key_entity_grants`
//! via `visibooks-import-rails`, including scope translation, per-company
//! `read_only` policy, re-issue flags, multi-company portfolio keys, and
//! `agent_proposals.proposed_by` linkage.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use visibooks_domain::permissions::Permission;
use visibooks_import_rails::importers::agent_keys::RAILS_TABLE_API_KEYS;
use visibooks_import_rails::importers::agent_proposals::RAILS_TABLE_AGENT_PROPOSALS;
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, access, import, proposals};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(60_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 1, 10, 0, 0).unwrap()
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
            let name = format!("vbimpkeys_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
        "CREATE TABLE IF NOT EXISTS rails.api_key_entity_grants (
            id bigint PRIMARY KEY,
            api_key_id bigint NOT NULL,
            team_id bigint NOT NULL,
            policy jsonb NOT NULL DEFAULT '{}'::jsonb,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL,
            UNIQUE (api_key_id, team_id)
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
            edit_revision bigint NOT NULL DEFAULT 0,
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
            position integer,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_agent_proposals (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            api_key_id bigint NOT NULL,
            verb varchar NOT NULL,
            title varchar,
            rationale text NOT NULL,
            payload jsonb NOT NULL DEFAULT '{}'::jsonb,
            preview jsonb NOT NULL DEFAULT '{}'::jsonb,
            status integer NOT NULL DEFAULT 0,
            result jsonb NOT NULL DEFAULT '{}'::jsonb,
            reviewed_by_user_id bigint,
            reviewed_at timestamp,
            executed_at timestamp,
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

async fn insert_user(pool: &PgPool, email: &str, name: &str) -> i64 {
    let id = next_id();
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
    id
}

async fn insert_membership(pool: &PgPool, team_id: i64, user_id: i64) {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

struct RailsApiKeySeed<'a> {
    user_id: i64,
    name: &'a str,
    scopes: Value,
    books_owner: Option<(&'a str, i64)>,
    expires_at: Option<DateTime<Utc>>,
    paused_at: Option<DateTime<Utc>>,
    paused_by_id: Option<i64>,
    revoked_at: Option<DateTime<Utc>>,
    revoked_by_id: Option<i64>,
    last_used_at: Option<DateTime<Utc>>,
}

async fn insert_api_key(pool: &PgPool, seed: RailsApiKeySeed<'_>) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.api_keys (
             id, user_id, name, key_prefix, key_digest, scopes,
             books_owner_type, books_owner_id, expires_at,
             paused_at, paused_by_id, revoked_at, revoked_by_id,
             last_used_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, $8, $9,
             $10, $11, $12, $13,
             $14, $15, $15
         )",
    )
    .bind(id)
    .bind(seed.user_id)
    .bind(seed.name)
    .bind(format!("vk_{id:09}"))
    .bind(format!("legacy_digest_{id}"))
    .bind(seed.scopes)
    .bind(seed.books_owner.map(|(t, _)| t))
    .bind(seed.books_owner.map(|(_, oid)| oid))
    .bind(seed.expires_at.map(|t| t.naive_utc()))
    .bind(seed.paused_at.map(|t| t.naive_utc()))
    .bind(seed.paused_by_id)
    .bind(seed.revoked_at.map(|t| t.naive_utc()))
    .bind(seed.revoked_by_id)
    .bind(seed.last_used_at.map(|t| t.naive_utc()))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_entity_grant(pool: &PgPool, api_key_id: i64, team_id: i64, policy: Value) {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.api_key_entity_grants (id, api_key_id, team_id, policy, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(api_key_id)
    .bind(team_id)
    .bind(policy)
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool, now: DateTime<Utc>) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now,
    }
}

#[tokio::test]
async fn imports_keys_grants_policies_scopes_reissue_flags_and_links_proposals() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_a = insert_team(&db.pool, "Alpha Co").await;
    let team_b = insert_team(&db.pool, "Beta Co").await;
    let alice_id = insert_user(&db.pool, "alice@alpha.test", "Alice Admin").await;
    insert_membership(&db.pool, team_a, alice_id).await;
    insert_membership(&db.pool, team_b, alice_id).await;

    let now = fixed_now();
    let future_exp = now + Duration::days(60);
    let past_used = now - Duration::hours(4);
    let paused_ts = now - Duration::days(2);
    let revoked_ts = now - Duration::days(10);

    // 1. Portfolio key reaching BOTH team_a (full) and team_b (read_only), also bound to team_a
    //    (verifying deduplication on team_a and distinct hashes across companies).
    let portfolio_key = insert_api_key(
        &db.pool,
        RailsApiKeySeed {
            user_id: alice_id,
            name: "Bookkeeper Connector",
            scopes: json!(["agent:read", "agent:context", "agent:journal", "agent:allocate"]),
            books_owner: Some(("Team", team_a)),
            expires_at: Some(future_exp),
            paused_at: None,
            paused_by_id: None,
            revoked_at: None,
            revoked_by_id: None,
            last_used_at: Some(past_used),
        },
    )
    .await;
    insert_entity_grant(&db.pool, portfolio_key, team_a, json!({})).await;
    insert_entity_grant(&db.pool, portfolio_key, team_b, json!({ "write": "read_only" })).await;

    // 2. Paused legacy-scoped key reaching team_a via grant with read_only policy.
    let paused_legacy_key = insert_api_key(
        &db.pool,
        RailsApiKeySeed {
            user_id: alice_id,
            name: "Legacy Script",
            scopes: json!(["read", "write"]),
            books_owner: None,
            expires_at: None,
            paused_at: Some(paused_ts),
            paused_by_id: Some(alice_id),
            revoked_at: None,
            revoked_by_id: None,
            last_used_at: None,
        },
    )
    .await;
    insert_entity_grant(&db.pool, paused_legacy_key, team_a, json!({ "write": "read_only" })).await;

    // 3. Already-revoked key bound to team_a (should keep original revoked_at and NOT flag reissue_needed).
    let already_revoked_key = insert_api_key(
        &db.pool,
        RailsApiKeySeed {
            user_id: alice_id,
            name: "Retired Bot",
            scopes: json!(["admin"]),
            books_owner: Some(("Team", team_a)),
            expires_at: None,
            paused_at: None,
            paused_by_id: None,
            revoked_at: Some(revoked_ts),
            revoked_by_id: Some(alice_id),
            last_used_at: None,
        },
    )
    .await;

    // 4. Personal-only key (bound to User, no grant on team_a) -> must NOT be imported into team_a.
    let _personal_only_key = insert_api_key(
        &db.pool,
        RailsApiKeySeed {
            user_id: alice_id,
            name: "Personal Ledger Key",
            scopes: json!(["agent:read"]),
            books_owner: Some(("User", alice_id)),
            expires_at: None,
            paused_at: None,
            paused_by_id: None,
            revoked_at: None,
            revoked_by_id: None,
            last_used_at: None,
        },
    )
    .await;

    // 5. Bad row (non-existent user_id) -> must be skipped and flagged without aborting.
    let orphan_key = insert_api_key(
        &db.pool,
        RailsApiKeySeed {
            user_id: 999_999_999,
            name: "Orphan Key",
            scopes: json!(["agent:read"]),
            books_owner: Some(("Team", team_a)),
            expires_at: None,
            paused_at: None,
            paused_by_id: None,
            revoked_at: None,
            revoked_by_id: None,
            last_used_at: None,
        },
    )
    .await;

    // Seed a decided proposal on team_a created by `portfolio_key` to verify `proposed_by` linkage.
    let prop_id = next_id();
    let ts = now.naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_agent_proposals (
             id, owner_type, owner_id, api_key_id, verb, title, rationale,
             payload, preview, status, result, reviewed_by_user_id,
             reviewed_at, executed_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, $3, 'automation', 'Historical rule',
             'Imported proposal should link back to the imported agent key.',
             '{}'::jsonb, '{}'::jsonb, 1, '{}'::jsonb, $4,
             $5, $5, $5, $5
         )",
    )
    .bind(prop_id)
    .bind(team_a)
    .bind(portfolio_key)
    .bind(alice_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls everything back.
    let dry = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_a, true, now),
        default_importers(),
    )
    .await
    .expect("dry run succeeds");
    assert_eq!(dry.table(RAILS_TABLE_API_KEYS).unwrap().imported, 3);
    assert_eq!(dry.table(RAILS_TABLE_API_KEYS).unwrap().skipped, 1);

    // Real import for team_a.
    let rep_a = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_a, false, now),
        default_importers(),
    )
    .await
    .expect("import team_a succeeds");
    let keys_rep_a = rep_a.table(RAILS_TABLE_API_KEYS).unwrap();
    assert_eq!(keys_rep_a.imported, 3);
    assert_eq!(keys_rep_a.skipped, 1);

    // Verify flags on team_a: portfolio_key and paused_legacy_key need re-issue,
    // already_revoked_key does NOT need re-issue (only admin_scope_downgraded),
    // orphan_key is flagged missing_user.
    let api_key_flags: Vec<(i64, &str)> = rep_a
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_API_KEYS)
        .map(|f| (f.rails_id, f.code.as_str()))
        .collect();
    assert!(api_key_flags.contains(&(portfolio_key, "reissue_needed")));
    assert!(api_key_flags.contains(&(paused_legacy_key, "reissue_needed")));
    assert!(api_key_flags.contains(&(paused_legacy_key, "legacy_write_scope_narrowed")));
    assert!(api_key_flags.contains(&(already_revoked_key, "admin_scope_downgraded")));
    assert!(!api_key_flags.contains(&(already_revoked_key, "reissue_needed")));
    assert!(api_key_flags.contains(&(orphan_key, "missing_user")));

    let reissue_reason = &rep_a
        .flagged
        .iter()
        .find(|f| f.rails_id == portfolio_key && f.code == "reissue_needed")
        .unwrap()
        .reason;
    assert!(
        reissue_reason.contains("re-issue needed"),
        "flag message must clearly say re-issue needed: {reissue_reason}"
    );

    // Inspect imported rows for team_a.
    let mut tx = db.store.begin(rep_a.company_id).await.unwrap();
    let key_map_a = import::all_for_table(&mut tx, rep_a.company_id, RAILS_TABLE_API_KEYS)
        .await
        .unwrap();
    let user_map_a = import::all_for_table(&mut tx, rep_a.company_id, RAILS_TABLE_USERS)
        .await
        .unwrap();
    let prop_map_a = import::all_for_table(&mut tx, rep_a.company_id, RAILS_TABLE_AGENT_PROPOSALS)
        .await
        .unwrap();

    let alice_uuid = user_map_a[&alice_id];
    let k_port = access::get_agent_key(&mut tx, rep_a.company_id, key_map_a[&portfolio_key])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(k_port.name, "Bookkeeper Connector");
    assert_eq!(
        k_port.scopes,
        vec![Permission::Read, Permission::Prepare, Permission::Post]
    );
    assert!(!k_port.read_only);
    assert_eq!(k_port.expires_at, Some(future_exp));
    assert_eq!(k_port.last_used_at, Some(past_used));
    assert_eq!(k_port.revoked_at, Some(now));
    assert_eq!(k_port.created_by, alice_uuid);

    let k_paused = access::get_agent_key(&mut tx, rep_a.company_id, key_map_a[&paused_legacy_key])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(k_paused.scopes, vec![Permission::Read, Permission::Prepare]);
    assert!(k_paused.read_only);
    assert_eq!(k_paused.paused_at, Some(paused_ts));
    assert_eq!(k_paused.paused_by, Some(alice_uuid));
    assert_eq!(k_paused.revoked_at, Some(now));

    let k_rev = access::get_agent_key(&mut tx, rep_a.company_id, key_map_a[&already_revoked_key])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        k_rev.scopes,
        vec![Permission::Read, Permission::Prepare, Permission::Post]
    );
    assert_eq!(k_rev.revoked_at, Some(revoked_ts));
    assert_eq!(k_rev.revoked_by, Some(alice_uuid));

    // Proposal `proposed_by` is linked to the imported agent key!
    let imported_prop = proposals::get(&mut tx, prop_map_a[&prop_id]).await.unwrap().unwrap();
    assert_eq!(imported_prop.proposed_by, Some(k_port.id));
    assert_eq!(imported_prop.proposed_by_name.as_deref(), Some("Bookkeeper Connector"));
    tx.rollback().await.unwrap();

    // Import team_b: the SAME portfolio key imports as a second per-company Rust key with read_only = true!
    let rep_b = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_b, false, now),
        default_importers(),
    )
    .await
    .expect("import team_b succeeds");
    assert_eq!(rep_b.table(RAILS_TABLE_API_KEYS).unwrap().imported, 1);

    let mut tx_b = db.store.begin(rep_b.company_id).await.unwrap();
    let key_map_b = import::all_for_table(&mut tx_b, rep_b.company_id, RAILS_TABLE_API_KEYS)
        .await
        .unwrap();
    let k_port_b = access::get_agent_key(&mut tx_b, rep_b.company_id, key_map_b[&portfolio_key])
        .await
        .unwrap()
        .unwrap();
    assert_ne!(k_port_b.id, k_port.id);
    assert!(k_port_b.read_only, "team_b grant had read_only policy");
    tx_b.rollback().await.unwrap();

    // Legacy key_digest was never copied into agent_keys.key_hash.
    let hash_a: Vec<u8> = sqlx::query("SELECT key_hash FROM agent_keys WHERE id = $1")
        .bind(k_port.id)
        .fetch_one(db.store.pool())
        .await
        .unwrap()
        .get("key_hash");
    assert_ne!(hash_a, format!("legacy_digest_{portfolio_key}").as_bytes());

    // Idempotent rerun at a later timestamp produces 0 imported, 0 updated.
    let rerun = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_a, false, now + Duration::hours(6)),
        default_importers(),
    )
    .await
    .expect("rerun succeeds");
    let rerun_keys = rerun.table(RAILS_TABLE_API_KEYS).unwrap();
    assert_eq!(rerun_keys.imported, 0);
    assert_eq!(rerun_keys.updated, 0);
    assert_eq!(rerun_keys.skipped, 4); // 3 unchanged + 1 orphan skipped

    // Updating a key's policy in Rails triggers an update on rerun.
    sqlx::query("UPDATE rails.api_key_entity_grants SET policy = '{\"write\":\"read_only\"}'::jsonb WHERE api_key_id = $1 AND team_id = $2")
        .bind(portfolio_key)
        .bind(team_a)
        .execute(&db.pool)
        .await
        .unwrap();

    let rerun_updated = run_import_on_pools(
        &db.pool,
        &db.store,
        &opts_for(&db, team_a, false, now + Duration::hours(7)),
        default_importers(),
    )
    .await
    .expect("rerun after update succeeds");
    assert_eq!(rerun_updated.table(RAILS_TABLE_API_KEYS).unwrap().updated, 1);

    let mut tx_after = db.store.begin(rep_a.company_id).await.unwrap();
    let k_after = access::get_agent_key(&mut tx_after, rep_a.company_id, k_port.id)
        .await
        .unwrap()
        .unwrap();
    assert!(k_after.read_only);
    tx_after.rollback().await.unwrap();
}
