//! Import one company from the legacy Rails Postgres database into VisiBooks.
//!
//! The importer reads the Rails database inside a `SET TRANSACTION READ ONLY`
//! transaction and writes into VisiBooks through [`visibooks_store`] in a single
//! transaction per company. It is idempotent and safe to rerun: `import_id_map`
//! maps `(company_id, rails_table, rails_id)` to the target VisiBooks UUID.

pub mod blobs;
pub mod company;
pub mod importers;
pub mod report;
pub mod verify;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::import;
use visibooks_store::{Store, Tx};

pub use blobs::{
    BlobCopier, BlobCopyError, BlobSource, BlobStorageError, BlobTarget, CopiedBlob, CopyBlobRequest, LocalBlobTarget,
    S3BlobClient, S3ClientConfig, VerifiedBlobCopier,
};
pub use importers::{BoxFuture, TableImporter, default_importers, default_importers_with_copier};
pub use report::{FlaggedItem, ImportReport, TableCounts, TableOutcome, TableReport};
pub use verify::{
    ArAgingCurrencyDifference, ArAgingVerification, DifferenceClassification, ExplanationRule,
    GeneralLedgerAccountDifference, GeneralLedgerSnapshot, GeneralLedgerVerification, MappingDifference,
    NotCheckedItem, PeriodVerification, TrialBalanceAmounts, TrialBalanceRowDifference, TrialBalanceTotalsDifference,
    TrialBalanceTotalsSnapshot, TrialBalanceVerification, VERIFY_REPORT_SCHEMA_VERSION, VerifyOptions, VerifyReport,
    VerifySummary, resolve_output_paths, run_verify, run_verify_on_pools, write_verify_outputs,
};

/// Default `people.issuer` assigned to users imported from Rails (which has no
/// OIDC issuer/subject column). Subjects are set to the Rails `users.id`.
pub const DEFAULT_ISSUER: &str = "rails-import";

/// Rails polymorphic `owner_type` for company-owned books tables (`teams.id`).
pub const RAILS_OWNER_TYPE_TEAM: &str = "Team";

/// Configuration for one company import run.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub rails_url: String,
    pub target_url: String,
    pub rails_company_id: i64,
    pub dry_run: bool,
    /// Optional Postgres schema name holding the Rails tables (e.g. `"rails"`
    /// in tests). When `None`, the connection's default `search_path` is used.
    pub rails_schema: Option<String>,
    /// Issuer recorded in `people.issuer` for imported Rails users.
    pub issuer: String,
    /// Clock timestamp for this import run.
    pub now: DateTime<Utc>,
}

/// Shared state passed to every [`TableImporter`] inside a single company import.
pub struct ImportContext {
    /// Read-only transaction on the Rails database (`SET TRANSACTION READ ONLY`).
    pub rails_tx: Tx,
    /// Company-scoped transaction on the VisiBooks database.
    pub target_tx: Tx,
    /// Rails `teams.id` being imported.
    pub rails_company_id: i64,
    /// Rails polymorphic `owner_type` (`"Team"`) for querying `books_*` tables.
    pub rails_owner_type: &'static str,
    /// VisiBooks `companies.id` for this company.
    pub company_id: Uuid,
    /// Clock timestamp for this import run.
    pub now: DateTime<Utc>,
    /// Issuer recorded in `people.issuer` for imported Rails users.
    pub issuer: String,
    /// Whether the target transaction will be rolled back at the end.
    pub dry_run: bool,
    copied_blobs: Vec<(Arc<dyn BlobCopier>, String)>,
}

impl ImportContext {
    /// Registers a target blob key to be deleted (best-effort) if the import
    /// transaction fails and rolls back.
    pub fn defer_blob_delete_on_rollback(&mut self, copier: Arc<dyn BlobCopier>, dest_key: String) {
        self.copied_blobs.push((copier, dest_key));
    }
    /// Looks up the VisiBooks UUID mapped for `(rails_table, rails_id)` in this company.
    pub async fn lookup_id(&mut self, rails_table: &str, rails_id: i64) -> anyhow::Result<Option<Uuid>> {
        import::lookup_id(&mut self.target_tx, self.company_id, rails_table, rails_id).await
    }

    /// Records `(rails_table, rails_id) -> new_id` in `import_id_map` for this company.
    pub async fn record_id(&mut self, rails_table: &str, rails_id: i64, new_id: Uuid) -> anyhow::Result<()> {
        import::record_id(
            &mut self.target_tx,
            self.company_id,
            rails_table,
            rails_id,
            new_id,
            self.now,
        )
        .await
    }

    /// Loads all `(rails_id -> new_id)` entries for `rails_table` in this company.
    pub async fn load_id_map(&mut self, rails_table: &str) -> anyhow::Result<HashMap<i64, Uuid>> {
        import::all_for_table(&mut self.target_tx, self.company_id, rails_table).await
    }

    /// Returns whether `table` exists in the Rails transaction's `search_path`.
    pub async fn rails_table_exists(&mut self, table: &str) -> anyhow::Result<bool> {
        let oid: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(table)
            .fetch_optional(&mut *self.rails_tx)
            .await?
            .flatten();
        Ok(oid.is_some())
    }

    /// Returns whether `column` exists on `table` in the Rails transaction's `search_path`.
    pub async fn rails_column_exists(&mut self, table: &str, column: &str) -> anyhow::Result<bool> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM pg_attribute
                 WHERE attrelid = to_regclass($1)
                   AND attname = $2
                   AND attnum > 0
                   AND NOT attisdropped
             )",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&mut *self.rails_tx)
        .await?;
        Ok(exists)
    }
}

