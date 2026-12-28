//! Background daily health snapshot worker (issue #108).
//!
//! Copies the ticker pattern in [`crate::reminder_worker::ReminderWorker`]:
//! - Reads time exclusively from `(state.clock)()` so tests drive it
//!   deterministically.
//! - Discovers companies missing today's snapshot through the narrow
//!   SELECT-only `health_snapshots_worker_lookup` RLS policy.
//! - Runs `health_snapshot.capture` as `Actor::System`, one company at a time.
//! - Records per-company errors without aborting other companies or killing the
//!   worker loop.
//!
//! Note: vendor-baseline recomputation (Payvy) is intentionally excluded here.
//! Weekly health digest email delivery runs in [`crate::weekly_health_digest_worker`].

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_store::exceptions as store_exc;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Default polling interval (1 hour). Capturing a daily snapshot is idempotent
/// per `(company_id, snapshot_date)` and the worker skips companies that
/// already have today's snapshot, so hourly checks catch midnight rollovers
/// promptly without repeating work.
pub const DEFAULT_HEALTH_SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of one [`capture_snapshots_all_companies`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthSnapshotPassReport {
    pub companies_examined: usize,
    pub companies_captured: usize,
    pub companies_failed: usize,
    pub total_sightings_recorded: usize,
}

/// Captures today's daily health snapshot (and upserts exception sightings) for
/// every company that does not yet have a snapshot for `(state.clock)()`'s UTC
/// date, running `health_snapshot.capture` as `Actor::System` one company at a
/// time.
pub async fn capture_snapshots_all_companies(state: &AppState) -> anyhow::Result<HealthSnapshotPassReport> {
    let today = (state.clock)().date_naive();
    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = store_exc::list_companies_needing_snapshot(&mut tx, today).await?;
    tx.rollback().await.ok();

    let mut report = HealthSnapshotPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        let res = commands::run(
            state,
            &Actor::System,
            company_id,
            "health_snapshot.capture",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await;

        match res {
            Ok(val) => {
                report.companies_captured += 1;
                let sightings = val["sightings_recorded"].as_u64().unwrap_or(0) as usize;
                report.total_sightings_recorded += sightings;
                tracing::info!(
                    company_id = %company_id,
                    snapshot_date = %today,
                    health_score = val["snapshot"]["health_score"].as_i64().unwrap_or(0),
                    sightings_recorded = sightings,
                    "captured daily health snapshot for company"
                );
            }
            Err(err) => {
                report.companies_failed += 1;
                tracing::error!(
                    company_id = %company_id,
                    snapshot_date = %today,
                    error = %err,
                    "failed capturing daily health snapshot for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`capture_snapshots_all_companies`].
pub struct HealthSnapshotWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl HealthSnapshotWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_HEALTH_SNAPSHOT_POLL_INTERVAL)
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
                        match capture_snapshots_all_companies(&state).await {
                            Ok(report) => {
                                if report.companies_examined > 0 {
                                    tracing::info!(
                                        companies_captured = report.companies_captured,
                                        companies_failed = report.companies_failed,
                                        total_sightings_recorded = report.total_sightings_recorded,
                                        "health snapshot worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "health snapshot worker pass failed");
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

    pub async fn close(self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}
