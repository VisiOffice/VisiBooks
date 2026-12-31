//! Postgres storage. Every query about a company's books runs inside a
//! transaction from [`Store::begin`], which row-level security scopes to that
//! company. Feature areas add their own module here (`store/src/<area>.rs`).
//!
//! Queries are runtime `sqlx::query` calls, never the `query!` macros (they
//! need a live database at build time).

pub mod access;
pub mod accounts;
pub mod agent_runs;
pub mod agent_sessions;
pub mod ar_aging;
pub mod attachments;
pub mod automation;
pub mod balance_checks;
pub mod bank_transactions;
pub mod billing_plans;
pub mod bills;
pub mod business_contexts;
pub mod clearing;
pub mod company_policies;
pub mod connections;
pub mod contact_statement;
pub mod contacts;
pub mod credit_notes;
pub mod csv_uploads;
pub mod debit_notes;
pub mod digests;
pub mod email_ingest;
pub mod events;
pub mod exceptions;
pub mod existing_entry_match;
pub mod feed_csv_uploads;
pub mod feed_health;
pub mod feed_overlaps;
pub mod fixed_assets;
pub mod import;
pub mod inventory;
pub mod invoices;
pub mod journal;
pub mod ledger_checks;
pub mod ledger_exports;
pub mod lineage;
pub mod loan_payments;
pub mod loans;
pub mod mail;
pub mod merchant_mappings;
pub mod mutation_decisions;
pub mod notifications;
pub mod opening_balances;
pub mod payments;
pub mod payvy;
pub mod periods;
pub mod pl_explanation;
pub mod proposals;
pub mod receipt_coverage;
pub mod receipts;
pub mod reconciliations;
pub mod recurring;
pub mod reminders;
pub mod reports;
pub mod rules;
pub mod scheduler;
pub mod search;
pub mod segments;
pub mod sender_resolution;
pub mod services;
pub mod settings;
pub mod statement_schedules;
pub mod stripe_connect;
pub mod stripe_payouts;
pub mod suite_membership;
pub mod tax_documents;
pub mod tax_rates;
pub mod transfers;
pub mod vendor_1099;
pub mod vendor_credits;
pub mod vendor_payments;
pub mod webhooks;

use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub type Tx = Transaction<'static, Postgres>;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Postgres SQLSTATE `query_canceled`, raised when `statement_timeout` expires.
const PG_QUERY_CANCELED: &str = "57014";

/// Default maximum Postgres connections per server process.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 20;
/// Default time to wait when acquiring a connection from the pool.
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default Postgres `statement_timeout` applied locally to request transactions.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection pool and transaction timeout settings for [`Store`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    pub max_connections: u32,
    pub acquire_timeout: Duration,
    /// Transaction-local Postgres `statement_timeout`. `None` (or zero duration)
    /// disables the per-transaction timeout.
    pub statement_timeout: Option<Duration>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            statement_timeout: Some(DEFAULT_STATEMENT_TIMEOUT),
        }
    }
}

/// Returns `true` when `err` is Postgres SQLSTATE `57014` (`query_canceled`,
/// raised on `statement_timeout`).
pub fn is_statement_timeout_sqlx(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db) if db.code().as_deref() == Some(PG_QUERY_CANCELED)
    )
}

/// Walks an [`anyhow::Error`] chain and returns `true` if any cause is a
/// Postgres statement timeout (`57014`).
pub fn is_statement_timeout_anyhow(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<sqlx::Error>()
            .is_some_and(is_statement_timeout_sqlx)
    })
}

fn timeout_ms_string(timeout: Option<Duration>) -> Option<String> {
    let dur = timeout.filter(|d| !d.is_zero())?;
    let ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX).max(1);
    Some(format!("{ms}ms"))
}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    statement_timeout: Option<Duration>,
}

impl Store {
    /// Connects with [`PoolConfig::default`] pool sizing but **no**
    /// `statement_timeout`, and runs pending migrations.
    ///
    /// Batch callers (the Rails importer, import verification, tests) use this
    /// and must not have long bulk statements cancelled. The HTTP server opts
    /// in to the request statement timeout through [`Store::connect_with_config`].
    pub async fn connect(database_url: &str) -> anyhow::Result<Self> {
        Self::connect_with_config(
            database_url,
            PoolConfig {
                statement_timeout: None,
                ..PoolConfig::default()
            },
        )
        .await
    }

    /// Connects with explicit [`PoolConfig`] and runs pending migrations.
    pub async fn connect_with_config(database_url: &str, config: PoolConfig) -> anyhow::Result<Self> {
        let store = Self::connect_with_config_without_migrations(database_url, config).await?;
        store.migrate().await?;
        Ok(store)
    }

