//! Background daily ticker for scheduled customer statements (issue #81).
//!
//! Follows the exact ticker pattern of [`crate::outbox::OutboxRetryWorker`] and
//! [`crate::suite_membership::MembershipReconciler`]:
//! - Reads time exclusively through `(state.clock)()` so tests drive it
//!   deterministically.
//! - Discovers companies with active schedules due on or before today via the
//!   narrow `statement_schedules_due_worker_lookup` SELECT-only RLS policy.
//! - Runs `statement_schedule.run_due` as `Actor::System` one company at a time.
//! - Records errors and never aborts the pass or kills the worker loop.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_store::statement_schedules as store_schedules;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Checks once an hour so due schedules fire promptly after UTC midnight even
/// after server restarts; each schedule advances `next_run_on` and deduplicates
/// by `(schedule_id, run_on)` so repeated checks on the same day are no-ops.
const SCHEDULE_POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Summary of one [`process_due_statement_schedules`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementSchedulePassReport {
    pub companies_checked: usize,
    pub companies_succeeded: usize,
    pub company_errors: usize,
    pub schedules_processed: usize,
    pub completed: usize,
    pub skipped_daily_cap: usize,
    pub failed: usize,
    pub sent: usize,
    pub skipped: usize,
}

/// Runs due customer statement schedules across all companies that have at
/// least one active schedule with `next_run_on <= today`, one company at a time.
///
/// Errors on one company are logged and counted without blocking other companies.
pub async fn process_due_statement_schedules(state: &AppState) -> anyhow::Result<StatementSchedulePassReport> {
    let today = (state.clock)().date_naive();

    let mut list_tx = state.store.begin_unscoped().await?;
    let company_ids = store_schedules::list_due_company_ids(&mut list_tx, today).await?;
    list_tx.rollback().await.ok();

    let mut report = StatementSchedulePassReport {
        companies_checked: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        match commands::run(
            state,
            &Actor::System,
            company_id,
            "statement_schedule.run_due",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await
        {
            Ok(val) => {
                report.companies_succeeded += 1;
                report.schedules_processed += val["schedules_processed"].as_u64().unwrap_or(0) as usize;
                report.completed += val["completed_count"].as_u64().unwrap_or(0) as usize;
                report.skipped_daily_cap += val["skipped_daily_cap_count"].as_u64().unwrap_or(0) as usize;
                report.failed += val["failed_count"].as_u64().unwrap_or(0) as usize;
                report.sent += val["sent_count"].as_u64().unwrap_or(0) as usize;
                report.skipped += val["skipped_count"].as_u64().unwrap_or(0) as usize;
            }
            Err(err) => {
                report.company_errors += 1;
                tracing::warn!(
                    company_id = %company_id,
                    error = %err,
                    "scheduled customer statements pass failed for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that runs [`process_due_statement_schedules`] periodically.
pub struct StatementScheduleWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl StatementScheduleWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, SCHEDULE_POLL_INTERVAL)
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
                        match process_due_statement_schedules(&state).await {
                            Ok(report) => {
                                if report.schedules_processed > 0 || report.company_errors > 0 {
                                    tracing::info!(
                                        companies_checked = report.companies_checked,
                                        schedules_processed = report.schedules_processed,
                                        sent = report.sent,
                                        skipped = report.skipped,
                                        skipped_daily_cap = report.skipped_daily_cap,
                                        failed = report.failed,
                                        company_errors = report.company_errors,
                                        "scheduled customer statements pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "scheduled customer statements pass failed");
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
