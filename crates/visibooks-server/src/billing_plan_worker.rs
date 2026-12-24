//! Background daily worker for billing plans (issue #82).
//!
//! Combines the two legacy Rails billing jobs into one ticker following the
//! exact pattern of [`crate::statement_scheduler::StatementScheduleWorker`] and
//! [`crate::reminder_worker::ReminderWorker`]:
//! 1. **Extend open-ended active plans** (`billing_plan.extend_schedules` as
//!    `Actor::System`) so their rolling schedule horizon keeps moving forward.
//! 2. **Post due invoices** (`billing_plan.post_due` with `auto_post_only: true`
//!    as `Actor::System`) for active plans with `auto_post_due_invoices = true`.
//!
//! Reads time exclusively from `(state.clock)()` (resolved via
//! `visibooks_domain::billing_plan::company_today`), discovers candidate
//! companies via the narrow SELECT-only `billing_plans_worker_lookup` and
//! `scheduled_invoices_worker_lookup` RLS policies, processes one company at a
//! time, and records errors without ever aborting the pass or killing the loop.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use visibooks_domain::billing_plan::company_today;
use visibooks_store::billing_plans as store_bp;

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

/// Default polling interval (1 hour). Extending schedules and posting due
/// scheduled invoices are both idempotent per calendar date, so hourly checks
/// catch midnight rollovers promptly after restarts without duplicating work.
pub const DEFAULT_BILLING_PLAN_POLL_INTERVAL: Duration = Duration::from_secs(3_600);

/// Summary of extending open-ended active billing plans across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtendSchedulesPassReport {
    pub companies_checked: usize,
    pub companies_succeeded: usize,
    pub company_errors: usize,
    pub plans_extended: usize,
    pub generated_count: usize,
    pub updated_count: usize,
    pub plan_errors: usize,
}

/// Summary of posting due auto-post billing invoices across all companies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostDueInvoicesPassReport {
    pub companies_checked: usize,
    pub companies_succeeded: usize,
    pub company_errors: usize,
    pub plans_processed: usize,
    pub invoices_posted: usize,
    pub invoice_errors: usize,
}

/// Combined summary of one full billing-plan background pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BillingPlanPassReport {
    pub extend: ExtendSchedulesPassReport,
    pub post_due: PostDueInvoicesPassReport,
}

/// Extends schedules for every company with an active open-ended billing plan,
/// one company at a time.
pub async fn extend_billing_schedules_all_companies(state: &AppState) -> anyhow::Result<ExtendSchedulesPassReport> {
    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = store_bp::list_companies_with_open_ended_active_plans(&mut tx).await?;
    tx.rollback().await.ok();

    let mut report = ExtendSchedulesPassReport {
        companies_checked: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        match commands::run(
            state,
            &Actor::System,
            company_id,
            "billing_plan.extend_schedules",
            json!({}),
            Mode::Commit { confirm_token: None },
        )
        .await
        {
            Ok(val) => {
                report.companies_succeeded += 1;
                report.plans_extended += val["plans_extended"].as_u64().unwrap_or(0) as usize;
                report.generated_count += val["generated_count"].as_u64().unwrap_or(0) as usize;
                report.updated_count += val["updated_count"].as_u64().unwrap_or(0) as usize;
                report.plan_errors += val["error_count"].as_u64().unwrap_or(0) as usize;
            }
            Err(err) => {
                report.company_errors += 1;
                tracing::warn!(
                    company_id = %company_id,
                    error = %err,
                    "billing plan schedule extension pass failed for company"
                );
            }
        }
    }

    Ok(report)
}

/// Posts due pending scheduled invoices for every company that has an active
/// plan with `auto_post_due_invoices = true`, one company at a time.
pub async fn post_due_billing_invoices_all_companies(state: &AppState) -> anyhow::Result<PostDueInvoicesPassReport> {
    let today = company_today((state.clock)(), None);
    let mut tx = state.store.begin_unscoped().await?;
    let company_ids = store_bp::list_companies_with_auto_post_due_invoices(&mut tx, today).await?;
    tx.rollback().await.ok();

    let mut report = PostDueInvoicesPassReport {
        companies_checked: company_ids.len(),
        ..Default::default()
    };

    for company_id in company_ids {
        match commands::run(
            state,
            &Actor::System,
            company_id,
            "billing_plan.post_due",
            json!({ "auto_post_only": true }),
            Mode::Commit { confirm_token: None },
        )
        .await
        {
            Ok(val) => {
                report.companies_succeeded += 1;
                report.plans_processed += val["plans_processed"].as_u64().unwrap_or(0) as usize;
                report.invoices_posted += val["posted_count"].as_u64().unwrap_or(0) as usize;
                report.invoice_errors += val["error_count"].as_u64().unwrap_or(0) as usize;
            }
            Err(err) => {
                report.company_errors += 1;
                tracing::warn!(
                    company_id = %company_id,
                    error = %err,
                    "billing plan auto-post pass failed for company"
                );
            }
        }
    }

    Ok(report)
}

/// Runs one complete billing-plan pass across all companies: first extends
/// open-ended active plans, then posts due invoices on auto-post plans.
pub async fn run_billing_plan_pass(state: &AppState) -> anyhow::Result<BillingPlanPassReport> {
    let extend = extend_billing_schedules_all_companies(state).await?;
    let post_due = post_due_billing_invoices_all_companies(state).await?;
    Ok(BillingPlanPassReport { extend, post_due })
}

/// Background ticker that periodically runs [`run_billing_plan_pass`].
pub struct BillingPlanWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BillingPlanWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, DEFAULT_BILLING_PLAN_POLL_INTERVAL)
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
                        match run_billing_plan_pass(&state).await {
                            Ok(report) => {
                                if report.extend.generated_count > 0
                                    || report.extend.updated_count > 0
                                    || report.extend.company_errors > 0
                                    || report.post_due.invoices_posted > 0
                                    || report.post_due.invoice_errors > 0
                                    || report.post_due.company_errors > 0
                                {
                                    tracing::info!(
                                        plans_extended = report.extend.plans_extended,
                                        schedules_generated = report.extend.generated_count,
                                        schedules_updated = report.extend.updated_count,
                                        extend_company_errors = report.extend.company_errors,
                                        plans_processed = report.post_due.plans_processed,
                                        invoices_posted = report.post_due.invoices_posted,
                                        invoice_errors = report.post_due.invoice_errors,
                                        post_company_errors = report.post_due.company_errors,
                                        "billing plan worker pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "billing plan worker pass failed");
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
