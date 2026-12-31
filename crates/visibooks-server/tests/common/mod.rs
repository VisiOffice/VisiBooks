//! Test harness. Every test process gets its own fresh database (created
//! through `TEST_DATABASE_URL`, migrated once), and every test makes its own
//! companies, so tests run in parallel without seeing each other.
//!
//! Without `TEST_DATABASE_URL` a test prints `skipping:` and passes; CI fails
//! the build if any test skipped.
#![allow(dead_code)]

use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};
use visibooks_server::commands::{self, CommandError, Mode};
use visibooks_server::{Actor, AppState, confirm::ConfirmKey};
use visibooks_store::{Store, access};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static CREATED: Mutex<bool> = Mutex::new(false);

// Tests run on separate current-thread runtimes, so a std mutex held across
// the create is fine and keeps the database created exactly once.
#[allow(clippy::await_holding_lock)]
async fn database_url() -> Option<String> {
    let base = std::env::var("TEST_DATABASE_URL").ok()?;
    let url = DB_URL
        .get_or_init(|| {
            let name = format!("vbt_{}_{}", std::process::id(), Utc::now().timestamp_millis());
            let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
            Some(format!("{prefix}/{name}"))
        })
        .clone()?;
    {
        let mut created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
        if !*created {
            let name = url.rsplit_once('/').unwrap().1;
            let admin = sqlx::PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .expect("create test database");
            admin.close().await;
            *created = true;
        }
    }
    Some(url)
}

pub struct TestApp {
    pub state: AppState,
    pub store: Store,
    now: Arc<Mutex<DateTime<Utc>>>,
    _blob_dir: tempfile::TempDir,
}

