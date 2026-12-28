//! Unified background scheduler for recurring journal entries and the nightly
//! autopilot (issue #273).
//!
//! Copies the worker pattern in [`crate::reminder_worker::ReminderWorker`] and
//! [`crate::billing_plan_worker::BillingPlanWorker`]:
//! - Spawned from `main.rs` with graceful shutdown via `close()`.
//! - Reads time exclusively through `(state.clock)()` so tests drive it
//!   deterministically.
//! - Discovers eligible companies via narrow SELECT-only RLS policies gated on
//!   `visibooks.scheduler_worker = '1'`.
//! - Acquires an exclusive per-`(company_id, job_kind)` lease in
//!   `scheduler_job_leases` before running each company so two server instances
//!   never run the same company concurrently and nightly autopilot runs at most
//!   once per company per UTC day.
//! - Runs each pass one company at a time as `Actor::System`:
//!   1. `recurring.post_due_auto` for active recurring entries with
//!      `auto_post = true` when `company_settings.recurring_auto_post_enabled`
//!      is enabled (default true).
//!   2. `automation.autopilot` when `books_kept_elsewhere = false`,
//!      `ledger_start_date IS NOT NULL`, and `company_settings.autopilot_enabled`
//!      is enabled (default true).
//! - Records per-company errors without aborting other companies or killing the
//!   worker loop.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::scheduler::{DEFAULT_LEASE_TTL_SECS, SchedulerJobKind, SchedulerRunStatus};
use visibooks_store::new_id;
use visibooks_store::scheduler::{self as store_sched, LeaseAcquisition};

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Default polling interval (1 hour). Recurring auto-posting is idempotent per
/// scheduled entry and nightly autopilot records `last_run_date` per company
/// per UTC day, so hourly ticks catch midnight rollovers promptly after
/// restarts without duplicating work.
pub const DEFAULT_SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Default exclusive lease duration per company job run.
pub fn default_lease_ttl() -> chrono::Duration {
    chrono::Duration::seconds(DEFAULT_LEASE_TTL_SECS)
}

/// Checks whether scheduled background automation is permitted on this server
/// instance.
///
/// SEAM(#6): Once #6 adds the `VISIBOOKS_OUTBOUND` switch to `AppState`
/// (e.g. `state.outbound_enabled: bool`), return `state.outbound_enabled` here
/// so outbound-off / staging instances skip scheduled recurring and autopilot
/// passes cleanly without acquiring leases or modifying company books.
fn outbound_allowed(_state: &AppState) -> bool {
    true
}

/// Summary of one recurring due-entry auto-post pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecurringPassReport {
    pub companies_examined: usize,
    pub companies_processed: usize,
    pub companies_skipped_leased: usize,
    pub companies_skipped_disabled: usize,
    pub companies_failed: usize,
    pub entries_posted: usize,
    pub entry_errors: usize,
    pub skipped_outbound_off: bool,
}

/// Summary of one nightly autopilot pass across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutopilotPassReport {
    pub companies_examined: usize,
    pub companies_processed: usize,
    pub companies_skipped_leased: usize,
    pub companies_skipped_already_ran_today: usize,
    pub companies_skipped_disabled: usize,
    pub companies_failed: usize,
    pub transfers_confirmed: usize,
    pub clearing_settled: usize,
    pub auto_applied: usize,
    pub merchant_applied: usize,
    pub loan_matched: usize,
    pub skipped_outbound_off: bool,
}

/// Combined summary of one full scheduler pass (recurring entries + autopilot).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulerPassReport {
    pub recurring: RecurringPassReport,
    pub autopilot: AutopilotPassReport,
}

fn summarize_recurring_errors(errors: &[serde_json::Value]) -> Option<String> {
    let first = errors.first()?;
    let code = first["code"].as_str().unwrap_or("error");
    let message = first["message"].as_str().unwrap_or("");
    if errors.len() == 1 {
        Some(format!("{code}: {message}"))
    } else {
        Some(format!("{code}: {message} (+{} more)", errors.len() - 1))
    }
}

