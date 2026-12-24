//! Storage for billing plans, billing plan segments, and scheduled invoices
//! (issue #82).
//!
//! Every company-scoped query runs inside a [`Tx`] protected by forced
//! row-level security. Cross-company worker discovery
//! ([`list_companies_with_open_ended_active_plans`] and
//! [`list_companies_with_auto_post_due_invoices`]) uses the narrow SELECT-only
//! `billing_plans_worker_lookup` and `scheduled_invoices_worker_lookup` RLS
//! policies via transaction-local `set_config(...)` and resets the GUC
//! immediately before returning.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::billing_plan::{
    BillingFrequency, BillingPlanStatus, DueMode, EscalationPercentage, EscalationType, ScheduledInvoiceStatus,
    SegmentStatus,
};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingPlan {
    pub id: Uuid,
    pub company_id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub name: String,
    pub description: Option<String>,
    pub status: BillingPlanStatus,
    pub effective_start: NaiveDate,
    pub effective_end: Option<NaiveDate>,
    pub currency: String,
    pub revenue_account_id: Option<Uuid>,
    pub revenue_account_name: Option<String>,
    pub due_mode: DueMode,
    pub net_terms_days: i32,
    pub due_day_of_month: Option<u8>,
    pub schedule_horizon_months: u8,
    pub auto_post_due_invoices: bool,
    pub auto_send_posted_invoices: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingPlanListItem {
    pub plan: BillingPlan,
    pub segments_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingPlanSegment {
    pub id: Uuid,
    pub company_id: Uuid,
    pub billing_plan_id: Uuid,
    pub position: i32,
    pub line_description: String,
    pub amount_cents: Cents,
    pub frequency: BillingFrequency,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub billing_day: u8,
    pub status: SegmentStatus,
    pub escalation_type: EscalationType,
    pub escalation_amount_cents: Cents,
    pub escalation_percentage: EscalationPercentage,
    pub escalation_interval_months: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledInvoice {
    pub id: Uuid,
    pub company_id: Uuid,
    pub billing_plan_id: Uuid,
    pub billing_plan_segment_id: Uuid,
    pub invoice_id: Option<Uuid>,
    pub status: ScheduledInvoiceStatus,
    pub scheduled_date: NaiveDate,
    pub amount_cents: Cents,
    pub line_description: String,
    pub failure_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateScheduledDate,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateScheduledDate => {
                f.write_str("scheduled invoice already exists for this segment and date")
            }
            WriteError::Db(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e
        && db_err.code().as_deref() == Some("23505")
        && db_err.constraint() == Some("scheduled_invoices_segment_date_unique")
    {
        return WriteError::DuplicateScheduledDate;
    }
    WriteError::Db(e.into())
}

const PLAN_SELECT: &str = "bp.id, bp.company_id, bp.contact_id, c.name AS contact_name, \
    bp.name, bp.description, bp.status, bp.effective_start, bp.effective_end, \
    bp.currency, bp.revenue_account_id, a.name AS revenue_account_name, \
    bp.due_mode, bp.net_terms_days, bp.due_day_of_month, bp.schedule_horizon_months, \
    bp.auto_post_due_invoices, bp.auto_send_posted_invoices, bp.created_at, bp.updated_at";

const SEGMENT_SELECT: &str = "id, company_id, billing_plan_id, position, line_description, \
    amount_cents, frequency, start_date, end_date, billing_day, status, \
    escalation_type, escalation_amount_cents, escalation_percentage_ppm, \
    escalation_interval_months, created_at, updated_at";

const SCHEDULED_SELECT: &str = "id, company_id, billing_plan_id, billing_plan_segment_id, \
    invoice_id, status, scheduled_date, amount_cents, line_description, failure_reason, \
    created_at, updated_at";

fn plan_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<BillingPlan> {
    let raw_status: &str = r.get("status");
    let status = BillingPlanStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid billing_plans.status: {raw_status:?}"))?;
    let raw_due_mode: &str = r.get("due_mode");
    let due_mode = DueMode::parse(raw_due_mode)
        .ok_or_else(|| anyhow::anyhow!("invalid billing_plans.due_mode: {raw_due_mode:?}"))?;
    let raw_due_day: Option<i16> = r.get("due_day_of_month");
    let due_day_of_month = raw_due_day
        .map(|d| u8::try_from(d).map_err(|_| anyhow::anyhow!("invalid due_day_of_month: {d}")))
        .transpose()?;
    let raw_horizon: i16 = r.get("schedule_horizon_months");
    let schedule_horizon_months =
        u8::try_from(raw_horizon).map_err(|_| anyhow::anyhow!("invalid schedule_horizon_months: {raw_horizon}"))?;

    Ok(BillingPlan {
        id: r.get("id"),
        company_id: r.get("company_id"),
        contact_id: r.get("contact_id"),
        contact_name: r.get("contact_name"),
        name: r.get("name"),
        description: r.get("description"),
        status,
        effective_start: r.get("effective_start"),
        effective_end: r.get("effective_end"),
        currency: r.get("currency"),
        revenue_account_id: r.get("revenue_account_id"),
        revenue_account_name: r.get("revenue_account_name"),
        due_mode,
        net_terms_days: r.get("net_terms_days"),
        due_day_of_month,
        schedule_horizon_months,
        auto_post_due_invoices: r.get("auto_post_due_invoices"),
        auto_send_posted_invoices: r.get("auto_send_posted_invoices"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn segment_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<BillingPlanSegment> {
    let raw_freq: &str = r.get("frequency");
    let frequency = BillingFrequency::parse(raw_freq)
        .ok_or_else(|| anyhow::anyhow!("invalid billing_plan_segments.frequency: {raw_freq:?}"))?;
    let raw_status: &str = r.get("status");
    let status = SegmentStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid billing_plan_segments.status: {raw_status:?}"))?;
    let raw_esc_type: &str = r.get("escalation_type");
    let escalation_type = EscalationType::parse(raw_esc_type)
        .ok_or_else(|| anyhow::anyhow!("invalid billing_plan_segments.escalation_type: {raw_esc_type:?}"))?;
    let raw_billing_day: i16 = r.get("billing_day");
    let billing_day =
        u8::try_from(raw_billing_day).map_err(|_| anyhow::anyhow!("invalid billing_day: {raw_billing_day}"))?;
    let raw_ppm: i32 = r.get("escalation_percentage_ppm");
    let escalation_percentage = EscalationPercentage::from_ppm(raw_ppm)
        .ok_or_else(|| anyhow::anyhow!("invalid escalation_percentage_ppm: {raw_ppm}"))?;

    Ok(BillingPlanSegment {
        id: r.get("id"),
        company_id: r.get("company_id"),
        billing_plan_id: r.get("billing_plan_id"),
        position: r.get("position"),
        line_description: r.get("line_description"),
        amount_cents: Cents(r.get("amount_cents")),
        frequency,
        start_date: r.get("start_date"),
        end_date: r.get("end_date"),
        billing_day,
        status,
        escalation_type,
        escalation_amount_cents: Cents(r.get("escalation_amount_cents")),
        escalation_percentage,
        escalation_interval_months: r.get("escalation_interval_months"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn scheduled_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ScheduledInvoice> {
    let raw_status: &str = r.get("status");
    let status = ScheduledInvoiceStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid scheduled_invoices.status: {raw_status:?}"))?;

    Ok(ScheduledInvoice {
        id: r.get("id"),
        company_id: r.get("company_id"),
        billing_plan_id: r.get("billing_plan_id"),
        billing_plan_segment_id: r.get("billing_plan_segment_id"),
        invoice_id: r.get("invoice_id"),
        status,
        scheduled_date: r.get("scheduled_date"),
        amount_cents: Cents(r.get("amount_cents")),
        line_description: r.get("line_description"),
        failure_reason: r.get("failure_reason"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub struct NewBillingPlan<'a> {
    pub contact_id: Uuid,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub status: BillingPlanStatus,
    pub effective_start: NaiveDate,
    pub effective_end: Option<NaiveDate>,
    pub currency: &'a str,
    pub revenue_account_id: Option<Uuid>,
    pub due_mode: DueMode,
    pub net_terms_days: i32,
    pub due_day_of_month: Option<u8>,
    pub schedule_horizon_months: u8,
    pub auto_post_due_invoices: bool,
    pub auto_send_posted_invoices: bool,
}

pub struct NewBillingPlanSegment<'a> {
    pub position: i32,
    pub line_description: &'a str,
    pub amount_cents: Cents,
    pub frequency: BillingFrequency,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub billing_day: u8,
    pub status: SegmentStatus,
    pub escalation_type: EscalationType,
    pub escalation_amount_cents: Cents,
    pub escalation_percentage: EscalationPercentage,
    pub escalation_interval_months: i32,
}

pub async fn list_plans(
    tx: &mut Tx,
    status: Option<BillingPlanStatus>,
    contact_id: Option<Uuid>,
) -> anyhow::Result<Vec<BillingPlanListItem>> {
    let sql = format!(
        "SELECT {PLAN_SELECT},
                (SELECT COUNT(*) FROM billing_plan_segments s WHERE s.billing_plan_id = bp.id) AS segments_count
         FROM billing_plans bp
         JOIN contacts c ON c.company_id = bp.company_id AND c.id = bp.contact_id
         LEFT JOIN accounts a ON a.company_id = bp.company_id AND a.id = bp.revenue_account_id
         WHERE ($1::text IS NULL OR bp.status = $1)
           AND ($2::uuid IS NULL OR bp.contact_id = $2)
         ORDER BY bp.created_at DESC, bp.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(BillingPlanStatus::as_str))
        .bind(contact_id)
        .fetch_all(&mut **tx)
        .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let segments_count: i64 = row.get("segments_count");
        out.push(BillingPlanListItem {
            plan: plan_from_row(&row)?,
            segments_count,
        });
    }
    Ok(out)
}

pub async fn get_plan_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BillingPlan>> {
    let sql = format!(
        "SELECT {PLAN_SELECT}
         FROM billing_plans bp
         JOIN contacts c ON c.company_id = bp.company_id AND c.id = bp.contact_id
         LEFT JOIN accounts a ON a.company_id = bp.company_id AND a.id = bp.revenue_account_id
         WHERE bp.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(plan_from_row).transpose()
}

pub async fn get_plan_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BillingPlan>> {
    let locked = sqlx::query("SELECT id FROM billing_plans WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    if locked.is_none() {
        return Ok(None);
    }
    get_plan_by_id(tx, id).await
}

pub async fn create_plan(
    tx: &mut Tx,
    company_id: Uuid,
    new_plan: &NewBillingPlan<'_>,
    segments: &[NewBillingPlanSegment<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<(BillingPlan, Vec<BillingPlanSegment>)> {
    let plan_id = new_id();
    sqlx::query(
        "INSERT INTO billing_plans (
            id, company_id, contact_id, name, description, status,
            effective_start, effective_end, currency, revenue_account_id,
            due_mode, net_terms_days, due_day_of_month, schedule_horizon_months,
            auto_post_due_invoices, auto_send_posted_invoices, created_at, updated_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$17)",
    )
    .bind(plan_id)
    .bind(company_id)
    .bind(new_plan.contact_id)
    .bind(new_plan.name)
    .bind(new_plan.description)
    .bind(new_plan.status.as_str())
    .bind(new_plan.effective_start)
    .bind(new_plan.effective_end)
    .bind(new_plan.currency)
    .bind(new_plan.revenue_account_id)
    .bind(new_plan.due_mode.as_str())
    .bind(new_plan.net_terms_days)
    .bind(new_plan.due_day_of_month.map(i16::from))
    .bind(i16::from(new_plan.schedule_horizon_months))
    .bind(new_plan.auto_post_due_invoices)
    .bind(new_plan.auto_send_posted_invoices)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let mut created_segments = Vec::with_capacity(segments.len());
    for seg in segments {
        created_segments.push(create_segment(tx, company_id, plan_id, seg, now).await?);
    }

    let plan = get_plan_by_id(tx, plan_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted billing_plan not readable"))?;
    let ordered = list_segments_for_plan(tx, plan_id).await?;
    Ok((plan, ordered))
}

pub async fn update_plan(
    tx: &mut Tx,
    id: Uuid,
    update: &NewBillingPlan<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<BillingPlan>> {
    let res = sqlx::query(
        "UPDATE billing_plans
         SET contact_id = $2,
             name = $3,
             description = $4,
             status = $5,
             effective_start = $6,
             effective_end = $7,
             currency = $8,
             revenue_account_id = $9,
             due_mode = $10,
             net_terms_days = $11,
             due_day_of_month = $12,
             schedule_horizon_months = $13,
             auto_post_due_invoices = $14,
             auto_send_posted_invoices = $15,
             updated_at = $16
         WHERE id = $1",
    )
    .bind(id)
    .bind(update.contact_id)
    .bind(update.name)
    .bind(update.description)
    .bind(update.status.as_str())
    .bind(update.effective_start)
    .bind(update.effective_end)
    .bind(update.currency)
    .bind(update.revenue_account_id)
    .bind(update.due_mode.as_str())
    .bind(update.net_terms_days)
    .bind(update.due_day_of_month.map(i16::from))
    .bind(i16::from(update.schedule_horizon_months))
    .bind(update.auto_post_due_invoices)
    .bind(update.auto_send_posted_invoices)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get_plan_by_id(tx, id).await
}

pub async fn set_plan_status(
    tx: &mut Tx,
    id: Uuid,
    status: BillingPlanStatus,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<BillingPlan>> {
    let res = sqlx::query("UPDATE billing_plans SET status = $2, updated_at = $3 WHERE id = $1")
        .bind(id)
        .bind(status.as_str())
        .bind(now)
        .execute(&mut **tx)
        .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get_plan_by_id(tx, id).await
}

pub async fn plan_has_posted_scheduled_invoices(tx: &mut Tx, plan_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM scheduled_invoices
            WHERE billing_plan_id = $1 AND status = 'posted'
        )",
    )
    .bind(plan_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn segment_has_posted_scheduled_invoices(tx: &mut Tx, segment_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM scheduled_invoices
            WHERE billing_plan_segment_id = $1 AND status = 'posted'
        )",
    )
    .bind(segment_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn delete_plan(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM billing_plans WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_segments_for_plan(tx: &mut Tx, plan_id: Uuid) -> anyhow::Result<Vec<BillingPlanSegment>> {
    let sql = format!(
        "SELECT {SEGMENT_SELECT}
         FROM billing_plan_segments
         WHERE billing_plan_id = $1
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(plan_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(segment_from_row).collect()
}

pub async fn create_segment(
    tx: &mut Tx,
    company_id: Uuid,
    billing_plan_id: Uuid,
    seg: &NewBillingPlanSegment<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<BillingPlanSegment> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO billing_plan_segments (
            id, company_id, billing_plan_id, position, line_description, amount_cents,
            frequency, start_date, end_date, billing_day, status,
            escalation_type, escalation_amount_cents, escalation_percentage_ppm,
            escalation_interval_months, created_at, updated_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$16)
        RETURNING {SEGMENT_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(billing_plan_id)
        .bind(seg.position)
        .bind(seg.line_description)
        .bind(seg.amount_cents.0)
        .bind(seg.frequency.as_str())
        .bind(seg.start_date)
        .bind(seg.end_date)
        .bind(i16::from(seg.billing_day))
        .bind(seg.status.as_str())
        .bind(seg.escalation_type.as_str())
        .bind(seg.escalation_amount_cents.0)
        .bind(seg.escalation_percentage.ppm())
        .bind(seg.escalation_interval_months)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    segment_from_row(&row)
}

pub async fn update_segment(
    tx: &mut Tx,
    id: Uuid,
    seg: &NewBillingPlanSegment<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<BillingPlanSegment>> {
    let sql = format!(
        "UPDATE billing_plan_segments
         SET position = $2,
             line_description = $3,
             amount_cents = $4,
             frequency = $5,
             start_date = $6,
             end_date = $7,
             billing_day = $8,
             status = $9,
             escalation_type = $10,
             escalation_amount_cents = $11,
             escalation_percentage_ppm = $12,
             escalation_interval_months = $13,
             updated_at = $14
         WHERE id = $1
         RETURNING {SEGMENT_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(seg.position)
        .bind(seg.line_description)
        .bind(seg.amount_cents.0)
        .bind(seg.frequency.as_str())
        .bind(seg.start_date)
        .bind(seg.end_date)
        .bind(i16::from(seg.billing_day))
        .bind(seg.status.as_str())
        .bind(seg.escalation_type.as_str())
        .bind(seg.escalation_amount_cents.0)
        .bind(seg.escalation_percentage.ppm())
        .bind(seg.escalation_interval_months)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(segment_from_row).transpose()
}

pub async fn delete_segment(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM billing_plan_segments WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_scheduled_invoices(
    tx: &mut Tx,
    billing_plan_id: Option<Uuid>,
    status: Option<ScheduledInvoiceStatus>,
) -> anyhow::Result<Vec<ScheduledInvoice>> {
    let sql = format!(
        "SELECT {SCHEDULED_SELECT}
         FROM scheduled_invoices
         WHERE ($1::uuid IS NULL OR billing_plan_id = $1)
           AND ($2::text IS NULL OR status = $2)
         ORDER BY scheduled_date ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(billing_plan_id)
        .bind(status.map(ScheduledInvoiceStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(scheduled_from_row).collect()
}

pub async fn get_scheduled_invoice_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ScheduledInvoice>> {
    let sql = format!(
        "SELECT {SCHEDULED_SELECT}
         FROM scheduled_invoices
         WHERE id = $1
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub struct NewPendingScheduledInvoice<'a> {
    pub billing_plan_id: Uuid,
    pub billing_plan_segment_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub amount_cents: Cents,
    pub line_description: &'a str,
}

pub async fn create_pending_scheduled_invoice(
    tx: &mut Tx,
    company_id: Uuid,
    item: &NewPendingScheduledInvoice<'_>,
    now: DateTime<Utc>,
) -> Result<ScheduledInvoice, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO scheduled_invoices (
            id, company_id, billing_plan_id, billing_plan_segment_id,
            invoice_id, status, scheduled_date, amount_cents, line_description,
            failure_reason, created_at, updated_at
        ) VALUES ($1,$2,$3,$4,NULL,'pending',$5,$6,$7,NULL,$8,$8)
        RETURNING {SCHEDULED_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(item.billing_plan_id)
        .bind(item.billing_plan_segment_id)
        .bind(item.scheduled_date)
        .bind(item.amount_cents.0)
        .bind(item.line_description)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    scheduled_from_row(&row).map_err(WriteError::Db)
}

pub async fn update_pending_scheduled_invoice(
    tx: &mut Tx,
    id: Uuid,
    amount_cents: Cents,
    line_description: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledInvoice>> {
    let sql = format!(
        "UPDATE scheduled_invoices
         SET amount_cents = $2,
             line_description = $3,
             updated_at = $4
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(amount_cents.0)
        .bind(line_description)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub async fn mark_scheduled_invoice_posted(
    tx: &mut Tx,
    id: Uuid,
    invoice_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledInvoice>> {
    let sql = format!(
        "UPDATE scheduled_invoices
         SET status = 'posted',
             invoice_id = $2,
             failure_reason = NULL,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(invoice_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub async fn mark_scheduled_invoice_failed(
    tx: &mut Tx,
    id: Uuid,
    failure_reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledInvoice>> {
    let sql = format!(
        "UPDATE scheduled_invoices
         SET status = 'failed',
             invoice_id = NULL,
             failure_reason = $2,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(failure_reason)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub async fn mark_scheduled_invoice_skipped(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledInvoice>> {
    let sql = format!(
        "UPDATE scheduled_invoices
         SET status = 'skipped',
             updated_at = $2
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

/// Marks all `pending` scheduled invoices for `plan_id` with
/// `scheduled_date < today` as `skipped_while_paused`. Returns the IDs marked.
pub async fn skip_past_due_while_paused(
    tx: &mut Tx,
    plan_id: Uuid,
    today: NaiveDate,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE scheduled_invoices
         SET status = 'skipped_while_paused',
             updated_at = $3
         WHERE billing_plan_id = $1
           AND status = 'pending'
           AND scheduled_date < $2
         RETURNING id",
    )
    .bind(plan_id)
    .bind(today)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

pub async fn delete_pending_scheduled_invoice(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM scheduled_invoices WHERE id = $1 AND status = 'pending'")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Lists all `pending` scheduled invoices dated on or before `as_of` belonging
/// to `active` billing plans in this company (optionally filtered to one plan
/// and/or to plans with `auto_post_due_invoices = true`).
pub async fn list_due_pending_for_active_plans(
    tx: &mut Tx,
    as_of: NaiveDate,
    billing_plan_id: Option<Uuid>,
    auto_post_only: bool,
) -> anyhow::Result<Vec<ScheduledInvoice>> {
    let rows = sqlx::query(
        "SELECT si.id, si.company_id, si.billing_plan_id, si.billing_plan_segment_id,
                si.invoice_id, si.status, si.scheduled_date, si.amount_cents,
                si.line_description, si.failure_reason, si.created_at, si.updated_at
         FROM scheduled_invoices si
         JOIN billing_plans bp ON bp.company_id = si.company_id AND bp.id = si.billing_plan_id
         WHERE bp.status = 'active'
           AND si.status = 'pending'
           AND si.scheduled_date <= $1
           AND ($2::uuid IS NULL OR si.billing_plan_id = $2)
           AND (NOT $3 OR bp.auto_post_due_invoices = true)
         ORDER BY si.scheduled_date ASC, si.id ASC",
    )
    .bind(as_of)
    .bind(billing_plan_id)
    .bind(auto_post_only)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(scheduled_from_row).collect()
}

/// Lists all active open-ended (`effective_end IS NULL`) billing plan IDs for
/// the current company.
pub async fn list_open_ended_active_plan_ids(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM billing_plans
         WHERE status = 'active'
           AND effective_end IS NULL
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

// ── Cross-company worker discovery (narrow SELECT-only RLS policies) ─────────

/// Discovers distinct company IDs that have at least one active open-ended
/// billing plan (`effective_end IS NULL`). Must be called in an unscoped tx.
pub async fn list_companies_with_open_ended_active_plans(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.billing_plan_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT DISTINCT company_id
         FROM billing_plans
         WHERE status = 'active'
           AND effective_end IS NULL
         ORDER BY company_id ASC",
    )
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.billing_plan_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

/// Discovers distinct company IDs that have at least one due `pending`
/// scheduled invoice on an active plan with `auto_post_due_invoices = true`.
/// Must be called in an unscoped tx.
pub async fn list_companies_with_auto_post_due_invoices(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.billing_plan_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT DISTINCT bp.company_id
         FROM scheduled_invoices si
         JOIN billing_plans bp ON bp.company_id = si.company_id AND bp.id = si.billing_plan_id
         WHERE bp.status = 'active'
           AND bp.auto_post_due_invoices = true
           AND si.status = 'pending'
           AND si.scheduled_date <= $1
         ORDER BY bp.company_id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.billing_plan_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

// ── Rails import helpers (savepoint-isolated idempotent upserts) ─────────────

pub struct ImportBillingPlan<'a> {
    pub contact_id: Uuid,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub status: BillingPlanStatus,
    pub effective_start: NaiveDate,
    pub effective_end: Option<NaiveDate>,
    pub currency: &'a str,
    pub revenue_account_id: Option<Uuid>,
    pub due_mode: DueMode,
    pub net_terms_days: i32,
    pub due_day_of_month: Option<u8>,
    pub schedule_horizon_months: u8,
    pub auto_post_due_invoices: bool,
    pub auto_send_posted_invoices: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn import_upsert_plan_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportBillingPlan<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    let res = async {
        if let Some(id) = existing_id {
            let updated = sqlx::query(
                "UPDATE billing_plans
                 SET contact_id = $2,
                     name = $3,
                     description = $4,
                     status = $5,
                     effective_start = $6,
                     effective_end = $7,
                     currency = $8,
                     revenue_account_id = $9,
                     due_mode = $10,
                     net_terms_days = $11,
                     due_day_of_month = $12,
                     schedule_horizon_months = $13,
                     auto_post_due_invoices = $14,
                     auto_send_posted_invoices = $15,
                     created_at = $16,
                     updated_at = $17
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.contact_id)
            .bind(imp.name)
            .bind(imp.description)
            .bind(imp.status.as_str())
            .bind(imp.effective_start)
            .bind(imp.effective_end)
            .bind(imp.currency)
            .bind(imp.revenue_account_id)
            .bind(imp.due_mode.as_str())
            .bind(imp.net_terms_days)
            .bind(imp.due_day_of_month.map(i16::from))
            .bind(i16::from(imp.schedule_horizon_months))
            .bind(imp.auto_post_due_invoices)
            .bind(imp.auto_send_posted_invoices)
            .bind(imp.created_at)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_write_err)?;
            if updated.rows_affected() > 0 {
                return Ok((id, UpsertOutcome::Updated));
            }
        }
        let id = existing_id.unwrap_or_else(new_id);
        sqlx::query(
            "INSERT INTO billing_plans (
                id, company_id, contact_id, name, description, status,
                effective_start, effective_end, currency, revenue_account_id,
                due_mode, net_terms_days, due_day_of_month, schedule_horizon_months,
                auto_post_due_invoices, auto_send_posted_invoices, created_at, updated_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)",
        )
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.name)
        .bind(imp.description)
        .bind(imp.status.as_str())
        .bind(imp.effective_start)
        .bind(imp.effective_end)
        .bind(imp.currency)
        .bind(imp.revenue_account_id)
        .bind(imp.due_mode.as_str())
        .bind(imp.net_terms_days)
        .bind(imp.due_day_of_month.map(i16::from))
        .bind(i16::from(imp.schedule_horizon_months))
        .bind(imp.auto_post_due_invoices)
        .bind(imp.auto_send_posted_invoices)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .execute(&mut *sp)
        .await
        .map_err(map_write_err)?;
        Ok((id, UpsertOutcome::Inserted))
    }
    .await;

    match res {
        Ok(ok) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(ok)
        }
        Err(err) => {
            sp.rollback().await.ok();
            Err(err)
        }
    }
}

pub struct ImportBillingPlanSegment<'a> {
    pub billing_plan_id: Uuid,
    pub position: i32,
    pub line_description: &'a str,
    pub amount_cents: Cents,
    pub frequency: BillingFrequency,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub billing_day: u8,
    pub status: SegmentStatus,
    pub escalation_type: EscalationType,
    pub escalation_amount_cents: Cents,
    pub escalation_percentage: EscalationPercentage,
    pub escalation_interval_months: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn import_upsert_segment_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportBillingPlanSegment<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    let res = async {
        if let Some(id) = existing_id {
            let updated = sqlx::query(
                "UPDATE billing_plan_segments
                 SET billing_plan_id = $2,
                     position = $3,
                     line_description = $4,
                     amount_cents = $5,
                     frequency = $6,
                     start_date = $7,
                     end_date = $8,
                     billing_day = $9,
                     status = $10,
                     escalation_type = $11,
                     escalation_amount_cents = $12,
                     escalation_percentage_ppm = $13,
                     escalation_interval_months = $14,
                     created_at = $15,
                     updated_at = $16
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.billing_plan_id)
            .bind(imp.position)
            .bind(imp.line_description)
            .bind(imp.amount_cents.0)
            .bind(imp.frequency.as_str())
            .bind(imp.start_date)
            .bind(imp.end_date)
            .bind(i16::from(imp.billing_day))
            .bind(imp.status.as_str())
            .bind(imp.escalation_type.as_str())
            .bind(imp.escalation_amount_cents.0)
            .bind(imp.escalation_percentage.ppm())
            .bind(imp.escalation_interval_months)
            .bind(imp.created_at)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_write_err)?;
            if updated.rows_affected() > 0 {
                return Ok((id, UpsertOutcome::Updated));
            }
        }
        let id = existing_id.unwrap_or_else(new_id);
        sqlx::query(
            "INSERT INTO billing_plan_segments (
                id, company_id, billing_plan_id, position, line_description, amount_cents,
                frequency, start_date, end_date, billing_day, status,
                escalation_type, escalation_amount_cents, escalation_percentage_ppm,
                escalation_interval_months, created_at, updated_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
        )
        .bind(id)
        .bind(company_id)
        .bind(imp.billing_plan_id)
        .bind(imp.position)
        .bind(imp.line_description)
        .bind(imp.amount_cents.0)
        .bind(imp.frequency.as_str())
        .bind(imp.start_date)
        .bind(imp.end_date)
        .bind(i16::from(imp.billing_day))
        .bind(imp.status.as_str())
        .bind(imp.escalation_type.as_str())
        .bind(imp.escalation_amount_cents.0)
        .bind(imp.escalation_percentage.ppm())
        .bind(imp.escalation_interval_months)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .execute(&mut *sp)
        .await
        .map_err(map_write_err)?;
        Ok((id, UpsertOutcome::Inserted))
    }
    .await;

    match res {
        Ok(ok) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(ok)
        }
        Err(err) => {
            sp.rollback().await.ok();
            Err(err)
        }
    }
}

pub struct ImportScheduledInvoice<'a> {
    pub billing_plan_id: Uuid,
    pub billing_plan_segment_id: Uuid,
    pub invoice_id: Option<Uuid>,
    pub status: ScheduledInvoiceStatus,
    pub scheduled_date: NaiveDate,
    pub amount_cents: Cents,
    pub line_description: &'a str,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn import_upsert_scheduled_invoice_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportScheduledInvoice<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    let res = async {
        if let Some(id) = existing_id {
            let updated = sqlx::query(
                "UPDATE scheduled_invoices
                 SET billing_plan_id = $2,
                     billing_plan_segment_id = $3,
                     invoice_id = $4,
                     status = $5,
                     scheduled_date = $6,
                     amount_cents = $7,
                     line_description = $8,
                     created_at = $9,
                     updated_at = $10
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.billing_plan_id)
            .bind(imp.billing_plan_segment_id)
            .bind(imp.invoice_id)
            .bind(imp.status.as_str())
            .bind(imp.scheduled_date)
            .bind(imp.amount_cents.0)
            .bind(imp.line_description)
            .bind(imp.created_at)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_write_err)?;
            if updated.rows_affected() > 0 {
                return Ok((id, UpsertOutcome::Updated));
            }
        }
        let id = existing_id.unwrap_or_else(new_id);
        sqlx::query(
            "INSERT INTO scheduled_invoices (
                id, company_id, billing_plan_id, billing_plan_segment_id,
                invoice_id, status, scheduled_date, amount_cents, line_description,
                failure_reason, created_at, updated_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,NULL,$10,$11)",
        )
        .bind(id)
        .bind(company_id)
        .bind(imp.billing_plan_id)
        .bind(imp.billing_plan_segment_id)
        .bind(imp.invoice_id)
        .bind(imp.status.as_str())
        .bind(imp.scheduled_date)
        .bind(imp.amount_cents.0)
        .bind(imp.line_description)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .execute(&mut *sp)
        .await
        .map_err(map_write_err)?;
        Ok((id, UpsertOutcome::Inserted))
    }
    .await;

    match res {
        Ok(ok) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(ok)
        }
        Err(err) => {
            sp.rollback().await.ok();
            Err(err)
        }
    }
}