impl TestApp {
    /// None (and a `skipping:` line) when no test database is configured.
    pub async fn new() -> Option<TestApp> {
        let Some(url) = database_url().await else {
            println!("skipping: TEST_DATABASE_URL is not set");
            return None;
        };
        let store = Store::connect(&url).await.expect("connect test database");
        let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap()));
        let clock_now = now.clone();
        let confirm = ConfirmKey::new(&[7u8; 32]);
        let blob_dir = tempfile::tempdir().expect("create temp blob dir");
        let download_key = visibooks_server::storage::DownloadSigningKey::from_subkey(
            confirm.derive_subkey(b"visibooks-blob-download-v1"),
        );
        let mut state = AppState::new(store.clone(), confirm);
        state.blobs = Arc::new(visibooks_server::storage::LocalBlobStore::new(
            blob_dir.path(),
            download_key,
        ));
        state.clock = Arc::new(move || *clock_now.lock().unwrap());
        state.dev_auth = true;
        Some(TestApp {
            state,
            store,
            now,
            _blob_dir: blob_dir,
        })
    }

    pub fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap()
    }

    pub fn set_now(&self, t: DateTime<Utc>) {
        *self.now.lock().unwrap() = t;
    }

    pub async fn person(&self, name: &str) -> Actor {
        let mut tx = self.store.begin_unscoped().await.unwrap();
        let subject = Uuid::new_v4().to_string();
        let p = access::upsert_person(
            &mut tx,
            "https://issuer.test",
            &subject,
            &format!("{subject}@example.test"),
            name,
            self.now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        Actor::Person { person_id: p.id }
    }

    /// A new company owned by `owner`.
    pub async fn company(&self, owner: &Actor) -> Uuid {
        let Actor::Person { person_id } = owner else {
            panic!("owner must be a person")
        };
        let mut tx = self.store.begin_unscoped().await.unwrap();
        let c = access::create_company(&mut tx, "Test Company", *person_id, self.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        c.id
    }

    /// Opens a company's books with no opening balances ("start fresh") from
    /// `ledger_start_date`, as a person does before posting. Posting refuses
    /// with `ledger_start_date_missing` until this (or a real opening balance)
    /// is saved. Also creates the start month's period.
    pub async fn open_books(&self, actor: &Actor, company: Uuid, ledger_start_date: &str) {
        Self::ok(
            self.confirm(
                actor,
                company,
                "opening_balance.save",
                serde_json::json!({ "ledger_start_date": ledger_start_date, "lines": [] }),
            )
            .await,
        );
    }

    pub async fn grant(&self, company: Uuid, person: &Actor, role: Role) {
        let Actor::Person { person_id } = person else {
            panic!("must be a person")
        };
        let mut tx = self.store.begin_unscoped().await.unwrap();
        access::set_grant(&mut tx, company, *person_id, role, self.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// An agent key on `company`; returns the actor and the raw key.
    pub async fn agent(&self, company: Uuid, owner: &Actor, scopes: &[Permission]) -> (Actor, String) {
        let Actor::Person { person_id } = owner else {
            panic!("owner must be a person")
        };
        let (key, hash) = visibooks_server::auth::new_agent_key();
        let mut tx = self.store.begin_unscoped().await.unwrap();
        let k = access::create_agent_key(&mut tx, company, "test agent", &hash, scopes, *person_id, self.now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (
            Actor::Agent {
                key_id: k.id,
                company_id: company,
                scopes: scopes.to_vec(),
                read_only: false,
            },
            key,
        )
    }

    pub async fn run(&self, actor: &Actor, company: Uuid, name: &str, input: Value) -> Result<Value, CommandError> {
        commands::run(
            &self.state,
            actor,
            company,
            name,
            input,
            Mode::Commit { confirm_token: None },
        )
        .await
    }

    pub async fn preview(&self, actor: &Actor, company: Uuid, name: &str, input: Value) -> Result<Value, CommandError> {
        commands::run(&self.state, actor, company, name, input, Mode::Preview).await
    }

    /// Preview, then commit with the returned token.
    pub async fn confirm(&self, actor: &Actor, company: Uuid, name: &str, input: Value) -> Result<Value, CommandError> {
        let p = self.preview(actor, company, name, input.clone()).await?;
        let token = p["confirm_token"]
            .as_str()
            .expect("confirmed command returns a confirm_token")
            .to_owned();
        commands::run(
            &self.state,
            actor,
            company,
            name,
            input,
            Mode::Commit {
                confirm_token: Some(token),
            },
        )
        .await
    }

    pub fn ok(v: Result<Value, CommandError>) -> Value {
        v.unwrap_or_else(|e| panic!("command failed: {} ({})", e, e.code()))
    }

    pub async fn run_in_run(
        &self,
        actor: &Actor,
        company: Uuid,
        name: &str,
        input: Value,
        run_id: Uuid,
    ) -> Result<Value, CommandError> {
        commands::run_with_run_id(
            &self.state,
            actor,
            company,
            name,
            input,
            Mode::Commit { confirm_token: None },
            Some(run_id),
        )
        .await
    }
}

pub fn code(r: Result<Value, CommandError>) -> &'static str {
    match r {
        Ok(v) => panic!("expected an error, got {v}"),
        Err(e) => e.code(),
    }
}

pub fn empty() -> Value {
    json!({})
}

static MIGRATION_DB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Backfill test harness: creates an isolated database through the non-bypass
/// app role (`TEST_DATABASE_URL`), migrates step by step via `sqlx`'s
/// `MIGRATOR` up to just before `target_version`, lets the test seed rows for
/// multiple companies through the app role with `visibooks.company_id` set,
/// and then runs the remaining migrations.
pub struct MigrationTestDb {
    pub store: Store,
    admin_url: String,
    db_name: String,
}

impl MigrationTestDb {
    /// Creates a fresh database and migrates it up to just before
    /// `target_version` (using `sqlx::migrate::Migrator::run_to`). Returns
    /// `None` (with a `skipping:` line) when `TEST_DATABASE_URL` is unset.
    pub async fn before(target_version: i64) -> Option<Self> {
        let Some(base) = std::env::var("TEST_DATABASE_URL").ok() else {
            println!("skipping: TEST_DATABASE_URL is not set");
            return None;
        };
        let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
        let seq = MIGRATION_DB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let db_name = format!(
            "vbt_mig_{}_{}_{}",
            std::process::id(),
            seq,
            Utc::now().timestamp_millis()
        );
        let db_url = format!("{prefix}/{db_name}");

        let admin = sqlx::PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
        let role_row = sqlx::query("SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user")
            .fetch_one(&admin)
            .await
            .expect("inspect current_user role");
        assert!(
            !sqlx::Row::get::<bool, _>(&role_row, "rolsuper"),
            "backfill harness must connect as a non-superuser app role"
        );
        assert!(
            !sqlx::Row::get::<bool, _>(&role_row, "rolbypassrls"),
            "backfill harness must connect as a NOBYPASSRLS app role"
        );

        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
            .execute(&admin)
            .await
            .expect("create migration test database");
        admin.close().await;

        let store = Store::connect_without_migrations(&db_url)
            .await
            .expect("connect migration test database");
        store
            .migrate_before(target_version)
            .await
            .expect("migrate database up to before target_version");

        Some(Self {
            store,
            admin_url: base,
            db_name,
        })
    }

    /// Runs pending migrations up to and including `target_version`.
    pub async fn run_to(&self, target_version: i64) -> anyhow::Result<()> {
        self.store.migrate_to(target_version).await
    }

    /// Runs all remaining pending migrations through the latest version.
    pub async fn run_remaining(&self) -> anyhow::Result<()> {
        self.store.migrate().await
    }

    /// Inserts a minimal `companies` row directly (valid from the foundation
    /// migration onward) so tests can seed company-scoped tables under RLS.
    pub async fn seed_company(&self, name: &str, now: DateTime<Utc>) -> Uuid {
        let id = visibooks_store::new_id();
        let mut tx = self.store.begin_unscoped().await.unwrap();
        sqlx::query("INSERT INTO companies (id, name, created_at) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(name)
            .bind(now)
            .execute(&mut *tx)
            .await
            .expect("seed company");
        tx.commit().await.unwrap();
        id
    }

    /// Opens a transaction as the app role with `visibooks.company_id` set so
    /// RLS policies scope all seeded reads and writes to `company_id`.
    pub async fn begin_company(&self, company_id: Uuid) -> visibooks_store::Tx {
        self.store.begin(company_id).await.unwrap()
    }

    /// Drops this test's isolated database.
    pub async fn cleanup(self) {
        self.store.pool().close().await;
        if let Ok(admin) = sqlx::PgPool::connect(&self.admin_url).await {
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {}", self.db_name)))
                .execute(&admin)
                .await;
            admin.close().await;
        }
    }
}
