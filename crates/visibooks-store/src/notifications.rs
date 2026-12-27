//! Notification preferences, master settings, delivery log, per-user device
//! push tokens, and crash-safe mobile push outbox storage (issue #111).
//!
//! Company-scoped tables (`notification_settings`, `notification_preferences`,
//! `notification_deliveries`, `push_outbox`) have forced RLS and run inside
//! [`Store::begin`]. Cross-company background retry discovery on `push_outbox`
//! uses the narrow SELECT-only `push_outbox_due_worker_lookup` policy and
//! resets the GUC immediately before returning.
//!
//! `device_push_tokens` is per-user (like `people`); every query filters
//! explicitly by `person_id` or exact token string.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::notification::{
    DEFAULT_MAX_PUSH_ATTEMPTS, DigestFrequency, NotificationChannel, NotificationDeliveryOutcome, NotificationType,
    PushOutboxStatus, PushPlatform,
};

use crate::{Tx, new_id};

// ── Notification settings & preferences ──────────────────────────────────────

/// Persisted per-(company, person) notification settings row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationSettingsRow {
    pub company_id: Uuid,
    pub person_id: Uuid,
    pub email_enabled: bool,
    pub digest_frequency: DigestFrequency,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn settings_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<NotificationSettingsRow> {
    let raw_freq: &str = r.get("digest_frequency");
    let digest_frequency = DigestFrequency::parse(raw_freq)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_settings.digest_frequency: {raw_freq:?}"))?;
    Ok(NotificationSettingsRow {
        company_id: r.get("company_id"),
        person_id: r.get("person_id"),
        email_enabled: r.get("email_enabled"),
        digest_frequency,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Loads one person's notification settings in the scoped company, if stored.
pub async fn get_settings(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Option<NotificationSettingsRow>> {
    let row = sqlx::query(
        "SELECT company_id, person_id, email_enabled, digest_frequency, created_at, updated_at
         FROM notification_settings
         WHERE person_id = $1",
    )
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(settings_from_row).transpose()
}

/// Loads all stored notification settings for the scoped company keyed by `person_id`.
pub async fn list_settings_for_company(tx: &mut Tx) -> anyhow::Result<HashMap<Uuid, NotificationSettingsRow>> {
    let rows = sqlx::query(
        "SELECT company_id, person_id, email_enabled, digest_frequency, created_at, updated_at
         FROM notification_settings",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for row in &rows {
        let parsed = settings_from_row(row)?;
        out.insert(parsed.person_id, parsed);
    }
    Ok(out)
}

/// Inserts or updates a person's master email switch and digest frequency in `company_id`.
pub async fn upsert_settings(
    tx: &mut Tx,
    company_id: Uuid,
    person_id: Uuid,
    email_enabled: bool,
    digest_frequency: DigestFrequency,
    now: DateTime<Utc>,
) -> anyhow::Result<NotificationSettingsRow> {
    let row = sqlx::query(
        "INSERT INTO notification_settings (
             company_id, person_id, email_enabled, digest_frequency, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $5)
         ON CONFLICT (company_id, person_id) DO UPDATE SET
             email_enabled = EXCLUDED.email_enabled,
             digest_frequency = EXCLUDED.digest_frequency,
             updated_at = EXCLUDED.updated_at
         RETURNING company_id, person_id, email_enabled, digest_frequency, created_at, updated_at",
    )
    .bind(company_id)
    .bind(person_id)
    .bind(email_enabled)
    .bind(digest_frequency.as_str())
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    settings_from_row(&row)
}

/// Persisted per-(company, person, notification_type, channel) preference row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPreferenceRow {
    pub company_id: Uuid,
    pub person_id: Uuid,
    pub notification_type: NotificationType,
    pub channel: NotificationChannel,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn preference_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<NotificationPreferenceRow> {
    let raw_type: &str = r.get("notification_type");
    let notification_type = NotificationType::parse(raw_type)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_preferences.notification_type: {raw_type:?}"))?;
    let raw_channel: &str = r.get("channel");
    let channel = NotificationChannel::parse(raw_channel)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_preferences.channel: {raw_channel:?}"))?;
    Ok(NotificationPreferenceRow {
        company_id: r.get("company_id"),
        person_id: r.get("person_id"),
        notification_type,
        channel,
        enabled: r.get("enabled"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Loads all stored preference overrides for `person_id` in the scoped company.
pub async fn list_preferences_for_person(
    tx: &mut Tx,
    person_id: Uuid,
) -> anyhow::Result<HashMap<(NotificationType, NotificationChannel), bool>> {
    let rows = sqlx::query(
        "SELECT company_id, person_id, notification_type, channel, enabled, created_at, updated_at
         FROM notification_preferences
         WHERE person_id = $1",
    )
    .bind(person_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for row in &rows {
        let parsed = preference_from_row(row)?;
        out.insert((parsed.notification_type, parsed.channel), parsed.enabled);
    }
    Ok(out)
}

/// Loads all stored overrides for one `(notification_type, channel)` in the scoped
/// company keyed by `person_id`.
pub async fn list_preferences_for_type_channel(
    tx: &mut Tx,
    notification_type: NotificationType,
    channel: NotificationChannel,
) -> anyhow::Result<HashMap<Uuid, bool>> {
    let rows = sqlx::query(
        "SELECT person_id, enabled
         FROM notification_preferences
         WHERE notification_type = $1 AND channel = $2",
    )
    .bind(notification_type.as_str())
    .bind(channel.as_str())
    .fetch_all(&mut **tx)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for row in rows {
        out.insert(row.get("person_id"), row.get("enabled"));
    }
    Ok(out)
}

/// Inserts or updates a single `(company_id, person_id, notification_type, channel)` override.
pub async fn upsert_preference(
    tx: &mut Tx,
    company_id: Uuid,
    person_id: Uuid,
    notification_type: NotificationType,
    channel: NotificationChannel,
    enabled: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<NotificationPreferenceRow> {
    let row = sqlx::query(
        "INSERT INTO notification_preferences (
             company_id, person_id, notification_type, channel, enabled, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $6)
         ON CONFLICT (company_id, person_id, notification_type, channel) DO UPDATE SET
             enabled = EXCLUDED.enabled,
             updated_at = EXCLUDED.updated_at
         RETURNING company_id, person_id, notification_type, channel, enabled, created_at, updated_at",
    )
    .bind(company_id)
    .bind(person_id)
    .bind(notification_type.as_str())
    .bind(channel.as_str())
    .bind(enabled)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    preference_from_row(&row)
}

// ── Notification delivery log ────────────────────────────────────────────────

/// One persisted row in `notification_deliveries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotificationDeliveryRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub person_id: Uuid,
    pub notification_type: NotificationType,
    pub channel: NotificationChannel,
    pub outcome: NotificationDeliveryOutcome,
    pub reason: Option<String>,
    pub metadata: Value,
    pub outbox_id: Option<Uuid>,
    pub push_queue_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Input for recording one `notification_deliveries` row.
pub struct NewNotificationDelivery<'a> {
    pub person_id: Uuid,
    pub notification_type: NotificationType,
    pub channel: NotificationChannel,
    pub outcome: NotificationDeliveryOutcome,
    pub reason: Option<&'a str>,
    pub metadata: &'a Value,
    pub outbox_id: Option<Uuid>,
    pub push_queue_id: Option<Uuid>,
}

/// Query filter for `notification_delivery.list`.
pub struct NotificationDeliveryFilter {
    pub since: DateTime<Utc>,
    pub notification_type: Option<NotificationType>,
    pub channel: Option<NotificationChannel>,
    pub outcome: Option<NotificationDeliveryOutcome>,
    pub person_id: Option<Uuid>,
    pub limit: i64,
}

fn delivery_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<NotificationDeliveryRow> {
    let raw_type: &str = r.get("notification_type");
    let notification_type = NotificationType::parse(raw_type)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_deliveries.notification_type: {raw_type:?}"))?;
    let raw_channel: &str = r.get("channel");
    let channel = NotificationChannel::parse(raw_channel)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_deliveries.channel: {raw_channel:?}"))?;
    let raw_outcome: &str = r.get("outcome");
    let outcome = NotificationDeliveryOutcome::parse(raw_outcome)
        .ok_or_else(|| anyhow::anyhow!("invalid notification_deliveries.outcome: {raw_outcome:?}"))?;
    Ok(NotificationDeliveryRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        person_id: r.get("person_id"),
        notification_type,
        channel,
        outcome,
        reason: r.get("reason"),
        metadata: r.get("metadata"),
        outbox_id: r.get("outbox_id"),
        push_queue_id: r.get("push_queue_id"),
        created_at: r.get("created_at"),
    })
}

/// Inserts one delivery outcome into `notification_deliveries`.
pub async fn record_delivery(
    tx: &mut Tx,
    company_id: Uuid,
    entry: NewNotificationDelivery<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<NotificationDeliveryRow> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO notification_deliveries (
             id, company_id, person_id, notification_type, channel, outcome,
             reason, metadata, outbox_id, push_queue_id, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING id, company_id, person_id, notification_type, channel, outcome,
                   reason, metadata, outbox_id, push_queue_id, created_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(entry.person_id)
    .bind(entry.notification_type.as_str())
    .bind(entry.channel.as_str())
    .bind(entry.outcome.as_str())
    .bind(entry.reason)
    .bind(entry.metadata)
    .bind(entry.outbox_id)
    .bind(entry.push_queue_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    delivery_from_row(&row)
}

/// Lists notification deliveries for the scoped company within `[since, ..]`
/// matching optional type/channel/outcome/person filters, newest first.
pub async fn list_deliveries(
    tx: &mut Tx,
    filter: NotificationDeliveryFilter,
) -> anyhow::Result<Vec<NotificationDeliveryRow>> {
    let rows = sqlx::query(
        "SELECT id, company_id, person_id, notification_type, channel, outcome,
                reason, metadata, outbox_id, push_queue_id, created_at
         FROM notification_deliveries
         WHERE created_at >= $1
           AND ($2::text IS NULL OR notification_type = $2)
           AND ($3::text IS NULL OR channel = $3)
           AND ($4::text IS NULL OR outcome = $4)
           AND ($5::uuid IS NULL OR person_id = $5)
         ORDER BY created_at DESC, id DESC
         LIMIT $6",
    )
    .bind(filter.since)
    .bind(filter.notification_type.map(NotificationType::as_str))
    .bind(filter.channel.map(NotificationChannel::as_str))
    .bind(filter.outcome.map(NotificationDeliveryOutcome::as_str))
    .bind(filter.person_id)
    .bind(filter.limit.clamp(1, 500))
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(delivery_from_row(row)?);
    }
    Ok(out)
}

// ── Per-user device push tokens ──────────────────────────────────────────────

/// One registered Expo mobile push token belonging to a user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DevicePushTokenRow {
    pub id: Uuid,
    pub person_id: Uuid,
    pub token: String,
    pub platform: Option<PushPlatform>,
    pub device_name: Option<String>,
    pub registered_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn push_token_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DevicePushTokenRow> {
    let raw_platform: Option<&str> = r.get("platform");
    let platform = match raw_platform {
        Some(s) => {
            Some(PushPlatform::parse(s).ok_or_else(|| anyhow::anyhow!("invalid device_push_tokens.platform: {s:?}"))?)
        }
        None => None,
    };
    Ok(DevicePushTokenRow {
        id: r.get("id"),
        person_id: r.get("person_id"),
        token: r.get("token"),
        platform,
        device_name: r.get("device_name"),
        registered_at: r.get("registered_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Lists all Expo mobile push tokens registered for `person_id`, newest first.
pub async fn list_push_tokens_for_person(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Vec<DevicePushTokenRow>> {
    let rows = sqlx::query(
        "SELECT id, person_id, token, platform, device_name, registered_at, updated_at
         FROM device_push_tokens
         WHERE person_id = $1
         ORDER BY registered_at DESC, id DESC",
    )
    .bind(person_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(push_token_from_row(row)?);
    }
    Ok(out)
}

/// Registers (or updates/transfers ownership of) an Expo push token for `person_id`.
pub async fn upsert_push_token(
    tx: &mut Tx,
    person_id: Uuid,
    token: &str,
    platform: Option<PushPlatform>,
    device_name: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<DevicePushTokenRow> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO device_push_tokens (
             id, person_id, token, platform, device_name, registered_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $6)
         ON CONFLICT (token) DO UPDATE SET
             person_id = EXCLUDED.person_id,
             platform = COALESCE(EXCLUDED.platform, device_push_tokens.platform),
             device_name = COALESCE(EXCLUDED.device_name, device_push_tokens.device_name),
             registered_at = EXCLUDED.registered_at,
             updated_at = EXCLUDED.updated_at
         RETURNING id, person_id, token, platform, device_name, registered_at, updated_at",
    )
    .bind(id)
    .bind(person_id)
    .bind(token)
    .bind(platform.map(PushPlatform::as_str))
    .bind(device_name)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    push_token_from_row(&row)
}

/// Removes one push token by `id`, strictly scoped to `person_id`.
pub async fn remove_push_token_by_id(
    tx: &mut Tx,
    person_id: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<DevicePushTokenRow>> {
    let row = sqlx::query(
        "DELETE FROM device_push_tokens
         WHERE id = $1 AND person_id = $2
         RETURNING id, person_id, token, platform, device_name, registered_at, updated_at",
    )
    .bind(id)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(push_token_from_row).transpose()
}

/// Removes one push token by exact `token`, strictly scoped to `person_id`.
pub async fn remove_push_token_by_value(
    tx: &mut Tx,
    person_id: Uuid,
    token: &str,
) -> anyhow::Result<Option<DevicePushTokenRow>> {
    let row = sqlx::query(
        "DELETE FROM device_push_tokens
         WHERE token = $1 AND person_id = $2
         RETURNING id, person_id, token, platform, device_name, registered_at, updated_at",
    )
    .bind(token)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(push_token_from_row).transpose()
}

/// Clears stale tokens reported by Expo as `DeviceNotRegistered`.
pub async fn delete_unregistered_tokens(tx: &mut Tx, tokens: &[String]) -> anyhow::Result<u64> {
    if tokens.is_empty() {
        return Ok(0);
    }
    let res = sqlx::query("DELETE FROM device_push_tokens WHERE token = ANY($1)")
        .bind(tokens)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected())
}

// ── Crash-safe mobile push outbox ────────────────────────────────────────────

/// One persisted row in `push_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutboxRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub person_id: Uuid,
    pub notification_type: NotificationType,
    pub title: String,
    pub body: String,
    pub data: Value,
    pub metadata: Value,
    pub related_record_type: Option<String>,
    pub related_record_id: Option<Uuid>,
    pub status: PushOutboxStatus,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for enqueueing a `pending` row in `push_outbox`.
pub struct QueuedPushEntry<'a> {
    pub person_id: Uuid,
    pub notification_type: NotificationType,
    pub title: &'a str,
    pub body: &'a str,
    pub data: &'a Value,
    pub metadata: &'a Value,
    pub related_record_type: Option<&'a str>,
    pub related_record_id: Option<Uuid>,
    pub max_attempts: Option<i32>,
}

/// Minimal identifier for a due `pending` push row returned to the retry worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuePushItem {
    pub id: Uuid,
    pub company_id: Uuid,
}

const PUSH_OUTBOX_COLS: &str = "id, company_id, person_id, notification_type, title, body, data, metadata, \
    related_record_type, related_record_id, status, attempts, max_attempts, \
    last_attempt_at, next_attempt_at, error, sent_at, created_at, updated_at";

fn push_outbox_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<PushOutboxRow> {
    let raw_type: &str = r.get("notification_type");
    let notification_type = NotificationType::parse(raw_type)
        .ok_or_else(|| anyhow::anyhow!("invalid push_outbox.notification_type: {raw_type:?}"))?;
    let raw_status: &str = r.get("status");
    let status = PushOutboxStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid push_outbox.status: {raw_status:?}"))?;
    Ok(PushOutboxRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        person_id: r.get("person_id"),
        notification_type,
        title: r.get("title"),
        body: r.get("body"),
        data: r.get("data"),
        metadata: r.get("metadata"),
        related_record_type: r.get("related_record_type"),
        related_record_id: r.get("related_record_id"),
        status,
        attempts: r.get("attempts"),
        max_attempts: r.get("max_attempts"),
        last_attempt_at: r.get("last_attempt_at"),
        next_attempt_at: r.get("next_attempt_at"),
        error: r.get("error"),
        sent_at: r.get("sent_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Enqueues a `pending` mobile push row in `push_outbox` inside the caller's transaction.
pub async fn enqueue_push(
    tx: &mut Tx,
    company_id: Uuid,
    entry: QueuedPushEntry<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<PushOutboxRow> {
    let id = new_id();
    let max_attempts = entry.max_attempts.unwrap_or(DEFAULT_MAX_PUSH_ATTEMPTS).max(1);
    let sql = format!(
        "INSERT INTO push_outbox ( \
             id, company_id, person_id, notification_type, title, body, data, metadata, \
             related_record_type, related_record_id, status, attempts, max_attempts, \
             next_attempt_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, \
             $9, $10, 'pending', 0, $11, \
             $12, $12, $12 \
         ) RETURNING {PUSH_OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(entry.person_id)
        .bind(entry.notification_type.as_str())
        .bind(entry.title)
        .bind(entry.body)
        .bind(entry.data)
        .bind(entry.metadata)
        .bind(entry.related_record_type)
        .bind(entry.related_record_id)
        .bind(max_attempts)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    push_outbox_from_row(&row)
}

/// Fetches a single `push_outbox` row by ID within the scoped company.
pub async fn get_push_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PushOutboxRow>> {
    let sql = format!("SELECT {PUSH_OUTBOX_COLS} FROM push_outbox WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(push_outbox_from_row).transpose()
}

/// A claimed (`sending`) push row whose worker died between the claim commit
/// and recording the result would otherwise stay `sending` forever and the
/// notification would be silently lost. After this lease (far longer than the
/// Expo HTTP timeout) it may be claimed again; a duplicate push is preferred
/// to a lost one. A reclaim past `max_attempts` is failed by the caller.
pub const PUSH_SENDING_LEASE_SECS: i64 = 300;

fn stale_push_sending_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::seconds(PUSH_SENDING_LEASE_SECS)
}

/// Atomically claims one due `pending` push row, or a `sending` row whose
/// lease expired (`-> sending`, `attempts += 1`). Caller MUST commit before
/// calling Expo Push API.
pub async fn claim_push_for_sending(
    tx: &mut Tx,
    push_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<PushOutboxRow>> {
    let sql = format!(
        "UPDATE push_outbox \
         SET status = 'sending', \
             attempts = attempts + 1, \
             last_attempt_at = $2, \
             updated_at = $2 \
         WHERE id = $1 \
           AND ( \
               (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $2)) \
               OR (status = 'sending' AND last_attempt_at <= $3) \
           ) \
         RETURNING {PUSH_OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(push_id)
        .bind(now)
        .bind(stale_push_sending_cutoff(now))
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(push_outbox_from_row).transpose()
}

/// Marks a claimed `'sending'` push row as `'sent'`.
pub async fn mark_push_sent(tx: &mut Tx, push_id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<PushOutboxRow>> {
    let sql = format!(
        "UPDATE push_outbox \
         SET status = 'sent', \
             sent_at = $2, \
             error = NULL, \
             next_attempt_at = NULL, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {PUSH_OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(push_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(push_outbox_from_row).transpose()
}

/// Returns a claimed `'sending'` push row back to `'pending'` with backoff.
pub async fn reschedule_push_retry(
    tx: &mut Tx,
    push_id: Uuid,
    error: &str,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<PushOutboxRow>> {
    let sql = format!(
        "UPDATE push_outbox \
         SET status = 'pending', \
             error = $2, \
             next_attempt_at = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {PUSH_OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(push_id)
        .bind(error)
        .bind(next_attempt_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(push_outbox_from_row).transpose()
}

/// Marks a claimed `'sending'` push row as permanently `'failed'`.
pub async fn mark_push_failed(
    tx: &mut Tx,
    push_id: Uuid,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<PushOutboxRow>> {
    let sql = format!(
        "UPDATE push_outbox \
         SET status = 'failed', \
             error = $2, \
             next_attempt_at = NULL, \
             updated_at = $3 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {PUSH_OUTBOX_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(push_id)
        .bind(error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(push_outbox_from_row).transpose()
}

/// Lists due `pending` push outbox row IDs for the currently scoped company.
pub async fn list_due_push_ids_for_company(tx: &mut Tx, now: DateTime<Utc>, limit: i64) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT id
         FROM push_outbox
         WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $1))
            OR (status = 'sending' AND last_attempt_at <= $3)
         ORDER BY COALESCE(next_attempt_at, created_at) ASC, id ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 200))
    .bind(stale_push_sending_cutoff(now))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Lists up to `limit` due `pending` push outbox rows across companies for the
/// background retry worker via the narrow `push_outbox_due_worker_lookup`
/// SELECT policy, immediately resetting the GUC before returning.
pub async fn list_due_push_ids(tx: &mut Tx, now: DateTime<Utc>, limit: i64) -> anyhow::Result<Vec<DuePushItem>> {
    sqlx::query("SELECT set_config('visibooks.push_outbox_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows = sqlx::query(
        "SELECT id, company_id
         FROM push_outbox
         WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $1))
            OR (status = 'sending' AND last_attempt_at <= $3)
         ORDER BY COALESCE(next_attempt_at, created_at) ASC, id ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 200))
    .bind(stale_push_sending_cutoff(now))
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.push_outbox_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    let rows = rows?;
    Ok(rows
        .into_iter()
        .map(|r| DuePushItem {
            id: r.get("id"),
            company_id: r.get("company_id"),
        })
        .collect())
}