    /// Connects to Postgres with [`PoolConfig::default`] pool sizing and no
    /// `statement_timeout`, without running database migrations.
    ///
    /// Used when migrations are executed as an explicit deploy step
    /// (`visibooks-server migrate`) with `VISIBOOKS_MIGRATE_ON_BOOT=false`.
    pub async fn connect_without_migrations(database_url: &str) -> anyhow::Result<Self> {
        Self::connect_with_config_without_migrations(
            database_url,
            PoolConfig {
                statement_timeout: None,
                ..PoolConfig::default()
            },
        )
        .await
    }

    /// Connects with explicit [`PoolConfig`] without running migrations.
    pub async fn connect_with_config_without_migrations(
        database_url: &str,
        config: PoolConfig,
    ) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(config.max_connections.max(1))
            .acquire_timeout(config.acquire_timeout)
            .connect(database_url)
            .await?;
        Ok(Self {
            pool,
            statement_timeout: config.statement_timeout.filter(|d| !d.is_zero()),
        })
    }

    /// Returns a clone of this [`Store`] handle using `timeout` as the
    /// transaction-local `statement_timeout` for subsequent transactions.
    pub fn with_statement_timeout(&self, timeout: Option<Duration>) -> Self {
        Self {
            pool: self.pool.clone(),
            statement_timeout: timeout.filter(|d| !d.is_zero()),
        }
    }

    pub fn statement_timeout(&self) -> Option<Duration> {
        self.statement_timeout
    }

    /// Runs pending VisiBooks database migrations against the connected pool.
    pub async fn migrate(&self) -> anyhow::Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    /// Runs pending VisiBooks database migrations up to and including `target_version`.
    pub async fn migrate_to(&self, target_version: i64) -> anyhow::Result<()> {
        anyhow::ensure!(
            MIGRATOR.version_exists(target_version),
            "unknown migration version {target_version}"
        );
        MIGRATOR.run_to(target_version, &self.pool).await?;
        Ok(())
    }

    /// Runs all VisiBooks database migrations strictly before `target_version`.
    pub async fn migrate_before(&self, target_version: i64) -> anyhow::Result<()> {
        anyhow::ensure!(
            MIGRATOR.version_exists(target_version),
            "unknown migration version {target_version}"
        );
        MIGRATOR.run_to(target_version - 1, &self.pool).await?;
        Ok(())
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// A transaction scoped to one company by row-level security.
    pub async fn begin(&self, company_id: Uuid) -> anyhow::Result<Tx> {
        let mut tx = self.pool.begin().await?;
        if let Some(timeout_str) = timeout_ms_string(self.statement_timeout) {
            sqlx::query(
                "SELECT set_config('visibooks.company_id', $1, true),
                        set_config('statement_timeout', $2, true)",
            )
            .bind(company_id.to_string())
            .bind(timeout_str)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
                .bind(company_id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        Ok(tx)
    }

    /// A `REPEATABLE READ, READ ONLY` transaction scoped to one company by
    /// row-level security, so every query inside sees one consistent MVCC
    /// snapshot of the company's books.
    pub async fn begin_repeatable_read_only(&self, company_id: Uuid) -> anyhow::Result<Tx> {
        self.begin_repeatable_read_only_with_timeout(company_id, self.statement_timeout)
            .await
    }

    /// Same as [`Store::begin_repeatable_read_only`] with an explicit
    /// transaction-local `statement_timeout` override (e.g. a longer limit for
    /// ledger exports).
    pub async fn begin_repeatable_read_only_with_timeout(
        &self,
        company_id: Uuid,
        timeout: Option<Duration>,
    ) -> anyhow::Result<Tx> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        if let Some(timeout_str) = timeout_ms_string(timeout) {
            sqlx::query(
                "SELECT set_config('visibooks.company_id', $1, true),
                        set_config('statement_timeout', $2, true)",
            )
            .bind(company_id.to_string())
            .bind(timeout_str)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
                .bind(company_id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        Ok(tx)
    }

    /// A transaction with no company scope: only the access tables (people,
    /// companies, grants, agent keys) are visible. Company tables return no rows.
    pub async fn begin_unscoped(&self) -> anyhow::Result<Tx> {
        let mut tx = self.pool.begin().await?;
        if let Some(timeout_str) = timeout_ms_string(self.statement_timeout) {
            sqlx::query("SELECT set_config('statement_timeout', $1, true)")
                .bind(timeout_str)
                .execute(&mut *tx)
                .await?;
        }
        Ok(tx)
    }

    pub async fn ping(&self) -> anyhow::Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }
}

/// New ids are UUIDv7: time-ordered, so indexes stay compact.
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}
