//! Background weekly health digest worker (issues #111, #126).
//!
//! Copies the ticker pattern in [`crate::reminder_worker::ReminderWorker`]:
//! - Reads time exclusively from `(state.clock)()` so tests drive it
//!   deterministically.
//! - Iterates companies one at a time via `digest.send_weekly_health` as
//!   `Actor::System`, using `notifications::recipients` and `email_outbox`.
//! - Records per-company errors without aborting other companies or killing
//!   the worker loop.

use std::sync::Mutex;
use std::time::Duration;

use chrono::{Datelike, Weekday};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_store::access;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Default polling interval (1 hour). On Mondays, each company's weekly health
/// digest is guarded by a 6-day idempotency check in `notification_deliveries`
/// so hourly ticks send at most once per week.
pub const DEFAULT_WEEKLY_HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of one [`send_weekly_health_all_companies`] pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WeeklyHealthDigestPassReport {
    pub companies_examined: usize,
    pub companies_sent: usize,
    pub companies_skipped: usize,
    pub companies_failed: usize,
    pub total_emails_queued: usize,
    pub total_recipients_skipped: usize,
}

/// Runs `digest.send_weekly_health` (as `Actor::System`) for every company,
/// one company at a time. Companies without accounts (books) are skipped.
pub async fn send_weekly_health_all_companies(state: &AppState) -> anyhow::Result<WeeklyHealthDigestPassReport> {
    run_weekly_health_pass(state, None).await
}

/// Scheduled worker pass: runs only on Mondays UTC and skips companies that
/// already logged a weekly health delivery within the last 6 days.
pub async fn send_weekly_health_if_monday(state: &AppState) -> anyhow::Result<WeeklyHealthDigestPassReport> {
    let now = (state.clock)();
    if now.weekday() != Weekday::Mon {
        return Ok(WeeklyHealthDigestPassReport::default());
    }
    run_weekly_health_pass(state, Some(6)).await
}

async fn run_weekly_health_pass(
    state: &AppState,
    skip_if_sent_within_days: Option<i64>,
) -> anyhow::Result<WeeklyHealthDigestPassReport> {
    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = access::list_all_company_ids(&mut tx).await?;
    tx.rollback().await.ok();

    let mut report = WeeklyHealthDigestPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    let input = match skip_if_sent_within_days {
        Some(days) => json!({ "skip_if_sent_within_days": days }),
        None => json!({}),
    };

    for company_id in company_ids {
        let res = commands::run(
            state,
            &Actor::System,
            company_id,
            "digest.send_weekly_health",
            input.clone(),
            Mode::Commit { confirm_token: None },
        )
        .await;

        match res {
            Ok(val) => {
                let queued = val["queued_count"].as_u64().unwrap_or(0) as usize;
                let skipped = val["skipped_count"].as_u64().unwrap_or(0) as usize;
                report.total_emails_queued += queued;
                report.total_recipients_skipped += skipped;
                if queued > 0 {
                    report.companies_sent += 1;
                } else {
                    report.companies_skipped += 1;
                }
            }
            Err(err) => {
                report.companies_failed += 1;
                tracing::error!(
                    company_id = %company_id,
                    error = %err,
                    "failed sending weekly health digest for company"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`send_weekly_health_if_monday`].
pub struct WeeklyHealthDigestWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WeeklyHealthDigestWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_WEEKLY_HEALTH_POLL_INTERVAL)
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
                        match send_weekly_health_if_monday(&state).await {
                            Ok(report) => {
                                if report.companies_sent > 0 || report.companies_failed > 0 {
                                    tracing::info!(
                                        companies_sent = report.companies_sent,
                                        companies_skipped = report.companies_skipped,
                                        companies_failed = report.companies_failed,
                                        total_emails_queued = report.total_emails_queued,
                                        "weekly health digest worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "weekly health digest worker pass failed");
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
