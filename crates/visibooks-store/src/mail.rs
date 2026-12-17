//! Outbound email outbox and shared per-company daily email cap storage.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::mail::{EmailKind, OutboxStatus};

use crate::{Tx, new_id};

/// One persisted row in `email_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailOutboxRow {
    pub id: Uuid,
    pub kind: EmailKind,
    pub recipients: Vec<String>,
    pub from_address: String,
    pub subject: String,
    pub related_record_type: Option<String>,
    pub related_record_id: Option<Uuid>,
    pub status: OutboxStatus,
    pub error: Option<String>,
    pub provider_message_id: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input payload for inserting a row into `email_outbox`.
pub struct NewOutboxEntry<'a> {
    pub kind: EmailKind,
    pub recipients: &'a [String],
    pub from_address: &'a str,
    pub subject: &'a str,
    pub related_record_type: Option<&'a str>,
    pub related_record_id: Option<Uuid>,
    pub status: OutboxStatus,
    pub error: Option<&'a str>,
    pub provider_message_id: Option<&'a str>,
    pub sent_at: Option<DateTime<Utc>>,
}

const OUTBOX_COLS: &str = "id, kind, recipients, from_address, subject, related_record_type, \
    related_record_id, status, error, provider_message_id, sent_at, created_at, updated_at";

fn outbox_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<EmailOutboxRow> {
    let raw_kind: &str = r.get("kind");
    let kind = EmailKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid email_outbox.kind: {raw_kind:?}"))?;
    let raw_status: &str = r.get("status");
    let status = OutboxStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid email_outbox.status: {raw_status:?}"))?;
    Ok(EmailOutboxRow {
        id: r.get("id"),
        kind,
        recipients: r.get("recipients"),
        from_address: r.get("from_address"),
        subject: r.get("subject"),
        related_record_type: r.get("related_record_type"),
        related_record_id: r.get("related_record_id"),
        status,
        error: r.get("error"),
        provider_message_id: r.get("provider_message_id"),
        sent_at: r.get("sent_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Appends one entry to `email_outbox` inside the caller's transaction.
pub async fn record_outbox(
    tx: &mut Tx,
    company_id: Uuid,
    entry: NewOutboxEntry<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailOutboxRow> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO email_outbox ( \
             id, company_id, kind, recipients, from_address, subject, \
             related_record_type, related_record_id, status, error, \
             provider_message_id, sent_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, $9, $10, \
             $11, $12, $13, $13 \
         ) RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(entry.kind.as_str())
        .bind(entry.recipients)
        .bind(entry.from_address)
        .bind(entry.subject)
        .bind(entry.related_record_type)
        .bind(entry.related_record_id)
        .bind(entry.status.as_str())
        .bind(entry.error)
        .bind(entry.provider_message_id)
        .bind(entry.sent_at)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    outbox_from_row(&row)
}

/// Lists outbox entries linked to a specific record newest first.
pub async fn list_outbox_for_record(
    tx: &mut Tx,
    related_record_type: &str,
    related_record_id: Uuid,
) -> anyhow::Result<Vec<EmailOutboxRow>> {
    let sql = format!(
        "SELECT {OUTBOX_COLS} \
         FROM email_outbox \
         WHERE related_record_type = $1 AND related_record_id = $2 \
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(related_record_type)
        .bind(related_record_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(outbox_from_row).collect()
}

/// Lists recent outbox entries for the company newest first.
pub async fn list_outbox(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<EmailOutboxRow>> {
    let sql = format!(
        "SELECT {OUTBOX_COLS} \
         FROM email_outbox \
         ORDER BY created_at DESC, id DESC \
         LIMIT $1"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(limit.clamp(1, 500))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(outbox_from_row).collect()
}

/// Result of attempting to consume one slot from the company's shared daily
/// outbound email counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapAttempt {
    Allowed { new_count: i32, cap: i32 },
    Exceeded { current_count: i32, cap: i32 },
}

/// Reads the company's current daily sent email count for `sent_date` (`0` if
/// no emails have been sent on that date yet).
pub async fn daily_sent_count(tx: &mut Tx, company_id: Uuid, sent_date: NaiveDate) -> anyhow::Result<i32> {
    let count: Option<i32> = sqlx::query_scalar(
        "SELECT sent_count
         FROM email_daily_counts
         WHERE company_id = $1 AND sent_date = $2",
    )
    .bind(company_id)
    .bind(sent_date)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(count.unwrap_or(0))
}

/// Atomically checks and increments the company's single daily email counter
/// (shared across invoices, reminders, credit notes, receipts, and statements)
/// if `sent_count < cap`.
///
/// Runs inside the caller's transaction so previews and rolled-back sends
/// never leak quota.
pub async fn try_consume_daily_cap(
    tx: &mut Tx,
    company_id: Uuid,
    sent_date: NaiveDate,
    cap: i32,
    now: DateTime<Utc>,
) -> anyhow::Result<CapAttempt> {
    if cap <= 0 {
        let current_count = daily_sent_count(tx, company_id, sent_date).await?;
        return Ok(CapAttempt::Exceeded { current_count, cap });
    }

    let row = sqlx::query(
        "INSERT INTO email_daily_counts (company_id, sent_date, sent_count, updated_at)
         VALUES ($1, $2, 1, $3)
         ON CONFLICT (company_id, sent_date) DO UPDATE
         SET sent_count = email_daily_counts.sent_count + 1,
             updated_at = EXCLUDED.updated_at
         WHERE email_daily_counts.sent_count < $4
         RETURNING sent_count",
    )
    .bind(company_id)
    .bind(sent_date)
    .bind(now)
    .bind(cap)
    .fetch_optional(&mut **tx)
    .await?;

    match row {
        Some(r) => Ok(CapAttempt::Allowed {
            new_count: r.get("sent_count"),
            cap,
        }),
        None => {
            let current_count = daily_sent_count(tx, company_id, sent_date).await?;
            Ok(CapAttempt::Exceeded { current_count, cap })
        }
    }
}

/// Refunds one slot from `email_daily_counts` inside the current transaction
/// (used when a committing flow like auto-send on post encounters a transport
/// failure after reserving quota).
pub async fn refund_daily_cap(
    tx: &mut Tx,
    company_id: Uuid,
    sent_date: NaiveDate,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE email_daily_counts
         SET sent_count = GREATEST(sent_count - 1, 0),
             updated_at = $3
         WHERE company_id = $1 AND sent_date = $2",
    )
    .bind(company_id)
    .bind(sent_date)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
