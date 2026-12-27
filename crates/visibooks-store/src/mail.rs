//! Outbound email outbox, shared per-company daily email cap, SES webhook
//! lookup, SNS deduplication, and installation-wide bounce/complaint
//! suppression storage.
//!
//! Company-scoped queries run inside a [`Tx`] protected by forced row-level
//! security. Cross-company lookup helpers (`find_outbox_by_provider_message_id`,
//! `list_due_outbox_ids`) use narrow SELECT-only RLS policies via transaction-local
//! `set_config(...)` and reset the GUC immediately before returning.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::mail::{DEFAULT_MAX_OUTBOX_ATTEMPTS, DeliveryStatus, EmailKind, OutboxStatus, SuppressionReason};

use crate::{Tx, new_id};

/// One persisted row in `email_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailOutboxRow {
    pub id: Uuid,
    pub company_id: Uuid,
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
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub payload: Option<Value>,
    pub sent_date: Option<NaiveDate>,
    pub auto_send: bool,
    pub attach_pdf: bool,
    pub delivery_status: Option<DeliveryStatus>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub bounced_at: Option<DateTime<Utc>>,
    pub complained_at: Option<DateTime<Utc>>,
    pub last_event_type: Option<String>,
    pub last_event_at: Option<DateTime<Utc>>,
    pub notification_context: Option<Value>,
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

/// Input payload for enqueueing a deliverable `pending` row in `email_outbox`
/// whose provider call will execute outside the command's database transaction.
pub struct QueuedOutboxEntry<'a> {
    pub kind: EmailKind,
    pub recipients: &'a [String],
    pub from_address: &'a str,
    pub subject: &'a str,
    pub related_record_type: Option<&'a str>,
    pub related_record_id: Option<Uuid>,
    pub payload: &'a Value,
    pub sent_date: Option<NaiveDate>,
    pub auto_send: bool,
    pub attach_pdf: bool,
    pub max_attempts: Option<i32>,
}

/// Minimal identifier for a due `pending` outbox row returned to the retry worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueOutboxItem {
    pub id: Uuid,
    pub company_id: Uuid,
}

/// One row from the installation-wide `email_suppressions` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailSuppression {
    pub email_lower: String,
    pub reason: SuppressionReason,
    pub bounce_type: Option<String>,
    pub bounce_subtype: Option<String>,
    pub complaint_type: Option<String>,
    pub provider_message_id: Option<String>,
    pub suppressed_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const OUTBOX_COLS: &str = "id, company_id, kind, recipients, from_address, subject, related_record_type, \
    related_record_id, status, error, provider_message_id, sent_at, created_at, updated_at, \
    attempts, max_attempts, last_attempt_at, next_attempt_at, payload, sent_date, auto_send, attach_pdf, \
    delivery_status, delivered_at, bounced_at, complained_at, last_event_type, last_event_at, notification_context";