async fn release_lease_best_effort(
    state: &AppState,
    company_id: Uuid,
    job_kind: SchedulerJobKind,
    holder_id: &str,
    status: SchedulerRunStatus,
    mark_run_date: Option<chrono::NaiveDate>,
    error: Option<&str>,
) {
    let finished_at = (state.clock)();
    match state.store.begin(company_id).await {
        Ok(mut tx) => {
            if let Err(err) = store_sched::release_lease(
                &mut tx,
                company_id,
                job_kind,
                holder_id,
                status,
                mark_run_date,
                error,
                finished_at,
            )
            .await
            {
                tracing::warn!(
                    company_id = %company_id,
                    job_kind = %job_kind,
                    error = %err,
                    "failed releasing scheduler lease"
                );
                let _ = tx.rollback().await;
                return;
            }
            if let Err(err) = tx.commit().await {
                tracing::warn!(
                    company_id = %company_id,
                    job_kind = %job_kind,
                    error = %err,
                    "failed committing scheduler lease release"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                company_id = %company_id,
                job_kind = %job_kind,
                error = %err,
                "failed opening transaction to release scheduler lease"
            );
        }
    }
}

/// Runs `recurring.post_due_auto` (as `Actor::System`) for every company with
/// due pending scheduled entries on active `auto_post = true` recurring journal
/// entries, one company at a time, guarded by a per-company lease.
pub async fn run_recurring_pass(state: &AppState) -> anyhow::Result<RecurringPassReport> {
    run_recurring_pass_with_lease_ttl(state, default_lease_ttl()).await
}

/// Variant of [`run_recurring_pass`] accepting an explicit lease TTL (used by
/// tests to exercise lease contention and crash recovery deterministically).
pub async fn run_recurring_pass_with_lease_ttl(
    state: &AppState,
    lease_ttl: chrono::Duration,
) -> anyhow::Result<RecurringPassReport> {
    if !outbound_allowed(state) {
        return Ok(RecurringPassReport {
            skipped_outbound_off: true,
            ..Default::default()
        });
    }

    let now = (state.clock)();
    let today = now.date_naive();

    let mut list_tx = state.store.begin_unscoped().await?;
    let company_ids = store_sched::list_companies_with_due_auto_post_recurring(&mut list_tx, today).await?;
    list_tx.rollback().await.ok();

    let mut report = RecurringPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        let holder_id = new_id().to_string();
        let acquired = {
            let mut lease_tx = match state.store.begin(company_id).await {
                Ok(tx) => tx,
                Err(err) => {
                    report.companies_failed += 1;
                    tracing::error!(
                        company_id = %company_id,
                        error = %err,
                        "failed starting transaction to acquire recurring scheduler lease"
                    );
                    continue;
                }
            };
            match store_sched::acquire_lease(
                &mut lease_tx,
                company_id,
                SchedulerJobKind::RecurringPostDue,
                &holder_id,
                lease_ttl,
                now,
                None,
            )
            .await
            {
                Ok(acq) => {
                    if let Err(err) = lease_tx.commit().await {
                        report.companies_failed += 1;
                        tracing::error!(
                            company_id = %company_id,
                            error = %err,
                            "failed committing recurring scheduler lease"
                        );
                        continue;
                    }
                    acq
                }
                Err(err) => {
                    let _ = lease_tx.rollback().await;
                    report.companies_failed += 1;
                    tracing::error!(
                        company_id = %company_id,
                        error = %err,
                        "failed acquiring recurring scheduler lease"
                    );
                    continue;
                }
            }
        };

        match acquired {
            LeaseAcquisition::AlreadyLeased => {
                report.companies_skipped_leased += 1;
                continue;
            }
            LeaseAcquisition::AlreadyRanToday => continue,
            LeaseAcquisition::Acquired { .. } => {}
        }

        let res = commands::run(
            state,
            &Actor::System,
            company_id,
            "recurring.post_due_auto",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await;

        match res {
            Ok(val) => {
                let skipped = val["skipped"].as_bool().unwrap_or(false);
                let posted_count = val["posted"].as_array().map_or(0, Vec::len);
                let errors_slice = val["errors"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                let error_count = errors_slice.len();
                let err_summary = summarize_recurring_errors(errors_slice);

                report.entries_posted += posted_count;
                report.entry_errors += error_count;

                let (status, mark_date) = if skipped {
                    report.companies_skipped_disabled += 1;
                    (SchedulerRunStatus::Skipped, Some(today))
                } else if error_count > 0 && posted_count == 0 {
                    report.companies_processed += 1;
                    tracing::warn!(
                        company_id = %company_id,
                        as_of = %today,
                        error_count,
                        error = err_summary.as_deref().unwrap_or(""),
                        "scheduled recurring auto-post refused all due entries for company"
                    );
                    (SchedulerRunStatus::Failed, None)
                } else {
                    report.companies_processed += 1;
                    if error_count > 0 {
                        tracing::warn!(
                            company_id = %company_id,
                            as_of = %today,
                            posted_count,
                            error_count,
                            error = err_summary.as_deref().unwrap_or(""),
                            "scheduled recurring auto-post completed with per-entry errors"
                        );
                    } else if posted_count > 0 {
                        tracing::info!(
                            company_id = %company_id,
                            as_of = %today,
                            posted_count,
                            "scheduled recurring auto-post completed for company"
                        );
                    }
                    (SchedulerRunStatus::Succeeded, Some(today))
                };

                release_lease_best_effort(
                    state,
                    company_id,
                    SchedulerJobKind::RecurringPostDue,
                    &holder_id,
                    status,
                    mark_date,
                    err_summary.as_deref(),
                )
                .await;
            }
            Err(err) => {
                report.companies_failed += 1;
                let msg = err.to_string();
                tracing::error!(
                    company_id = %company_id,
                    as_of = %today,
                    error = %err,
                    "scheduled recurring auto-post pass failed for company"
                );
                release_lease_best_effort(
                    state,
                    company_id,
                    SchedulerJobKind::RecurringPostDue,
                    &holder_id,
                    SchedulerRunStatus::Failed,
                    None,
                    Some(&msg),
                )
                .await;
            }
        }
    }

    Ok(report)
}

/// Runs `automation.autopilot` (as `Actor::System`) at most once per UTC day
/// for every eligible company (`books_kept_elsewhere = false`,
/// `ledger_start_date IS NOT NULL`, `autopilot_enabled = true`), one company at
/// a time, guarded by a per-company lease.
pub async fn run_autopilot_pass(state: &AppState) -> anyhow::Result<AutopilotPassReport> {
    run_autopilot_pass_with_lease_ttl(state, default_lease_ttl()).await
}

/// Variant of [`run_autopilot_pass`] accepting an explicit lease TTL (used by
/// tests to exercise lease contention and crash recovery deterministically).
pub async fn run_autopilot_pass_with_lease_ttl(
    state: &AppState,
    lease_ttl: chrono::Duration,
) -> anyhow::Result<AutopilotPassReport> {
    if !outbound_allowed(state) {
        return Ok(AutopilotPassReport {
            skipped_outbound_off: true,
            ..Default::default()
        });
    }

    let now = (state.clock)();
    let today = now.date_naive();

    let mut list_tx = state.store.begin_unscoped().await?;
    let company_ids = store_sched::list_companies_due_for_autopilot(&mut list_tx, today).await?;
    list_tx.rollback().await.ok();

    let mut report = AutopilotPassReport {
        companies_examined: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        let holder_id = new_id().to_string();
        let acquired = {
            let mut lease_tx = match state.store.begin(company_id).await {
                Ok(tx) => tx,
                Err(err) => {
                    report.companies_failed += 1;
                    tracing::error!(
                        company_id = %company_id,
                        error = %err,
                        "failed starting transaction to acquire autopilot scheduler lease"
                    );
                    continue;
                }
            };
            match store_sched::acquire_lease(
                &mut lease_tx,
                company_id,
                SchedulerJobKind::NightlyAutopilot,
                &holder_id,
                lease_ttl,
                now,
                Some(today),
            )
            .await
            {
                Ok(acq) => {
                    if let Err(err) = lease_tx.commit().await {
                        report.companies_failed += 1;
                        tracing::error!(
                            company_id = %company_id,
                            error = %err,
                            "failed committing autopilot scheduler lease"
                        );
                        continue;
                    }
                    acq
                }
                Err(err) => {
                    let _ = lease_tx.rollback().await;
                    report.companies_failed += 1;
                    tracing::error!(
                        company_id = %company_id,
                        error = %err,
                        "failed acquiring autopilot scheduler lease"
                    );
                    continue;
                }
            }
        };

        match acquired {
            LeaseAcquisition::AlreadyLeased => {
                report.companies_skipped_leased += 1;
                continue;
            }
            LeaseAcquisition::AlreadyRanToday => {
                report.companies_skipped_already_ran_today += 1;
                continue;
            }
            LeaseAcquisition::Acquired { .. } => {}
        }

        let res = commands::run(
            state,
            &Actor::System,
            company_id,
            "automation.autopilot",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await;

        match res {
            Ok(val) => {
                let skipped = val["skipped"].as_bool().unwrap_or(false);
                let status = if skipped {
                    report.companies_skipped_disabled += 1;
                    SchedulerRunStatus::Skipped
                } else {
                    report.companies_processed += 1;
                    let transfers = val["transfers_confirmed"].as_u64().unwrap_or(0) as usize;
                    let clearing = val["clearing_settled"].as_u64().unwrap_or(0) as usize;
                    let auto_applied = val["processed"]["auto_applied"].as_u64().unwrap_or(0) as usize;
                    let merchant_applied = val["processed"]["merchant_applied"].as_u64().unwrap_or(0) as usize;
                    let loan_matched = val["processed"]["loan_matched"].as_u64().unwrap_or(0) as usize;
                    report.transfers_confirmed += transfers;
                    report.clearing_settled += clearing;
                    report.auto_applied += auto_applied;
                    report.merchant_applied += merchant_applied;
                    report.loan_matched += loan_matched;

                    tracing::info!(
                        company_id = %company_id,
                        as_of = %today,
                        transfers_confirmed = transfers,
                        clearing_settled = clearing,
                        auto_applied,
                        merchant_applied,
                        loan_matched,
                        "scheduled nightly autopilot pass completed for company"
                    );
                    SchedulerRunStatus::Succeeded
                };

                release_lease_best_effort(
                    state,
                    company_id,
                    SchedulerJobKind::NightlyAutopilot,
                    &holder_id,
                    status,
                    Some(today),
                    None,
                )
                .await;
            }
            Err(err) => {
                report.companies_failed += 1;
                let msg = err.to_string();
                tracing::error!(
                    company_id = %company_id,
                    as_of = %today,
                    error = %err,
                    "scheduled nightly autopilot pass failed for company"
                );
                release_lease_best_effort(
                    state,
                    company_id,
                    SchedulerJobKind::NightlyAutopilot,
                    &holder_id,
                    SchedulerRunStatus::Failed,
                    None,
                    Some(&msg),
                )
                .await;
            }
        }
    }

    Ok(report)
}

/// Runs one complete scheduler pass across all companies: first due auto-post
/// recurring entries, then the once-per-day nightly autopilot pass.
pub async fn run_scheduler_pass(state: &AppState) -> anyhow::Result<SchedulerPassReport> {
    let recurring = run_recurring_pass(state).await?;
    let autopilot = run_autopilot_pass(state).await?;
    Ok(SchedulerPassReport { recurring, autopilot })
}

/// Unified background ticker running both the recurring entries auto-post pass
/// and the nightly autopilot pass.
pub struct SchedulerWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SchedulerWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_SCHEDULER_POLL_INTERVAL)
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
                        match run_scheduler_pass(&state).await {
                            Ok(report) => {
                                if report.recurring.entries_posted > 0
                                    || report.recurring.entry_errors > 0
                                    || report.recurring.companies_failed > 0
                                    || report.autopilot.companies_processed > 0
                                    || report.autopilot.companies_failed > 0
                                {
                                    tracing::info!(
                                        recurring_entries_posted = report.recurring.entries_posted,
                                        recurring_entry_errors = report.recurring.entry_errors,
                                        recurring_companies_failed = report.recurring.companies_failed,
                                        autopilot_companies_processed = report.autopilot.companies_processed,
                                        autopilot_companies_failed = report.autopilot.companies_failed,
                                        autopilot_transfers_confirmed = report.autopilot.transfers_confirmed,
                                        autopilot_clearing_settled = report.autopilot.clearing_settled,
                                        autopilot_auto_applied = report.autopilot.auto_applied,
                                        autopilot_merchant_applied = report.autopilot.merchant_applied,
                                        "scheduler worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "scheduler worker pass failed");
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
