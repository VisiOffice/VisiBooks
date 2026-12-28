//! Background daily/weekly books digest worker (issue #126).
//!
//! Copies the ticker pattern in [`crate::reminder_worker::ReminderWorker`]:
//! - Reads time exclusively from `(state.clock)()` so tests drive it
//!   deterministically.
//! - Discovers opted-in users through the narrow SELECT-only
//!   `notification_settings_digest_worker_lookup` RLS policy.
//! - Sends one email per user across every company they can view (`daily`
//!   every day, `weekly` on Mondays), skipping quiet days and second runs
//!   within the hour.
//! - Errors for one user are recorded and never abort other users or kill
//!   the worker loop.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::digest::{DailyDigestLimits, frequency_due_on};
use visibooks_store::digests as store_digests;

use crate::AppState;
use crate::commands::digest::send_daily_for_person;

/// Default polling interval (1 hour). `compute_digest_window` skips any user
/// already covered within the hour, so hourly checks never double-send.
pub const DEFAULT_DAILY_DIGEST_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of one [`send_daily_digests_all_users`] pass across opted-in users.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DailyDigestPassReport {
    pub users_examined: usize,
    pub users_sent: usize,
    pub users_skipped: usize,
    pub users_failed: usize,
}

/// Sends due daily (and on Mondays, weekly) books digests to every opted-in
/// user, one user at a time.
pub async fn send_daily_digests_all_users(state: &AppState) -> anyhow::Result<DailyDigestPassReport> {
    let now = (state.clock)();
    let mut tx = state.store.begin_unscoped().await?;
    let opt_ins = store_digests::list_opted_in_digest_settings(&mut tx).await?;
    tx.rollback().await.ok();

    let mut due_people: BTreeSet<Uuid> = BTreeSet::new();
    for row in opt_ins {
        if frequency_due_on(row.frequency, now) {
            due_people.insert(row.person_id);
        }
    }

    let mut report = DailyDigestPassReport {
        users_examined: due_people.len(),
        ..Default::default()
    };

    for person_id in due_people {
        match send_daily_for_person(state, person_id, false, DailyDigestLimits::default()).await {
            Ok(val) => {
                if val["sent"].as_bool().unwrap_or(false) {
                    report.users_sent += 1;
                } else {
                    report.users_skipped += 1;
                }
            }
            Err(err) => {
                report.users_failed += 1;
                tracing::error!(
                    person_id = %person_id,
                    error = %err,
                    "failed sending daily digest for user"
                );
            }
        }
    }

    Ok(report)
}

/// Background ticker that periodically runs [`send_daily_digests_all_users`].
pub struct DailyDigestWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DailyDigestWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_DAILY_DIGEST_POLL_INTERVAL)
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
                        match send_daily_digests_all_users(&state).await {
                            Ok(report) => {
                                if report.users_sent > 0 || report.users_failed > 0 {
                                    tracing::info!(
                                        users_examined = report.users_examined,
                                        users_sent = report.users_sent,
                                        users_skipped = report.users_skipped,
                                        users_failed = report.users_failed,
                                        "daily digest worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "daily digest worker pass failed");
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