fn outbox_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<EmailOutboxRow> {
    let raw_kind: &str = r.get("kind");
    let kind = EmailKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid email_outbox.kind: {raw_kind:?}"))?;
    let raw_status: &str = r.get("status");
    let status = OutboxStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid email_outbox.status: {raw_status:?}"))?;
    let raw_delivery: Option<&str> = r.get("delivery_status");
    let delivery_status = match raw_delivery {
        Some(raw) => Some(
            DeliveryStatus::parse(raw)
                .ok_or_else(|| anyhow::anyhow!("invalid email_outbox.delivery_status: {raw:?}"))?,
        ),
        None => None,
    };
    Ok(EmailOutboxRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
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
        attempts: r.get("attempts"),
        max_attempts: r.get("max_attempts"),
        last_attempt_at: r.get("last_attempt_at"),
        next_attempt_at: r.get("next_attempt_at"),
        payload: r.get("payload"),
        sent_date: r.get("sent_date"),
        auto_send: r.get("auto_send"),
        attach_pdf: r.get("attach_pdf"),
        delivery_status,
        delivered_at: r.get("delivered_at"),
        bounced_at: r.get("bounced_at"),
        complained_at: r.get("complained_at"),
        last_event_type: r.get("last_event_type"),
        last_event_at: r.get("last_event_at"),
        notification_context: r.get("notification_context"),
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

/// Enqueues a `pending` email in `email_outbox` with its serialized delivery
/// payload so delivery happens outside the originating transaction.
pub async fn enqueue_outbox(
    tx: &mut Tx,
    company_id: Uuid,
    entry: QueuedOutboxEntry<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailOutboxRow> {
    let id = new_id();
    let max_attempts = entry.max_attempts.unwrap_or(DEFAULT_MAX_OUTBOX_ATTEMPTS).max(1);
    let sql = format!(
        "INSERT INTO email_outbox ( \
             id, company_id, kind, recipients, from_address, subject, \
             related_record_type, related_record_id, status, \
             attempts, max_attempts, next_attempt_at, payload, sent_date, \
             auto_send, attach_pdf, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, 'pending', \
             0, $9, $10, $11, $12, \
             $13, $14, $10, $10 \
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
        .bind(max_attempts)
        .bind(now)
        .bind(entry.payload)
        .bind(entry.sent_date)
        .bind(entry.auto_send)
        .bind(entry.attach_pdf)
        .fetch_one(&mut **tx)
        .await?;
    outbox_from_row(&row)
}

/// Enqueues a `pending` notification email in `email_outbox` with structured
/// `notification_context` so post-commit and retry delivery writes final
/// `notification_deliveries` rows.
pub async fn enqueue_notification_outbox(
    tx: &mut Tx,
    company_id: Uuid,
    entry: QueuedOutboxEntry<'_>,
    notification_context: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailOutboxRow> {
    let id = new_id();
    let max_attempts = entry.max_attempts.unwrap_or(DEFAULT_MAX_OUTBOX_ATTEMPTS).max(1);
    let sql = format!(
        "INSERT INTO email_outbox ( \
             id, company_id, kind, recipients, from_address, subject, \
             related_record_type, related_record_id, status, \
             attempts, max_attempts, next_attempt_at, payload, sent_date, \
             auto_send, attach_pdf, notification_context, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, 'pending', \
             0, $9, $10, $11, $12, \
             $13, $14, $15, $10, $10 \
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
        .bind(max_attempts)
        .bind(now)
        .bind(entry.payload)
        .bind(entry.sent_date)
        .bind(entry.auto_send)
        .bind(entry.attach_pdf)
        .bind(notification_context)
        .fetch_one(&mut **tx)
        .await?;
    outbox_from_row(&row)
}

/// Atomically claims one due `pending` outbox row for sending by transitioning
/// it to `'sending'` and incrementing `attempts`.
///
/// The caller MUST commit this transaction BEFORE calling the external mail
/// provider so a crash between send and final commit leaves the row in
/// `'sending'` and never triggers a duplicate send.
pub async fn claim_outbox_for_sending(
    tx: &mut Tx,
    outbox_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let sql = format!(
        "UPDATE email_outbox \
         SET status = 'sending', \
             attempts = attempts + 1, \
             last_attempt_at = $2, \
             updated_at = $2 \
         WHERE id = $1 \
           AND status = 'pending' \
           AND payload IS NOT NULL \
           AND (next_attempt_at IS NULL OR next_attempt_at <= $2) \
         RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
}

/// Marks a claimed `'sending'` outbox row as `'sent'`, stores its
/// `provider_message_id`, and clears the stored payload blob.
pub async fn mark_outbox_sent(
    tx: &mut Tx,
    outbox_id: Uuid,
    provider_message_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let sql = format!(
        "UPDATE email_outbox \
         SET status = 'sent', \
             provider_message_id = $2, \
             sent_at = $3, \
             error = NULL, \
             next_attempt_at = NULL, \
             payload = NULL, \
             updated_at = $3 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .bind(provider_message_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
}

/// Returns a claimed `'sending'` outbox row back to `'pending'` with a retry
/// backoff (`next_attempt_at`) after a retryable provider error (429 / 5xx).
pub async fn reschedule_outbox_retry(
    tx: &mut Tx,
    outbox_id: Uuid,
    error: &str,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let sql = format!(
        "UPDATE email_outbox \
         SET status = 'pending', \
             error = $2, \
             next_attempt_at = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .bind(error)
        .bind(next_attempt_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
}

/// Marks a claimed `'sending'` outbox row as permanently `'failed'` and clears
/// the stored payload blob.
pub async fn mark_outbox_failed(
    tx: &mut Tx,
    outbox_id: Uuid,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let sql = format!(
        "UPDATE email_outbox \
         SET status = 'failed', \
             error = $2, \
             next_attempt_at = NULL, \
             payload = NULL, \
             updated_at = $3 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .bind(error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
}

/// Lists up to `limit` due `pending` outbox rows across companies for the
/// background retry worker. Runs in an unscoped transaction via the narrow
/// `email_outbox_due_worker_lookup` SELECT policy and immediately resets the GUC.
pub async fn list_due_outbox_ids(tx: &mut Tx, now: DateTime<Utc>, limit: i64) -> anyhow::Result<Vec<DueOutboxItem>> {
    sqlx::query("SELECT set_config('visibooks.outbox_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows = sqlx::query(
        "SELECT id, company_id
         FROM email_outbox
         WHERE status = 'pending'
           AND payload IS NOT NULL
           AND (next_attempt_at IS NULL OR next_attempt_at <= $1)
         ORDER BY COALESCE(next_attempt_at, created_at) ASC, id ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 200))
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.outbox_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    let rows = rows?;
    Ok(rows
        .into_iter()
        .map(|r| DueOutboxItem {
            id: r.get("id"),
            company_id: r.get("company_id"),
        })
        .collect())
}

/// Resolves an `email_outbox` row by exact `provider_message_id` from an
/// unscoped transaction (inbound SES SNS webhook) via the narrow
/// `email_outbox_provider_message_id_lookup` SELECT policy.
pub async fn find_outbox_by_provider_message_id(
    tx: &mut Tx,
    provider_message_id: &str,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let trimmed = provider_message_id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    sqlx::query("SELECT set_config('visibooks.email_provider_message_id', $1, true)")
        .bind(trimmed)
        .execute(&mut **tx)
        .await?;

    let sql = format!(
        "SELECT {OUTBOX_COLS} \
         FROM email_outbox \
         WHERE provider_message_id = $1 \
         ORDER BY created_at DESC, id DESC \
         LIMIT 1"
    );
    let found = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(trimmed)
        .fetch_optional(&mut **tx)
        .await;

    if found.is_ok() {
        sqlx::query("SELECT set_config('visibooks.email_provider_message_id', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    found?.as_ref().map(outbox_from_row).transpose()
}

/// Updates an `email_outbox` row with an asynchronous SES delivery/bounce/
/// complaint/open/click/reject event. Must run inside a company-scoped
/// transaction (`visibooks.company_id` set).
pub async fn record_delivery_event(
    tx: &mut Tx,
    outbox_id: Uuid,
    event_type: &str,
    delivery_status: Option<DeliveryStatus>,
    error_detail: Option<&str>,
    event_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<EmailOutboxRow>> {
    let delivery_status_str = delivery_status.map(DeliveryStatus::as_str);
    let delivered_at = matches!(delivery_status, Some(DeliveryStatus::Delivered)).then_some(event_at);
    let bounced_at = matches!(delivery_status, Some(DeliveryStatus::Bounced)).then_some(event_at);
    let complained_at = matches!(delivery_status, Some(DeliveryStatus::Complained)).then_some(event_at);
    let mark_failed = matches!(delivery_status, Some(DeliveryStatus::Rejected));

    let sql = format!(
        "UPDATE email_outbox \
         SET delivery_status = CASE \
                 WHEN $2::text IS NULL THEN delivery_status \
                 WHEN delivery_status IN ('bounced', 'complained') AND $2 = 'delivered' THEN delivery_status \
                 ELSE $2 \
             END, \
             status = CASE WHEN $8 THEN 'failed' ELSE status END, \
             delivered_at = COALESCE(delivered_at, $3), \
             bounced_at = COALESCE(bounced_at, $4), \
             complained_at = COALESCE(complained_at, $5), \
             error = CASE WHEN $6::text IS NOT NULL THEN $6 ELSE error END, \
             last_event_type = $7, \
             last_event_at = $9, \
             updated_at = $10 \
         WHERE id = $1 \
         RETURNING {OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .bind(delivery_status_str)
        .bind(delivered_at)
        .bind(bounced_at)
        .bind(complained_at)
        .bind(error_detail)
        .bind(event_type)
        .bind(mark_failed)
        .bind(event_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
}

/// Reads a single `email_outbox` row inside a company-scoped transaction.
pub async fn get_outbox_by_id(tx: &mut Tx, outbox_id: Uuid) -> anyhow::Result<Option<EmailOutboxRow>> {
    let sql = format!("SELECT {OUTBOX_COLS} FROM email_outbox WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(outbox_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(outbox_from_row).transpose()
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

// ── Installation-wide Email Suppressions & SNS Deduplication ──────────────────

/// Records or updates an address on the installation-wide `email_suppressions`
/// list (hard bounce or spam complaint).
#[allow(clippy::too_many_arguments)]
pub async fn upsert_suppression(
    tx: &mut Tx,
    email: &str,
    reason: SuppressionReason,
    bounce_type: Option<&str>,
    bounce_subtype: Option<&str>,
    complaint_type: Option<&str>,
    provider_message_id: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailSuppression> {
    let email_lower = email.trim().to_ascii_lowercase();
    let row = sqlx::query(
        "INSERT INTO email_suppressions (
             email_lower, reason, bounce_type, bounce_subtype, complaint_type,
             provider_message_id, suppressed_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)
         ON CONFLICT (email_lower) DO UPDATE
         SET reason = EXCLUDED.reason,
             bounce_type = COALESCE(EXCLUDED.bounce_type, email_suppressions.bounce_type),
             bounce_subtype = COALESCE(EXCLUDED.bounce_subtype, email_suppressions.bounce_subtype),
             complaint_type = COALESCE(EXCLUDED.complaint_type, email_suppressions.complaint_type),
             provider_message_id = COALESCE(EXCLUDED.provider_message_id, email_suppressions.provider_message_id),
             updated_at = EXCLUDED.updated_at
         RETURNING email_lower, reason, bounce_type, bounce_subtype, complaint_type,
                   provider_message_id, suppressed_at, updated_at",
    )
    .bind(&email_lower)
    .bind(reason.as_str())
    .bind(bounce_type)
    .bind(bounce_subtype)
    .bind(complaint_type)
    .bind(provider_message_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;

    let raw_reason: &str = row.get("reason");
    let parsed_reason = SuppressionReason::parse(raw_reason)
        .ok_or_else(|| anyhow::anyhow!("invalid email_suppressions.reason: {raw_reason:?}"))?;
    Ok(EmailSuppression {
        email_lower: row.get("email_lower"),
        reason: parsed_reason,
        bounce_type: row.get("bounce_type"),
        bounce_subtype: row.get("bounce_subtype"),
        complaint_type: row.get("complaint_type"),
        provider_message_id: row.get("provider_message_id"),
        suppressed_at: row.get("suppressed_at"),
        updated_at: row.get("updated_at"),
    })
}

/// Returns the normalized lowercase subset of `emails` that are currently
/// suppressed in `email_suppressions`.
pub async fn suppressed_addresses(tx: &mut Tx, emails: &[String]) -> anyhow::Result<Vec<String>> {
    if emails.is_empty() {
        return Ok(Vec::new());
    }
    let lowered: Vec<String> = emails
        .iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if lowered.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT email_lower
         FROM email_suppressions
         WHERE email_lower = ANY($1)",
    )
    .bind(&lowered)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows)
}

/// Records an inbound SNS message ID in `processed_sns_events`.
///
/// Returns `Ok(true)` if the message ID is new and was inserted, or `Ok(false)`
/// if it was already processed (idempotent SNS retry).
pub async fn record_processed_sns_event(
    tx: &mut Tx,
    message_id: &str,
    topic_arn: Option<&str>,
    message_type: &str,
    processed_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let row: Option<String> = sqlx::query_scalar(
        "INSERT INTO processed_sns_events (message_id, topic_arn, message_type, processed_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (message_id) DO NOTHING
         RETURNING message_id",
    )
    .bind(message_id)
    .bind(topic_arn)
    .bind(message_type)
    .bind(processed_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

// ── Shared Daily Email Cap ────────────────────────────────────────────────────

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
/// (used when a committing flow like auto-send on post encounters a permanent
/// transport failure after reserving quota).
pub async fn refund_daily_cap(
    tx: &mut Tx,
    company_id: Uuid,
    sent_date: NaiveDate,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let updated = sqlx::query(
        "UPDATE email_daily_counts
         SET sent_count = sent_count - 1,
             updated_at = $3
         WHERE company_id = $1 AND sent_date = $2 AND sent_count > 1",
    )
    .bind(company_id)
    .bind(sent_date)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() == 0 {
        sqlx::query(
            "DELETE FROM email_daily_counts
             WHERE company_id = $1 AND sent_date = $2 AND sent_count <= 1",
        )
        .bind(company_id)
        .bind(sent_date)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
