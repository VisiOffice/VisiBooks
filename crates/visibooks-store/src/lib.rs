//! Postgres storage. Every query about a company's books runs inside a
//! transaction from [`Store::begin`], which row-level security scopes to that
//! company. Feature areas add their own module here (`store/src/<area>.rs`).
//!
//! Queries are runtime `sqlx::query` calls, never the `query!` macros (they
//! need a live database at build time).

pub mod access;
pub mod accounts;
pub mod agent_sessions;
pub mod ar_aging;
pub mod attachments;
pub mod automation;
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

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub type Tx = Transaction<'static, Postgres>;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

impl Store {
    /// Connects and runs pending migrations.
    pub async fn connect(database_url: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new().max_connections(10).connect(database_url).await?;
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// A transaction scoped to one company by row-level security.
    pub async fn begin(&self, company_id: Uuid) -> anyhow::Result<Tx> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    /// A `REPEATABLE READ, READ ONLY` transaction scoped to one company by
    /// row-level security, so every query inside sees one consistent MVCC
    /// snapshot of the company's books.
    pub async fn begin_repeatable_read_only(&self, company_id: Uuid) -> anyhow::Result<Tx> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    /// A transaction with no company scope: only the access tables (people,
    /// companies, grants, agent keys) are visible. Company tables return no rows.
    pub async fn begin_unscoped(&self) -> anyhow::Result<Tx> {
        Ok(self.pool.begin().await?)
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
