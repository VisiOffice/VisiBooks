//! Accounting periods storage. Every query runs inside a company-scoped
//! transaction from [`crate::Store::begin`], where RLS isolates by `company_id`.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::period::{PeriodResolution, PeriodRuleError, PeriodStatus, resolve_period_for_date};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

const PG_EXCLUSION_VIOLATION: &str = "23P01";
const PG_FOREIGN_KEY_VIOLATION: &str = "23503";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Period {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Compact representation used in reopen impact reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodSummary {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
}

/// Result of [`ensure_open_period_for`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredPeriod {
    pub period: Period,
    /// `true` when this call auto-created a new calendar-month period.
    pub created: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum PeriodError {
    #[error("period '{}' ({} to {}) is closed", .0.name, .0.start_date, .0.end_date)]
    Closed(Period),
    #[error("period overlaps an existing period")]
    Overlap,
    #[error("period is referenced by existing ledger records")]
    Referenced,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn is_pg_code(err: &sqlx::Error, code: &str) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some(code))
}

fn period_from_row(r: &sqlx::postgres::PgRow) -> Result<Period, sqlx::Error> {
    let raw_status: &str = r.get("status");
    let status = PeriodStatus::parse(raw_status)
        .ok_or_else(|| sqlx::Error::Decode(format!("unknown period status: {raw_status}").into()))?;
    Ok(Period {
        id: r.get("id"),
        name: r.get("name"),
        start_date: r.get("start_date"),
        end_date: r.get("end_date"),
        status,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Lists periods for the current company ordered by `start_date`.
pub async fn list(tx: &mut Tx, status: Option<PeriodStatus>) -> Result<Vec<Period>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods
         WHERE ($1::text IS NULL OR status = $1)
         ORDER BY start_date ASC, id ASC",
    )
    .bind(status.map(PeriodStatus::as_str))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(period_from_row).collect()
}

/// Lists all closed periods for the current company ordered by `start_date`,
/// taking a `FOR SHARE` row lock to serialize against concurrent close/reopen.
pub async fn list_closed_for_share(tx: &mut Tx) -> Result<Vec<Period>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods
         WHERE status = 'closed'
         ORDER BY start_date ASC, id ASC
         FOR SHARE",
    )
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(period_from_row).collect()
}

pub async fn get(tx: &mut Tx, id: Uuid) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(period_from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(period_from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    name: &str,
    start_date: NaiveDate,
    end_date: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Period, PeriodError> {
    let id = new_id();
    let res = sqlx::query(
        "INSERT INTO periods (id, company_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'open', $6, $6)
         RETURNING id, name, start_date, end_date, status, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(name)
    .bind(start_date)
    .bind(end_date)
    .bind(now)
    .fetch_one(&mut **tx)
    .await;

    match res {
        Ok(row) => Ok(period_from_row(&row)?),
        Err(err) if is_pg_code(&err, PG_EXCLUSION_VIOLATION) => Err(PeriodError::Overlap),
        Err(err) => Err(PeriodError::Db(err)),
    }
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    name: &str,
    start_date: NaiveDate,
    end_date: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Option<Period>, PeriodError> {
    let res = sqlx::query(
        "UPDATE periods
         SET name = $2, start_date = $3, end_date = $4, updated_at = $5
         WHERE id = $1
         RETURNING id, name, start_date, end_date, status, created_at, updated_at",
    )
    .bind(id)
    .bind(name)
    .bind(start_date)
    .bind(end_date)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await;

    match res {
        Ok(row) => Ok(row.as_ref().map(period_from_row).transpose()?),
        Err(err) if is_pg_code(&err, PG_EXCLUSION_VIOLATION) => Err(PeriodError::Overlap),
        Err(err) => Err(PeriodError::Db(err)),
    }
}

pub async fn set_status(
    tx: &mut Tx,
    id: Uuid,
    status: PeriodStatus,
    now: DateTime<Utc>,
) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "UPDATE periods
         SET status = $2, updated_at = $3
         WHERE id = $1
         RETURNING id, name, start_date, end_date, status, created_at, updated_at",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(period_from_row).transpose()
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> Result<bool, PeriodError> {
    let res = sqlx::query("DELETE FROM periods WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await;
    match res {
        Ok(done) => Ok(done.rows_affected() == 1),
        Err(err) if is_pg_code(&err, PG_FOREIGN_KEY_VIOLATION) => Err(PeriodError::Referenced),
        Err(err) => Err(PeriodError::Db(err)),
    }
}

/// Later periods of the current company that are already closed.
pub async fn list_downstream_closed(tx: &mut Tx, after_end_date: NaiveDate) -> Result<Vec<PeriodSummary>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, start_date, end_date
         FROM periods
         WHERE status = 'closed' AND start_date > $1
         ORDER BY start_date ASC, id ASC",
    )
    .bind(after_end_date)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| PeriodSummary {
            id: r.get("id"),
            name: r.get("name"),
            start_date: r.get("start_date"),
            end_date: r.get("end_date"),
        })
        .collect())
}

/// Finds the period whose range `[start_date, end_date]` covers `date`, if any.
pub async fn find_covering_date(tx: &mut Tx, date: NaiveDate) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods
         WHERE start_date <= $1 AND end_date >= $1",
    )
    .bind(date)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(period_from_row).transpose()
}

