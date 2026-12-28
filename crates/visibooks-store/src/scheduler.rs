//! Storage queries and per-(company, job_kind) lease management for the
//! unified background scheduler (issue #273: recurring due-entry auto-posting
//! and nightly autopilot).
//!
//! Lease acquisition, release, and lookup run inside a company-scoped [`Tx`]
//! protected by forced RLS. Cross-company candidate discovery runs inside an
//! unscoped transaction using the narrow SELECT-only
//! `visibooks.scheduler_worker = '1'` RLS policies and immediately clears the
//! setting afterwards.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::scheduler::{SchedulerJobKind, SchedulerRunStatus, truncate_scheduler_error};

use crate::Tx;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchedulerLeaseRow {
    pub company_id: Uuid,
    pub job_kind: SchedulerJobKind,
    pub holder_id: Option<String>,
    pub leased_until: Option<DateTime<Utc>>,
    pub last_run_date: Option<NaiveDate>,
    pub last_started_at: Option<DateTime<Utc>>,
    pub last_finished_at: Option<DateTime<Utc>>,
    pub last_status: Option<SchedulerRunStatus>,
    pub last_error: Option<String>,
    pub consecutive_failures: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Result of attempting to acquire a per-(company, job_kind) scheduler lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAcquisition {
    /// This caller now exclusively owns the lease until `now + lease_ttl`.
    Acquired { holder_id: String },
    /// Another instance currently holds an unexpired lease for this company/job.
    AlreadyLeased,
    /// This company already completed this once-per-day job on `once_per_day_date` (or later).
    AlreadyRanToday,
}

fn lease_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<SchedulerLeaseRow> {
    let raw_kind: &str = r.get("job_kind");
    let job_kind = SchedulerJobKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid scheduler job_kind in db: {raw_kind:?}"))?;
    let raw_status: Option<String> = r.get("last_status");
    let last_status = match raw_status.as_deref() {
        Some(s) => Some(
            SchedulerRunStatus::parse(s)
                .ok_or_else(|| anyhow::anyhow!("invalid scheduler last_status in db: {s:?}"))?,
        ),
        None => None,
    };
    Ok(SchedulerLeaseRow {
        company_id: r.get("company_id"),
        job_kind,
        holder_id: r.get("holder_id"),
        leased_until: r.get("leased_until"),
        last_run_date: r.get("last_run_date"),
        last_started_at: r.get("last_started_at"),
        last_finished_at: r.get("last_finished_at"),
        last_status,
        last_error: r.get("last_error"),
        consecutive_failures: r.get("consecutive_failures"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Atomically acquires an exclusive lease for `(company_id, job_kind)`.
///
/// Must be called inside a company-scoped [`Tx`].
/// - Refuses when another instance holds an unexpired lease (`leased_until > now`).
/// - When `once_per_day_date` is `Some(today)`, also refuses when
///   `last_run_date >= today`.
/// - Reclaims an expired lease (`leased_until <= now`) left behind by a
///   crashed holder.
pub async fn acquire_lease(
    tx: &mut Tx,
    company_id: Uuid,
    job_kind: SchedulerJobKind,
    holder_id: &str,
    lease_ttl: Duration,
    now: DateTime<Utc>,
    once_per_day_date: Option<NaiveDate>,
) -> anyhow::Result<LeaseAcquisition> {
    let leased_until = now + lease_ttl;
    let acquired: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO scheduler_job_leases (
             company_id, job_kind, holder_id, leased_until, last_started_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $5, $5)
         ON CONFLICT (company_id, job_kind) DO UPDATE
         SET holder_id = EXCLUDED.holder_id,
             leased_until = EXCLUDED.leased_until,
             last_started_at = EXCLUDED.last_started_at,
             updated_at = EXCLUDED.updated_at
         WHERE (scheduler_job_leases.leased_until IS NULL OR scheduler_job_leases.leased_until <= $5)
           AND ($6::date IS NULL OR scheduler_job_leases.last_run_date IS NULL OR scheduler_job_leases.last_run_date < $6)
         RETURNING company_id",
    )
    .bind(company_id)
    .bind(job_kind.as_str())
    .bind(holder_id)
    .bind(leased_until)
    .bind(now)
    .bind(once_per_day_date)
    .fetch_optional(&mut **tx)
    .await?;

    if acquired.is_some() {
        return Ok(LeaseAcquisition::Acquired {
            holder_id: holder_id.to_owned(),
        });
    }

    if let Some(today) = once_per_day_date {
        let last_run_date: Option<NaiveDate> = sqlx::query_scalar(
            "SELECT last_run_date
             FROM scheduler_job_leases
             WHERE company_id = $1 AND job_kind = $2",
        )
        .bind(company_id)
        .bind(job_kind.as_str())
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        if last_run_date.is_some_and(|d| d >= today) {
            return Ok(LeaseAcquisition::AlreadyRanToday);
        }
    }

    Ok(LeaseAcquisition::AlreadyLeased)
}

/// Releases the lease held by `holder_id` and records the run's outcome.
///
/// Matches `AND holder_id = $3` so a slow worker whose lease expired and was
/// reclaimed by another instance can never overwrite the new holder's lease.
/// Returns `true` if this holder still owned the lease and updated the row.
#[allow(clippy::too_many_arguments)]
pub async fn release_lease(
    tx: &mut Tx,
    company_id: Uuid,
    job_kind: SchedulerJobKind,
    holder_id: &str,
    status: SchedulerRunStatus,
    mark_run_date: Option<NaiveDate>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let truncated_error = error.map(truncate_scheduler_error);
    let res = sqlx::query(
        "UPDATE scheduler_job_leases
         SET holder_id = NULL,
             leased_until = NULL,
             last_run_date = CASE
                 WHEN $4::date IS NOT NULL THEN GREATEST(COALESCE(last_run_date, $4), $4)
                 ELSE last_run_date
             END,
             last_finished_at = $5,
             last_status = $6,
             last_error = $7,
             consecutive_failures = CASE
                 WHEN $6 = 'failed' THEN consecutive_failures + 1
                 ELSE 0
             END,
             updated_at = $5
         WHERE company_id = $1
           AND job_kind = $2
           AND holder_id = $3",
    )
    .bind(company_id)
    .bind(job_kind.as_str())
    .bind(holder_id)
    .bind(mark_run_date)
    .bind(now)
    .bind(status.as_str())
    .bind(truncated_error.as_deref())
    .execute(&mut **tx)
    .await?;

    Ok(res.rows_affected() > 0)
}

/// Fetches the lease/status row for `(company_id, job_kind)` inside a
/// company-scoped [`Tx`].
pub async fn get_lease(
    tx: &mut Tx,
    company_id: Uuid,
    job_kind: SchedulerJobKind,
) -> anyhow::Result<Option<SchedulerLeaseRow>> {
    let row = sqlx::query(
        "SELECT company_id, job_kind, holder_id, leased_until, last_run_date,
                last_started_at, last_finished_at, last_status, last_error,
                consecutive_failures, created_at, updated_at
         FROM scheduler_job_leases
         WHERE company_id = $1 AND job_kind = $2",
    )
    .bind(company_id)
    .bind(job_kind.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(lease_from_row).transpose()
}

/// Discovers distinct company IDs that have at least one due `pending`
/// scheduled entry on an active recurring journal entry with `auto_post = true`
/// and `company_settings.recurring_auto_post_enabled` enabled (default `true`).
///
/// Must be called in an unscoped transaction (`Store::begin_unscoped`).
pub async fn list_companies_with_due_auto_post_recurring(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.scheduler_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT DISTINCT r.company_id
         FROM scheduled_entries s
         JOIN recurring_journal_entries r
           ON r.company_id = s.company_id AND r.id = s.recurring_entry_id
         LEFT JOIN company_settings cs
           ON cs.company_id = r.company_id
         WHERE r.status = 'active'
           AND r.auto_post = true
           AND s.status = 'pending'
           AND s.scheduled_date <= $1
           AND COALESCE(cs.recurring_auto_post_enabled, true) = true
         ORDER BY r.company_id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.scheduler_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

/// Discovers distinct company IDs eligible for the nightly autopilot pass on
/// `today` (`books_kept_elsewhere = false`, `ledger_start_date IS NOT NULL`,
/// `autopilot_enabled = true`, and no `nightly_autopilot` run recorded for
/// `today` or later).
///
/// Must be called in an unscoped transaction (`Store::begin_unscoped`).
pub async fn list_companies_due_for_autopilot(tx: &mut Tx, today: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.scheduler_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT cs.company_id
         FROM company_settings cs
         LEFT JOIN scheduler_job_leases l
           ON l.company_id = cs.company_id
          AND l.job_kind = 'nightly_autopilot'
         WHERE cs.books_kept_elsewhere = false
           AND cs.ledger_start_date IS NOT NULL
           AND cs.autopilot_enabled = true
           AND (l.last_run_date IS NULL OR l.last_run_date < $1)
         ORDER BY cs.company_id ASC",
    )
    .bind(today)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.scheduler_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}
