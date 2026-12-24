//! Background daily invoice reminder worker (issue #79).
//!
//! Copies the ticker pattern in [`crate::outbox::OutboxRetryWorker`]:
//! - Uses the injected `state.clock` so tests can drive time deterministically.
//! - Discovers companies with due `pending` reminders through the narrow
//!   SELECT-only `invoice_reminders_due_worker_lookup` RLS policy.
//! - Runs `reminder.process_due` for one company at a time as `Actor::System`.
//! - Records per-company errors without aborting other companies.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_store::reminders as store_rem;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Default polling interval for the background reminder worker (1 hour).
/// Processing is idempotent per due reminder: once sent, skipped, or
/// suppressed, a reminder never fires again; daily-capped reminders wait for
/// the next UTC date.
pub const DEFAULT_REMINDER_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of one [`process_due_all_companies`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReminderPassReport {
    pub companies_examined: usize,
    pub companies_processed: usize,
    pub companies_failed: usize,
    pub total_sent: usize,
    pub total_suppressed: usize,
    pub total_skipped: usize,
    pub total_deferred_daily_cap: usize,
}

/// Runs `reminder.process_due` (as `Actor::System`) for every company that
/// currently has due pending reminders on or before `(state.clock)()`'s date.
pub async fn process_due_all_companies(state: &AppState) -> anyhow::Result<ReminderPassReport> {
    let as_of = (state.clock)().date_naive();
    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = store_rem::list_companies_with_due_reminders(&mut tx, as_of).await?;
    tx.rollback().await.ok();

    let mut report = ReminderPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        let res = commands::run(
            state,
            &Actor::System,
            company_id,
            "reminder.process_due",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await;

        match res {
            Ok(val) => {
                report.companies_processed += 1;
                let sent = val["sent"].as_u64().unwrap_or(0) as usize;
                let suppressed = val["suppressed"].as_u64().unwrap_or(0) as usize;
                let skipped = val["skipped"].as_u64().unwrap_or(0) as usize;
                let deferred = val["deferred_daily_cap"].as_u64().unwrap_or(0) as usize;
                report.total_sent += sent;
                report.total_suppressed += suppressed;
                report.total_skipped += skipped;
                report.total_deferred_daily_cap += deferred;

                tracing::info!(
                    company_id = %company_id,
                    as_of = %as_of,
                    sent,
                    suppressed,
                    skipped,
                    deferred_daily_cap = deferred,
                    "processed due invoice reminders for company"
                );
            }
            Err(err) => {
                report.companies_failed += 1;
                tracing::error!(
                    company_id = %company_id,
                    as_of = %as_of,
                    error = %err,
                    "failed processing due invoice reminders for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`process_due_all_companies`].
pub struct ReminderWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl ReminderWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_REMINDER_POLL_INTERVAL)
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
                        match process_due_all_companies(&state).await {
                            Ok(report) => {
                                if report.companies_examined > 0 {
                                    tracing::info!(
                                        companies_processed = report.companies_processed,
                                        companies_failed = report.companies_failed,
                                        total_sent = report.total_sent,
                                        total_suppressed = report.total_suppressed,
                                        total_skipped = report.total_skipped,
                                        total_deferred_daily_cap = report.total_deferred_daily_cap,
                                        "invoice reminder worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "invoice reminder worker pass failed");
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