/// Validates that a Postgres schema name is a plain SQL identifier.
fn validate_schema_name(schema: &str) -> anyhow::Result<()> {
    let mut chars = schema.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !first_ok || !rest_ok || schema.len() > 63 {
        bail!("invalid rails schema name: {schema:?}");
    }
    Ok(())
}

/// Opens a read-only UTC transaction against the Rails Postgres database.
pub(crate) async fn open_rails_read_only_tx(pool: &PgPool, schema: Option<&str>) -> anyhow::Result<Tx> {
    let mut tx = pool.begin().await.context("begin Rails transaction")?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await
        .context("set Rails transaction read-only")?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await
        .context("set Rails transaction timezone to UTC")?;
    if let Some(schema) = schema {
        validate_schema_name(schema)?;
        sqlx::query("SELECT set_config('search_path', $1, true)")
            .bind(schema)
            .execute(&mut *tx)
            .await
            .context("set Rails search_path")?;
    }
    Ok(tx)
}

/// Connects to both databases and runs the default Rails company import.
pub async fn run_import(opts: &ImportOptions) -> anyhow::Result<ImportReport> {
    run_import_with_importers(opts, default_importers()).await
}

/// Connects to both databases and runs the import with the given table importers.
pub async fn run_import_with_importers(
    opts: &ImportOptions,
    importers: Vec<Box<dyn TableImporter>>,
) -> anyhow::Result<ImportReport> {
    let rails_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&opts.rails_url)
        .await
        .context("connect to Rails database")?;
    let target = Store::connect(&opts.target_url)
        .await
        .context("connect to target VisiBooks database")?;
    let res = run_import_on_pools(&rails_pool, &target, opts, importers).await;
    rails_pool.close().await;
    res
}

/// Runs the import against an already-connected Rails pool and VisiBooks [`Store`].
pub async fn run_import_on_pools(
    rails_pool: &PgPool,
    target: &Store,
    opts: &ImportOptions,
    importers: Vec<Box<dyn TableImporter>>,
) -> anyhow::Result<ImportReport> {
    let mut rails_tx = open_rails_read_only_tx(rails_pool, opts.rails_schema.as_deref()).await?;
    let mut target_tx = target
        .begin_unscoped()
        .await
        .context("begin target VisiBooks transaction")?;

    let (company_id, company_outcome) =
        company::import_company(&mut rails_tx, &mut target_tx, opts.rails_company_id, opts.now).await?;

    let mut report = ImportReport::new(opts.rails_company_id, company_id, opts.dry_run);
    report.push_table(company_outcome);

    let mut cx = ImportContext {
        rails_tx,
        target_tx,
        rails_company_id: opts.rails_company_id,
        rails_owner_type: RAILS_OWNER_TYPE_TEAM,
        company_id,
        now: opts.now,
        issuer: opts.issuer.clone(),
        dry_run: opts.dry_run,
        copied_blobs: Vec::new(),
    };

    let run_res: anyhow::Result<()> = async {
        for importer in &importers {
            let outcome = importer
                .import(&mut cx)
                .await
                .with_context(|| format!("import Rails table '{}'", importer.table_name()))?;
            report.push_table(outcome);
        }

        if report.totals.imported > 0 || report.totals.updated > 0 {
            let payload = json!({
                "rails_company_id": opts.rails_company_id,
                "totals": &report.totals,
                "flagged_count": report.flagged.len(),
            });
            events::append(
                &mut cx.target_tx,
                NewEvent {
                    company_id,
                    kind: "import.rails_completed",
                    entity_id: Some(company_id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    payload: &payload,
                    at: opts.now,
                },
            )
            .await
            .context("append import.rails_completed event")?;
        }
        Ok(())
    }
    .await;

    let ImportContext {
        rails_tx,
        target_tx,
        copied_blobs,
        ..
    } = cx;

    if let Err(err) = run_res {
        target_tx.rollback().await.ok();
        rails_tx.rollback().await.ok();
        cleanup_copied_blobs(copied_blobs).await;
        return Err(err);
    }

    if opts.dry_run {
        target_tx
            .rollback()
            .await
            .context("rollback dry-run target transaction")?;
        cleanup_copied_blobs(copied_blobs).await;
    } else if let Err(err) = target_tx.commit().await.context("commit target transaction") {
        rails_tx.rollback().await.ok();
        cleanup_copied_blobs(copied_blobs).await;
        return Err(err);
    }
    rails_tx.rollback().await.ok();

    Ok(report)
}

async fn cleanup_copied_blobs(copied_blobs: Vec<(Arc<dyn BlobCopier>, String)>) {
    for (copier, key) in copied_blobs {
        if let Err(err) = copier.delete_blob(&key).await {
            tracing::warn!(dest_key = %key, error = %err, "failed to clean up copied blob after rollback");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_validation_accepts_identifiers_and_rejects_injection() {
        assert!(validate_schema_name("rails").is_ok());
        assert!(validate_schema_name("rails_v2").is_ok());
        assert!(validate_schema_name("_tmp").is_ok());
        assert!(validate_schema_name("").is_err());
        assert!(validate_schema_name("1rails").is_err());
        assert!(validate_schema_name("rails; DROP TABLE companies").is_err());
        assert!(validate_schema_name("rails.public").is_err());
    }
}
