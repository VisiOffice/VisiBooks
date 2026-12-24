//! Invoice reminder policies, reminder steps, and scheduled invoice reminders
//! storage (issue #79).
//!
//! Every company query runs inside a [`Tx`] protected by forced row-level
//! security. Cross-company due discovery (`list_companies_with_due_reminders`)
//! uses the narrow SELECT-only `invoice_reminders_due_worker_lookup` policy
//! and clears the GUC before returning.

use std::collections::{HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::reminder::{ReminderSeverity, ReminderStatus};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored reminder policy row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderPolicy {
    pub id: Uuid,
    pub name: String,
    pub is_default: bool,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Reminder policy paired with its step count (for list views).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderPolicySummary {
    pub policy: ReminderPolicy,
    pub steps_count: i64,
}

/// Stored reminder step row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderStep {
    pub id: Uuid,
    pub reminder_policy_id: Uuid,
    pub position: i32,
    pub offset_days: i32,
    pub severity: ReminderSeverity,
    pub subject_template: String,
    pub body_template: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored scheduled invoice reminder row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceReminder {
    pub id: Uuid,
    pub invoice_id: Uuid,
    pub reminder_step_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub status: ReminderStatus,
    pub sent_at: Option<DateTime<Utc>>,
    pub suppression_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Invoice reminder joined with its step metadata (for invoice detail views
/// and due-reminder processing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceReminderWithStep {
    pub reminder: InvoiceReminder,
    pub step: ReminderStep,
}

const POLICY_COLS: &str = "id, name, is_default, active, created_at, updated_at";
const STEP_COLS: &str = "id, reminder_policy_id, position, offset_days, severity, \
    subject_template, body_template, created_at, updated_at";
const REMINDER_COLS: &str = "id, invoice_id, reminder_step_id, scheduled_date, status, \
    sent_at, suppression_reason, created_at, updated_at";

fn policy_from_row(r: &sqlx::postgres::PgRow) -> ReminderPolicy {
    ReminderPolicy {
        id: r.get("id"),
        name: r.get("name"),
        is_default: r.get("is_default"),
        active: r.get("active"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn step_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ReminderStep> {
    let raw_sev: &str = r.get("severity");
    let severity = ReminderSeverity::parse(raw_sev)
        .ok_or_else(|| anyhow::anyhow!("invalid reminder_steps.severity in db: {raw_sev:?}"))?;
    Ok(ReminderStep {
        id: r.get("id"),
        reminder_policy_id: r.get("reminder_policy_id"),
        position: r.get("position"),
        offset_days: r.get("offset_days"),
        severity,
        subject_template: r.get("subject_template"),
        body_template: r.get("body_template"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn reminder_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<InvoiceReminder> {
    let raw_status: &str = r.get("status");
    let status = ReminderStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid invoice_reminders.status in db: {raw_status:?}"))?;
    Ok(InvoiceReminder {
        id: r.get("id"),
        invoice_id: r.get("invoice_id"),
        reminder_step_id: r.get("reminder_step_id"),
        scheduled_date: r.get("scheduled_date"),
        status,
        sent_at: r.get("sent_at"),
        suppression_reason: r.get("suppression_reason"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn reminder_with_step_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<InvoiceReminderWithStep> {
    let raw_status: &str = r.get("r_status");
    let status = ReminderStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid invoice_reminders.status in db: {raw_status:?}"))?;
    let raw_sev: &str = r.get("s_severity");
    let severity = ReminderSeverity::parse(raw_sev)
        .ok_or_else(|| anyhow::anyhow!("invalid reminder_steps.severity in db: {raw_sev:?}"))?;
    Ok(InvoiceReminderWithStep {
        reminder: InvoiceReminder {
            id: r.get("r_id"),
            invoice_id: r.get("r_invoice_id"),
            reminder_step_id: r.get("r_reminder_step_id"),
            scheduled_date: r.get("r_scheduled_date"),
            status,
            sent_at: r.get("r_sent_at"),
            suppression_reason: r.get("r_suppression_reason"),
            created_at: r.get("r_created_at"),
            updated_at: r.get("r_updated_at"),
        },
        step: ReminderStep {
            id: r.get("s_id"),
            reminder_policy_id: r.get("s_reminder_policy_id"),
            position: r.get("s_position"),
            offset_days: r.get("s_offset_days"),
            severity,
            subject_template: r.get("s_subject_template"),
            body_template: r.get("s_body_template"),
            created_at: r.get("s_created_at"),
            updated_at: r.get("s_updated_at"),
        },
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateDefaultPolicy,
    DuplicateStepPosition,
    DuplicateInvoiceStep,
    PolicyInUse,
    StepInUse,
    StepNotInPolicy,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateDefaultPolicy => f.write_str("a default reminder policy already exists"),
            WriteError::DuplicateStepPosition => f.write_str("duplicate step position within policy"),
            WriteError::DuplicateInvoiceStep => f.write_str("reminder already exists for this invoice and step"),
            WriteError::PolicyInUse => f.write_str("reminder policy is assigned to invoices or has reminders"),
            WriteError::StepInUse => f.write_str("reminder step is referenced by invoice reminders"),
            WriteError::StepNotInPolicy => f.write_str("reminder step does not belong to this policy"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some("reminder_policies_company_default_unique") => return WriteError::DuplicateDefaultPolicy,
                Some("reminder_steps_policy_position_unique") => return WriteError::DuplicateStepPosition,
                Some("invoice_reminders_invoice_step_unique") => return WriteError::DuplicateInvoiceStep,
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23503") {
            match db_err.constraint() {
                Some("invoices_reminder_policy_fk") => return WriteError::PolicyInUse,
                Some("invoice_reminders_step_fk") => return WriteError::StepInUse,
                _ => {}
            }
        }
    }
    WriteError::Db(e.into())
}

// ── Reminder Policies & Steps ─────────────────────────────────────────────────

pub struct NewReminderStep<'a> {
    pub position: i32,
    pub offset_days: i32,
    pub severity: ReminderSeverity,
    pub subject_template: &'a str,
    pub body_template: Option<&'a str>,
}

pub struct UpsertReminderStep<'a> {
    pub id: Option<Uuid>,
    pub position: i32,
    pub offset_days: i32,
    pub severity: ReminderSeverity,
    pub subject_template: &'a str,
    pub body_template: Option<&'a str>,
}

pub async fn list_policies(tx: &mut Tx) -> anyhow::Result<Vec<ReminderPolicySummary>> {
    let rows = sqlx::query(
        "SELECT p.id, p.name, p.is_default, p.active, p.created_at, p.updated_at,
                COUNT(s.id) AS steps_count
         FROM reminder_policies p
         LEFT JOIN reminder_steps s ON s.reminder_policy_id = p.id
         GROUP BY p.id
         ORDER BY p.created_at DESC, p.id DESC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .iter()
        .map(|r| ReminderPolicySummary {
            policy: policy_from_row(r),
            steps_count: r.get("steps_count"),
        })
        .collect())
}

pub async fn get_policy_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReminderPolicy>> {
    let sql = format!("SELECT {POLICY_COLS} FROM reminder_policies WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(policy_from_row))
}

pub async fn get_policy_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ReminderPolicy>> {
    let sql = format!("SELECT {POLICY_COLS} FROM reminder_policies WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(policy_from_row))
}

pub async fn get_default_policy(tx: &mut Tx, active_only: bool) -> anyhow::Result<Option<ReminderPolicy>> {
    let sql = format!(
        "SELECT {POLICY_COLS} \
         FROM reminder_policies \
         WHERE is_default = true AND (NOT $1::bool OR active = true) \
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(active_only)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(policy_from_row))
}

pub async fn list_steps_for_policy(tx: &mut Tx, policy_id: Uuid) -> anyhow::Result<Vec<ReminderStep>> {
    let sql = format!(
        "SELECT {STEP_COLS} \
         FROM reminder_steps \
         WHERE reminder_policy_id = $1 \
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(policy_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(step_from_row).collect()
}

pub async fn get_step_by_id(tx: &mut Tx, step_id: Uuid) -> anyhow::Result<Option<ReminderStep>> {
    let sql = format!("SELECT {STEP_COLS} FROM reminder_steps WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(step_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(step_from_row).transpose()
}

pub async fn create_policy(
    tx: &mut Tx,
    company_id: Uuid,
    name: &str,
    is_default: bool,
    active: bool,
    steps: &[NewReminderStep<'_>],
    now: DateTime<Utc>,
) -> Result<(ReminderPolicy, Vec<ReminderStep>), WriteError> {
    let policy_id = new_id();
    let sql = format!(
        "INSERT INTO reminder_policies (id, company_id, name, is_default, active, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) \
         RETURNING {POLICY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(policy_id)
        .bind(company_id)
        .bind(name)
        .bind(is_default)
        .bind(active)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    let policy = policy_from_row(&row);

    let step_sql = format!(
        "INSERT INTO reminder_steps ( \
             id, company_id, reminder_policy_id, position, offset_days, \
             severity, subject_template, body_template, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9) \
         RETURNING {STEP_COLS}"
    );
    let mut created_steps = Vec::with_capacity(steps.len());
    for s in steps {
        let srow = sqlx::query(sqlx::AssertSqlSafe(step_sql.clone()))
            .bind(new_id())
            .bind(company_id)
            .bind(policy.id)
            .bind(s.position)
            .bind(s.offset_days)
            .bind(s.severity.as_str())
            .bind(s.subject_template)
            .bind(s.body_template)
            .bind(now)
            .fetch_one(&mut **tx)
            .await
            .map_err(map_write_err)?;
        created_steps.push(step_from_row(&srow).map_err(WriteError::Db)?);
    }
    sqlx::query("SET CONSTRAINTS reminder_steps_policy_position_unique IMMEDIATE")
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;

    created_steps.sort_by_key(|s| (s.position, s.id));
    Ok((policy, created_steps))
}

#[allow(clippy::too_many_arguments)]
pub async fn update_policy(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    name: &str,
    is_default: bool,
    active: bool,
    replace_steps: Option<&[UpsertReminderStep<'_>]>,
    now: DateTime<Utc>,
) -> Result<Option<(ReminderPolicy, Vec<ReminderStep>)>, WriteError> {
    let sql = format!(
        "UPDATE reminder_policies \
         SET name = $2, is_default = $3, active = $4, updated_at = $5 \
         WHERE id = $1 \
         RETURNING {POLICY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(name)
        .bind(is_default)
        .bind(active)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let policy = policy_from_row(&row);

    let steps = match replace_steps {
        Some(desired) => {
            let existing = list_steps_for_policy(tx, id).await.map_err(WriteError::Db)?;
            let existing_ids: HashSet<Uuid> = existing.iter().map(|s| s.id).collect();
            let mut keep_ids: HashSet<Uuid> = HashSet::with_capacity(desired.len());
            for item in desired {
                if let Some(sid) = item.id {
                    if !existing_ids.contains(&sid) {
                        return Err(WriteError::StepNotInPolicy);
                    }
                    keep_ids.insert(sid);
                }
            }

            // Defer uniqueness during step update/delete/insert so position swaps succeed.
            sqlx::query("SET CONSTRAINTS reminder_steps_policy_position_unique DEFERRED")
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;

            for old in &existing {
                if !keep_ids.contains(&old.id) {
                    sqlx::query("DELETE FROM reminder_steps WHERE id = $1 AND reminder_policy_id = $2")
                        .bind(old.id)
                        .bind(id)
                        .execute(&mut **tx)
                        .await
                        .map_err(map_write_err)?;
                }
            }

            let upd_sql = format!(
                "UPDATE reminder_steps \
                 SET position = $3, offset_days = $4, severity = $5, \
                     subject_template = $6, body_template = $7, updated_at = $8 \
                 WHERE id = $1 AND reminder_policy_id = $2 \
                 RETURNING {STEP_COLS}"
            );
            let ins_sql = format!(
                "INSERT INTO reminder_steps ( \
                     id, company_id, reminder_policy_id, position, offset_days, \
                     severity, subject_template, body_template, created_at, updated_at \
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9) \
                 RETURNING {STEP_COLS}"
            );

            let mut out = Vec::with_capacity(desired.len());
            for item in desired {
                let srow = if let Some(sid) = item.id {
                    sqlx::query(sqlx::AssertSqlSafe(upd_sql.clone()))
                        .bind(sid)
                        .bind(id)
                        .bind(item.position)
                        .bind(item.offset_days)
                        .bind(item.severity.as_str())
                        .bind(item.subject_template)
                        .bind(item.body_template)
                        .bind(now)
                        .fetch_one(&mut **tx)
                        .await
                        .map_err(map_write_err)?
                } else {
                    sqlx::query(sqlx::AssertSqlSafe(ins_sql.clone()))
                        .bind(new_id())
                        .bind(company_id)
                        .bind(id)
                        .bind(item.position)
                        .bind(item.offset_days)
                        .bind(item.severity.as_str())
                        .bind(item.subject_template)
                        .bind(item.body_template)
                        .bind(now)
                        .fetch_one(&mut **tx)
                        .await
                        .map_err(map_write_err)?
                };
                out.push(step_from_row(&srow).map_err(WriteError::Db)?);
            }

            sqlx::query("SET CONSTRAINTS reminder_steps_policy_position_unique IMMEDIATE")
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;

            out.sort_by_key(|s| (s.position, s.id));
            out
        }
        None => list_steps_for_policy(tx, id).await.map_err(WriteError::Db)?,
    };

    Ok(Some((policy, steps)))
}

pub async fn policy_has_invoices(tx: &mut Tx, policy_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM invoices WHERE reminder_policy_id = $1
         )",
    )
    .bind(policy_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn policy_has_reminders(tx: &mut Tx, policy_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1
             FROM invoice_reminders r
             JOIN reminder_steps s ON s.id = r.reminder_step_id
             WHERE s.reminder_policy_id = $1
         )",
    )
    .bind(policy_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn delete_policy(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM reminder_policies WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

// ── Scheduled Invoice Reminders ───────────────────────────────────────────────

const JOINED_REMINDER_COLS: &str = "r.id AS r_id, r.invoice_id AS r_invoice_id, \
    r.reminder_step_id AS r_reminder_step_id, r.scheduled_date AS r_scheduled_date, \
    r.status AS r_status, r.sent_at AS r_sent_at, r.suppression_reason AS r_suppression_reason, \
    r.created_at AS r_created_at, r.updated_at AS r_updated_at, \
    s.id AS s_id, s.reminder_policy_id AS s_reminder_policy_id, s.position AS s_position, \
    s.offset_days AS s_offset_days, s.severity AS s_severity, \
    s.subject_template AS s_subject_template, s.body_template AS s_body_template, \
    s.created_at AS s_created_at, s.updated_at AS s_updated_at";

pub async fn list_reminders_for_invoice(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<Vec<InvoiceReminderWithStep>> {
    let sql = format!(
        "SELECT {JOINED_REMINDER_COLS} \
         FROM invoice_reminders r \
         JOIN reminder_steps s ON s.id = r.reminder_step_id \
         WHERE r.invoice_id = $1 \
         ORDER BY s.position ASC, r.scheduled_date ASC, r.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(reminder_with_step_from_row).collect()
}

/// Returns the earliest `scheduled_date` among `pending` reminders for each
/// invoice in `invoice_ids` (used by `invoice.list` without N+1 queries).
pub async fn next_pending_reminder_dates(
    tx: &mut Tx,
    invoice_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, NaiveDate>> {
    if invoice_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT invoice_id, MIN(scheduled_date) AS next_date
         FROM invoice_reminders
         WHERE invoice_id = ANY($1) AND status = 'pending'
         GROUP BY invoice_id",
    )
    .bind(invoice_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let inv_id: Uuid = r.get("invoice_id");
        let dt: NaiveDate = r.get("next_date");
        out.insert(inv_id, dt);
    }
    Ok(out)
}

/// Inserts a `pending` reminder for `(invoice_id, step_id)` if one does not
/// already exist; returns `Some(row)` if newly created, `None` if already
/// present.
pub async fn schedule_step_if_missing(
    tx: &mut Tx,
    company_id: Uuid,
    invoice_id: Uuid,
    step_id: Uuid,
    scheduled_date: NaiveDate,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<InvoiceReminder>> {
    let sql = format!(
        "INSERT INTO invoice_reminders ( \
             id, company_id, invoice_id, reminder_step_id, scheduled_date, \
             status, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, 'pending', $6, $6) \
         ON CONFLICT (company_id, invoice_id, reminder_step_id) DO NOTHING \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new_id())
        .bind(company_id)
        .bind(invoice_id)
        .bind(step_id)
        .bind(scheduled_date)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(reminder_from_row).transpose()
}

/// Deletes only `pending` reminders on `invoice_id` (leaving `sent`,
/// `skipped`, and `suppressed` reminders intact). Used when changing an
/// invoice's reminder policy after posting.
pub async fn delete_pending_reminders_for_invoice(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM invoice_reminders WHERE invoice_id = $1 AND status = 'pending'")
        .bind(invoice_id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected())
}

/// Finds an existing reminder for `(invoice_id, step_id)` (locked `FOR UPDATE`)
/// or creates a `pending` reminder scheduled for `scheduled_date`.
pub async fn find_or_create_reminder_for_step(
    tx: &mut Tx,
    company_id: Uuid,
    invoice_id: Uuid,
    step_id: Uuid,
    scheduled_date: NaiveDate,
    now: DateTime<Utc>,
) -> anyhow::Result<InvoiceReminder> {
    if let Some(created) = schedule_step_if_missing(tx, company_id, invoice_id, step_id, scheduled_date, now).await? {
        return Ok(created);
    }
    let sql = format!(
        "SELECT {REMINDER_COLS} \
         FROM invoice_reminders \
         WHERE invoice_id = $1 AND reminder_step_id = $2 \
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .bind(step_id)
        .fetch_one(&mut **tx)
        .await?;
    reminder_from_row(&row)
}

/// Lists and locks all `pending` reminders for the company scheduled on or
/// before `as_of`, ordered deterministically.
pub async fn list_due_pending_for_update(
    tx: &mut Tx,
    as_of: NaiveDate,
) -> anyhow::Result<Vec<InvoiceReminderWithStep>> {
    let sql = format!(
        "SELECT {JOINED_REMINDER_COLS} \
         FROM invoice_reminders r \
         JOIN reminder_steps s ON s.id = r.reminder_step_id \
         WHERE r.status = 'pending' AND r.scheduled_date <= $1 \
         ORDER BY r.scheduled_date ASC, s.position ASC, r.id ASC \
         FOR UPDATE OF r"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(as_of)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(reminder_with_step_from_row).collect()
}

pub async fn mark_reminder_sent(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<InvoiceReminder>> {
    let sql = format!(
        "UPDATE invoice_reminders \
         SET status = 'sent', sent_at = $2, suppression_reason = NULL, updated_at = $2 \
         WHERE id = $1 \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(reminder_from_row).transpose()
}

pub async fn mark_reminder_skipped(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<InvoiceReminder>> {
    let sql = format!(
        "UPDATE invoice_reminders \
         SET status = 'skipped', sent_at = NULL, suppression_reason = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reason)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(reminder_from_row).transpose()
}

pub async fn mark_reminder_suppressed(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<InvoiceReminder>> {
    let sql = format!(
        "UPDATE invoice_reminders \
         SET status = 'suppressed', sent_at = NULL, suppression_reason = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reason)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(reminder_from_row).transpose()
}

/// Records a permanent outbox delivery failure (4xx rejection, exhausted
/// retries, disabled mailer, or a newly suppressed address) on the reminder
/// the outbox row was queued for: `skipped` with `reason`, never `sent` and
/// never back to `pending` (which would make the hourly worker queue a new
/// email for the same reminder every pass, forever).
///
/// Only a reminder currently marked `sent` with NO successfully delivered
/// outbox row is changed, so a manual re-send that fails never erases an
/// earlier real delivery.
pub async fn mark_reminder_delivery_failed(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<InvoiceReminder>> {
    let sql = format!(
        "UPDATE invoice_reminders r \
         SET status = 'skipped', sent_at = NULL, suppression_reason = $2, updated_at = $3 \
         WHERE r.id = $1 AND r.status = 'sent' \
           AND NOT EXISTS ( \
               SELECT 1 FROM email_outbox o \
                WHERE o.related_record_type = 'invoice_reminder' \
                  AND o.related_record_id = r.id \
                  AND o.status = 'sent' \
           ) \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reason)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(reminder_from_row).transpose()
}

/// Discovers distinct `company_id`s with at least one `pending` reminder dated
/// on or before `as_of`. Runs in an unscoped transaction via the narrow
/// `invoice_reminders_due_worker_lookup` SELECT policy and immediately resets
/// the GUC.
pub async fn list_companies_with_due_reminders(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.reminder_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, sqlx::Error> = sqlx::query_scalar(
        "SELECT DISTINCT company_id
         FROM invoice_reminders
         WHERE status = 'pending' AND scheduled_date <= $1
         ORDER BY company_id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.reminder_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportReminderPolicy<'a> {
    pub name: &'a str,
    pub is_default: bool,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportReminderStep<'a> {
    pub reminder_policy_id: Uuid,
    pub position: i32,
    pub offset_days: i32,
    pub severity: ReminderSeverity,
    pub subject_template: &'a str,
    pub body_template: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportInvoiceReminder<'a> {
    pub invoice_id: Uuid,
    pub reminder_step_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub status: ReminderStatus,
    pub sent_at: Option<DateTime<Utc>>,
    pub suppression_reason: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

async fn import_upsert_policy_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportReminderPolicy<'_>,
) -> Result<(ReminderPolicy, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {POLICY_COLS} FROM reminder_policies WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = policy_from_row(&row);
            if cur.name == imp.name && cur.is_default == imp.is_default && cur.active == imp.active {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE reminder_policies \
                 SET name = $2, is_default = $3, active = $4, updated_at = $5 \
                 WHERE id = $1 \
                 RETURNING {POLICY_COLS}"
            );
            let updated = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.name)
                .bind(imp.is_default)
                .bind(imp.active)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            return Ok((policy_from_row(&updated), UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO reminder_policies (id, company_id, name, is_default, active, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING {POLICY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.name)
        .bind(imp.is_default)
        .bind(imp.active)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((policy_from_row(&row), UpsertOutcome::Inserted))
}

pub async fn import_upsert_policy_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportReminderPolicy<'_>,
) -> Result<(ReminderPolicy, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_reminder_policy_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;
    match import_upsert_policy_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_reminder_policy_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_reminder_policy_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_reminder_policy_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

async fn import_upsert_step_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportReminderStep<'_>,
) -> Result<(ReminderStep, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {STEP_COLS} FROM reminder_steps WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = step_from_row(&row).map_err(WriteError::Db)?;
            if cur.reminder_policy_id == imp.reminder_policy_id
                && cur.position == imp.position
                && cur.offset_days == imp.offset_days
                && cur.severity == imp.severity
                && cur.subject_template == imp.subject_template
                && cur.body_template.as_deref() == imp.body_template
            {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE reminder_steps \
                 SET reminder_policy_id = $2, position = $3, offset_days = $4, \
                     severity = $5, subject_template = $6, body_template = $7, updated_at = $8 \
                 WHERE id = $1 \
                 RETURNING {STEP_COLS}"
            );
            let updated = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.reminder_policy_id)
                .bind(imp.position)
                .bind(imp.offset_days)
                .bind(imp.severity.as_str())
                .bind(imp.subject_template)
                .bind(imp.body_template)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            sqlx::query("SET CONSTRAINTS reminder_steps_policy_position_unique IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(map_write_err)?;
            return Ok((step_from_row(&updated).map_err(WriteError::Db)?, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO reminder_steps ( \
             id, company_id, reminder_policy_id, position, offset_days, \
             severity, subject_template, body_template, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING {STEP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.reminder_policy_id)
        .bind(imp.position)
        .bind(imp.offset_days)
        .bind(imp.severity.as_str())
        .bind(imp.subject_template)
        .bind(imp.body_template)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    sqlx::query("SET CONSTRAINTS reminder_steps_policy_position_unique IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((step_from_row(&row).map_err(WriteError::Db)?, UpsertOutcome::Inserted))
}

pub async fn import_upsert_step_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportReminderStep<'_>,
) -> Result<(ReminderStep, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_reminder_step_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;
    match import_upsert_step_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_reminder_step_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_reminder_step_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_reminder_step_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

async fn import_upsert_reminder_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportInvoiceReminder<'_>,
) -> Result<(InvoiceReminder, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {REMINDER_COLS} FROM invoice_reminders WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = reminder_from_row(&row).map_err(WriteError::Db)?;
            if cur.invoice_id == imp.invoice_id
                && cur.reminder_step_id == imp.reminder_step_id
                && cur.scheduled_date == imp.scheduled_date
                && cur.status == imp.status
                && cur.sent_at == imp.sent_at
                && cur.suppression_reason.as_deref() == imp.suppression_reason
            {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE invoice_reminders \
                 SET invoice_id = $2, reminder_step_id = $3, scheduled_date = $4, \
                     status = $5, sent_at = $6, suppression_reason = $7, updated_at = $8 \
                 WHERE id = $1 \
                 RETURNING {REMINDER_COLS}"
            );
            let updated = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.invoice_id)
                .bind(imp.reminder_step_id)
                .bind(imp.scheduled_date)
                .bind(imp.status.as_str())
                .bind(imp.sent_at)
                .bind(imp.suppression_reason)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            return Ok((
                reminder_from_row(&updated).map_err(WriteError::Db)?,
                UpsertOutcome::Updated,
            ));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO invoice_reminders ( \
             id, company_id, invoice_id, reminder_step_id, scheduled_date, \
             status, sent_at, suppression_reason, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING {REMINDER_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.invoice_id)
        .bind(imp.reminder_step_id)
        .bind(imp.scheduled_date)
        .bind(imp.status.as_str())
        .bind(imp.sent_at)
        .bind(imp.suppression_reason)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((
        reminder_from_row(&row).map_err(WriteError::Db)?,
        UpsertOutcome::Inserted,
    ))
}

pub async fn import_upsert_reminder_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportInvoiceReminder<'_>,
) -> Result<(InvoiceReminder, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_invoice_reminder_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;
    match import_upsert_reminder_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_invoice_reminder_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_invoice_reminder_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_invoice_reminder_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}