/// Finds the open period covering `date`, or auto-creates the calendar-month
/// open period (e.g. `"January 2026"`) when no period covers `date`.
///
/// Refuses with [`PeriodError::Closed`] when a non-open period covers `date`,
/// and with [`PeriodError::Overlap`] when a partial-month period overlaps the
/// calendar month without covering `date`.
///
/// Safe under concurrent callers: uses a savepoint around `INSERT` so a lost
/// race against `periods_no_overlap` re-reads the winning period without
/// aborting the outer transaction.
pub async fn ensure_open_period_for(
    tx: &mut Tx,
    company_id: Uuid,
    date: NaiveDate,
    now: DateTime<Utc>,
) -> Result<EnsuredPeriod, PeriodError> {
    let existing = find_covering_date(tx, date).await?;
    let cal = match resolve_period_for_date(date, existing.as_ref().map(|p| p.status)) {
        Ok(PeriodResolution::UseExisting) => {
            return Ok(EnsuredPeriod {
                period: existing.expect("UseExisting implies covering period"),
                created: false,
            });
        }
        Err(PeriodRuleError::PeriodLocked { .. }) => {
            return Err(PeriodError::Closed(
                existing.expect("PeriodLocked implies covering period"),
            ));
        }
        Err(other) => {
            return Err(PeriodError::Db(sqlx::Error::Protocol(other.to_string())));
        }
        Ok(PeriodResolution::CreateCalendarMonth(cal)) => cal,
    };

    let id = new_id();
    let mut sp = tx.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO periods (id, company_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'open', $6, $6)
         RETURNING id, name, start_date, end_date, status, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(&cal.name)
    .bind(cal.start_date)
    .bind(cal.end_date)
    .bind(now)
    .fetch_one(&mut *sp)
    .await;

    match inserted {
        Ok(row) => {
            sp.commit().await?;
            Ok(EnsuredPeriod {
                period: period_from_row(&row)?,
                created: true,
            })
        }
        Err(err) if is_pg_code(&err, PG_EXCLUSION_VIOLATION) => {
            sp.rollback().await?;
            if let Some(existing) = find_covering_date(tx, date).await? {
                if existing.status.accepts_edits() {
                    Ok(EnsuredPeriod {
                        period: existing,
                        created: false,
                    })
                } else {
                    Err(PeriodError::Closed(existing))
                }
            } else {
                Err(PeriodError::Overlap)
            }
        }
        Err(err) => {
            sp.rollback().await?;
            Err(PeriodError::Db(err))
        }
    }
}

// ── Rails import upserts ──────────────────────────────────────────────────────

/// Inserts or updates a period for Rails import inside a savepoint so an
/// overlap violation rolls back only this row without poisoning the outer
/// transaction.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    name: &str,
    start_date: NaiveDate,
    end_date: NaiveDate,
    status: PeriodStatus,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> Result<(Period, UpsertOutcome), PeriodError> {
    let mut sp = tx.begin().await?;

    if let Some(id) = existing_id {
        let existing = sqlx::query(
            "SELECT id, name, start_date, end_date, status, created_at, updated_at
             FROM periods WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *sp)
        .await?;

        if let Some(row) = existing {
            let cur = period_from_row(&row)?;
            if cur.name == name && cur.start_date == start_date && cur.end_date == end_date && cur.status == status {
                sp.commit().await?;
                return Ok((cur, UpsertOutcome::Unchanged));
            }

            let res = sqlx::query(
                "UPDATE periods
                 SET name = $2, start_date = $3, end_date = $4, status = $5, updated_at = $6
                 WHERE id = $1
                 RETURNING id, name, start_date, end_date, status, created_at, updated_at",
            )
            .bind(id)
            .bind(name)
            .bind(start_date)
            .bind(end_date)
            .bind(status.as_str())
            .bind(updated_at)
            .fetch_one(&mut *sp)
            .await;

            return match res {
                Ok(updated) => {
                    sp.commit().await?;
                    Ok((period_from_row(&updated)?, UpsertOutcome::Updated))
                }
                Err(err) if is_pg_code(&err, PG_EXCLUSION_VIOLATION) => {
                    sp.rollback().await?;
                    Err(PeriodError::Overlap)
                }
                Err(err) => {
                    sp.rollback().await?;
                    Err(PeriodError::Db(err))
                }
            };
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let res = sqlx::query(
        "INSERT INTO periods (id, company_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING id, name, start_date, end_date, status, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(name)
    .bind(start_date)
    .bind(end_date)
    .bind(status.as_str())
    .bind(created_at)
    .bind(updated_at)
    .fetch_one(&mut *sp)
    .await;

    match res {
        Ok(row) => {
            sp.commit().await?;
            Ok((period_from_row(&row)?, UpsertOutcome::Inserted))
        }
        Err(err) if is_pg_code(&err, PG_EXCLUSION_VIOLATION) => {
            sp.rollback().await?;
            Err(PeriodError::Overlap)
        }
        Err(err) => {
            sp.rollback().await?;
            Err(PeriodError::Db(err))
        }
    }
}

/// Finds and locks (`FOR UPDATE`) the period covering `date`, if any.
pub async fn find_covering_date_for_update(tx: &mut Tx, date: NaiveDate) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods
         WHERE start_date <= $1 AND end_date >= $1
         FOR UPDATE",
    )
    .bind(date)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(period_from_row).transpose()
}

/// Lists one cursor page of periods ordered strictly by `id ASC` for adapter
/// catalog syncs. Fetches up to `limit + 1` rows so the caller can determine
/// `has_more`.
pub async fn list_page_by_id(tx: &mut Tx, after: Option<Uuid>, limit: i64) -> Result<Vec<Period>, sqlx::Error> {
    let fetch_limit = limit.clamp(1, 100) + 1;
    let rows = sqlx::query(
        "SELECT id, name, start_date, end_date, status, created_at, updated_at
         FROM periods
         WHERE ($1::uuid IS NULL OR id > $1)
         ORDER BY id ASC
         LIMIT $2",
    )
    .bind(after)
    .bind(fetch_limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(period_from_row).collect()
}
