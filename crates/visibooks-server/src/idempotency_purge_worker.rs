//! Background retention purge worker for command-dispatcher idempotency
//! receipts (issue #276).
//!
//! Copies the ticker pattern in [`crate::reminder_worker::ReminderWorker`]:
//! - Spawned from `main.rs` with graceful shutdown via `close()`.
//! - Uses the injected `state.clock` so tests advance time deterministically.
//! - Discovers companies with expired `command_idempotency` receipts through
//!   the narrow SELECT-only `payvy_receipts_idempotency_purge_worker_lookup`
//!   RLS policy.
//! - Runs `idempotency.purge` one company at a time as `Actor::System`.
//! - Never touches permanent `bill` / `vendor_payment` or `http_idempotency`
//!   receipts, and records per-company errors without aborting other companies.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_domain::commands::{CommandSpec, RiskTier};
use visibooks_domain::payvy::validate_command_idempotency_retention_days;
use visibooks_domain::permissions::Permission;
use visibooks_store::payvy as payvy_store;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Internal worker spec allowing the scheduled retention worker (`Actor::System`)
/// to invoke `idempotency.purge` while the public command stays `person_only: true`
/// so agent keys are always refused (#286).
const IDEMPOTENCY_PURGE_WORKER_SPEC: CommandSpec = CommandSpec {
    name: "idempotency.purge",
    summary: "Scheduled system retention purge of expired command-dispatcher idempotency receipts.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Control,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"older_than_days":{"type":"integer","minimum":1,"maximum":3650}}}"#,
};

/// Default polling interval for the background idempotency purge worker (1 hour).
pub const DEFAULT_IDEMPOTENCY_PURGE_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of one [`purge_expired_all_companies`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdempotencyPurgePassReport {
    pub companies_examined: usize,
    pub companies_processed: usize,
    pub companies_failed: usize,
    pub total_deleted: u64,
}

/// Purges expired `command_idempotency` receipts across all companies using
/// `state.idempotency_retention_days`.
pub async fn purge_expired_all_companies(state: &AppState) -> anyhow::Result<IdempotencyPurgePassReport> {
    purge_expired_all_companies_older_than(state, state.idempotency_retention_days).await
}

/// Purges expired `command_idempotency` receipts strictly older than
/// `retention_days` across all companies, one company at a time as
/// `Actor::System`.
pub async fn purge_expired_all_companies_older_than(
    state: &AppState,
    retention_days: i64,
) -> anyhow::Result<IdempotencyPurgePassReport> {
    let retention_days =
        validate_command_idempotency_retention_days(retention_days).map_err(|msg| anyhow::anyhow!("{msg}"))?;
    let now = (state.clock)();
    let cutoff = now - chrono::Duration::days(retention_days);

    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = payvy_store::list_companies_with_expired_command_receipts(&mut tx, cutoff).await?;
    tx.rollback().await.ok();

    let mut report = IdempotencyPurgePassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        let res = commands::run_spec(
            state,
            &Actor::System,
            company_id,
            &IDEMPOTENCY_PURGE_WORKER_SPEC,
            json!({ "older_than_days": retention_days }),
            Mode::Commit { confirm_token: None },
            |cx, input| Box::pin(commands::idempotency::run(cx, "idempotency.purge", input)),
        )
        .await;

        match res {
            Ok(val) => {
                report.companies_processed += 1;
                let deleted = val["deleted_count"].as_u64().unwrap_or(0);
                report.total_deleted += deleted;
                tracing::info!(
                    company_id = %company_id,
                    retention_days,
                    deleted,
                    "purged expired command idempotency receipts for company"
                );
            }
            Err(err) => {
                report.companies_failed += 1;
                tracing::error!(
                    company_id = %company_id,
                    retention_days,
                    error = %err,
                    "failed purging expired command idempotency receipts for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`purge_expired_all_companies`].
pub struct IdempotencyPurgeWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl IdempotencyPurgeWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_IDEMPOTENCY_PURGE_POLL_INTERVAL)
    }

    pub fn start_with_interval(state: AppState, interval: Duration) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        match purge_expired_all_companies(&state).await {
                            Ok(report) => {
                                if report.companies_examined > 0 {
                                    tracing::info!(
                                        companies_processed = report.companies_processed,
                                        companies_failed = report.companies_failed,
                                        total_deleted = report.total_deleted,
                                        "command idempotency purge worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "command idempotency purge worker pass failed");
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop_tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub async fn close(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}
