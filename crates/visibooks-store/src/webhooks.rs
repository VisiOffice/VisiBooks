//! Outbound webhook endpoints, per-company event-log dispatch cursors, and
//! crash-safe delivery queue storage (issue #85).
//!
//! Every company-scoped query runs inside a [`Tx`] protected by forced
//! row-level security. Cross-company worker discovery uses the narrow
//! SELECT-only `visibooks.webhook_worker = '1'` policies.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::webhook::{
    CONSECUTIVE_FAILURE_THRESHOLD, DEFAULT_MAX_ATTEMPTS, PaymentAppliedWebhookItem, WebhookDeliveryStatus,
    WebhookEndpointStatus,
};

use crate::events::{Event, event_from_row};
use crate::{Tx, new_id};

/// Stored outbound webhook endpoint. Deliberately does NOT implement
/// `Serialize` so `secret_ciphertext` can never leak into command responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookEndpoint {
    pub id: Uuid,
    pub company_id: Uuid,
    pub url: String,
    pub description: Option<String>,
    pub events: Vec<String>,
    pub status: WebhookEndpointStatus,
    pub owner_source: Option<String>,
    pub secret_ciphertext: Vec<u8>,
    pub consecutive_failures: i32,
    pub last_delivery_at: Option<DateTime<Utc>>,
    pub disabled_at: Option<DateTime<Utc>>,
    pub created_after_event_id: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const ENDPOINT_COLS: &str = "id, company_id, url, description, events, status, owner_source, \
    secret_ciphertext, consecutive_failures, last_delivery_at, disabled_at, \
    created_after_event_id, created_at, updated_at";

fn endpoint_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<WebhookEndpoint> {
    let raw_status: &str = r.get("status");
    let status = WebhookEndpointStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid webhook_endpoint status in db: {raw_status}"))?;
    Ok(WebhookEndpoint {
        id: r.get("id"),
        company_id: r.get("company_id"),
        url: r.get("url"),
        description: r.get("description"),
        events: r.get("events"),
        status,
        owner_source: r.get("owner_source"),
        secret_ciphertext: r.get("secret_ciphertext"),
        consecutive_failures: r.get("consecutive_failures"),
        last_delivery_at: r.get("last_delivery_at"),
        disabled_at: r.get("disabled_at"),
        created_after_event_id: r.get("created_after_event_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Stored outbound webhook delivery row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDelivery {
    pub id: Uuid,
    pub company_id: Uuid,
    pub webhook_endpoint_id: Uuid,
    pub event_log_id: Option<i64>,
    pub event_id: String,
    pub event_type: String,
    pub request_body: String,
    pub status: WebhookDeliveryStatus,
    pub http_status: Option<i32>,
    pub response_body: Option<String>,
    pub error_message: Option<String>,
    pub attempt: i32,
    pub max_attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub suppressed_at: Option<DateTime<Utc>>,
    pub redelivery_of_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const DELIVERY_COLS: &str = "id, company_id, webhook_endpoint_id, event_log_id, event_id, \
    event_type, request_body, status, http_status, response_body, error_message, \
    attempt, max_attempts, next_attempt_at, last_attempt_at, delivered_at, \
    suppressed_at, redelivery_of_id, created_at, updated_at";

const DELIVERY_COLS_ALIASED: &str = "d.id, d.company_id, d.webhook_endpoint_id, d.event_log_id, d.event_id, \
    d.event_type, d.request_body, d.status, d.http_status, d.response_body, d.error_message, \
    d.attempt, d.max_attempts, d.next_attempt_at, d.last_attempt_at, d.delivered_at, \
    d.suppressed_at, d.redelivery_of_id, d.created_at, d.updated_at";

fn delivery_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<WebhookDelivery> {
    let raw_status: &str = r.get("status");
    let status = WebhookDeliveryStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid webhook_delivery status in db: {raw_status}"))?;
    Ok(WebhookDelivery {
        id: r.get("id"),
        company_id: r.get("company_id"),
        webhook_endpoint_id: r.get("webhook_endpoint_id"),
        event_log_id: r.get("event_log_id"),
        event_id: r.get("event_id"),
        event_type: r.get("event_type"),
        request_body: r.get("request_body"),
        status,
        http_status: r.get("http_status"),
        response_body: r.get("response_body"),
        error_message: r.get("error_message"),
        attempt: r.get("attempt"),
        max_attempts: r.get("max_attempts"),
        next_attempt_at: r.get("next_attempt_at"),
        last_attempt_at: r.get("last_attempt_at"),
        delivered_at: r.get("delivered_at"),
        suppressed_at: r.get("suppressed_at"),
        redelivery_of_id: r.get("redelivery_of_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Claimed delivery paired with its active endpoint's URL and encrypted secret.
#[derive(Debug, Clone)]
pub struct ClaimedWebhookDelivery {
    pub delivery: WebhookDelivery,
    pub endpoint_url: String,
    pub endpoint_secret_ciphertext: Vec<u8>,
}

// ── Endpoint CRUD ─────────────────────────────────────────────────────────────

pub struct NewWebhookEndpoint<'a> {
    pub id: Uuid,
    pub url: &'a str,
    pub description: Option<&'a str>,
    pub events: &'a [String],
    pub owner_source: Option<&'a str>,
    pub secret_ciphertext: &'a [u8],
    pub created_after_event_id: i64,
}

pub async fn create_endpoint(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewWebhookEndpoint<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let sql = format!(
        "INSERT INTO webhook_endpoints ( \
             id, company_id, url, description, events, status, owner_source, \
             secret_ciphertext, consecutive_failures, created_after_event_id, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, 'active', $6, \
             $7, 0, $8, \
             $9, $9 \
         ) RETURNING {ENDPOINT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.url)
        .bind(new.description)
        .bind(new.events)
        .bind(new.owner_source)
        .bind(new.secret_ciphertext)
        .bind(new.created_after_event_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    endpoint_from_row(&row)
}

pub async fn list_endpoints(
    tx: &mut Tx,
    status: Option<WebhookEndpointStatus>,
) -> anyhow::Result<Vec<WebhookEndpoint>> {
    let sql = format!(
        "SELECT {ENDPOINT_COLS} \
         FROM webhook_endpoints \
         WHERE ($1::text IS NULL OR status = $1) \
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(WebhookEndpointStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(endpoint_from_row).collect()
}

pub async fn get_endpoint_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WebhookEndpoint>> {
    let sql = format!("SELECT {ENDPOINT_COLS} FROM webhook_endpoints WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(endpoint_from_row).transpose()
}

pub async fn get_endpoint_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WebhookEndpoint>> {
    let sql = format!("SELECT {ENDPOINT_COLS} FROM webhook_endpoints WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(endpoint_from_row).transpose()
}

pub struct UpdateWebhookEndpoint<'a> {
    pub url: &'a str,
    pub description: Option<&'a str>,
    pub events: &'a [String],
    pub owner_source: Option<&'a str>,
}

pub async fn update_endpoint(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateWebhookEndpoint<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookEndpoint>> {
    let sql = format!(
        "UPDATE webhook_endpoints \
         SET url = $2, description = $3, events = $4, owner_source = $5, updated_at = $6 \
         WHERE id = $1 \
         RETURNING {ENDPOINT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.url)
        .bind(upd.description)
        .bind(upd.events)
        .bind(upd.owner_source)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(endpoint_from_row).transpose()
}

pub async fn set_endpoint_status(
    tx: &mut Tx,
    id: Uuid,
    status: WebhookEndpointStatus,
    reset_failures: bool,
    min_created_after_event_id: Option<i64>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookEndpoint>> {
    let disabled_at = if status == WebhookEndpointStatus::Disabled {
        Some(now)
    } else {
        None
    };
    let sql = format!(
        "UPDATE webhook_endpoints \
         SET status = $2, \
             consecutive_failures = CASE WHEN $3 THEN 0 ELSE consecutive_failures END, \
             disabled_at = CASE WHEN $2 = 'disabled' THEN COALESCE(disabled_at, $4) ELSE NULL END, \
             created_after_event_id = CASE WHEN $5::bigint IS NOT NULL THEN GREATEST(created_after_event_id, $5) ELSE created_after_event_id END, \
             updated_at = $6 \
         WHERE id = $1 \
         RETURNING {ENDPOINT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(status.as_str())
        .bind(reset_failures)
        .bind(disabled_at)
        .bind(min_created_after_event_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(endpoint_from_row).transpose()
}

pub async fn rotate_endpoint_secret(
    tx: &mut Tx,
    id: Uuid,
    secret_ciphertext: &[u8],
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookEndpoint>> {
    let sql = format!(
        "UPDATE webhook_endpoints \
         SET secret_ciphertext = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {ENDPOINT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(secret_ciphertext)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(endpoint_from_row).transpose()
}

pub async fn delete_endpoint(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM webhook_endpoints WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() == 1)
}

pub async fn list_active_endpoints(tx: &mut Tx) -> anyhow::Result<Vec<WebhookEndpoint>> {
    list_endpoints(tx, Some(WebhookEndpointStatus::Active)).await
}

/// Resets `consecutive_failures = 0` and records `last_delivery_at = now`.
pub async fn record_endpoint_delivery_success(
    tx: &mut Tx,
    endpoint_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE webhook_endpoints \
         SET consecutive_failures = 0, last_delivery_at = $2, updated_at = $2 \
         WHERE id = $1",
    )
    .bind(endpoint_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Increments `consecutive_failures`, records `last_delivery_at = now`, and
/// auto-disables the endpoint once `consecutive_failures >= 10`.
/// Returns `(new_consecutive_failures, now_disabled)`.
pub async fn record_endpoint_delivery_failure(
    tx: &mut Tx,
    endpoint_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<(i32, bool)> {
    let row = sqlx::query(
        "UPDATE webhook_endpoints \
         SET consecutive_failures = consecutive_failures + 1, \
             last_delivery_at = $2, \
             status = CASE WHEN consecutive_failures + 1 >= $3 THEN 'disabled' ELSE status END, \
             disabled_at = CASE WHEN consecutive_failures + 1 >= $3 THEN COALESCE(disabled_at, $2) ELSE disabled_at END, \
             updated_at = $2 \
         WHERE id = $1 \
         RETURNING consecutive_failures, status",
    )
    .bind(endpoint_id)
    .bind(now)
    .bind(CONSECUTIVE_FAILURE_THRESHOLD)
    .fetch_optional(&mut **tx)
    .await?;
    match row {
        Some(r) => {
            let failures: i32 = r.get("consecutive_failures");
            let status: String = r.get("status");
            Ok((failures, status == "disabled"))
        }
        None => Ok((0, true)),
    }
}

// ── Event-log cursor & scanning ───────────────────────────────────────────────

pub async fn max_event_id(tx: &mut Tx) -> anyhow::Result<i64> {
    let max_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events")
        .fetch_one(&mut **tx)
        .await?;
    Ok(max_id)
}

/// Inserts a cursor row initialized at `initial_event_id` if none exists yet.
pub async fn ensure_cursor_initialized(
    tx: &mut Tx,
    company_id: Uuid,
    initial_event_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO webhook_dispatch_cursors (company_id, last_event_id, updated_at) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(initial_event_id.max(0))
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Locks and returns the company's dispatch cursor (`0` if not yet created).
pub async fn lock_or_get_cursor(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> anyhow::Result<i64> {
    ensure_cursor_initialized(tx, company_id, 0, now).await?;
    let last_id: i64 =
        sqlx::query_scalar("SELECT last_event_id FROM webhook_dispatch_cursors WHERE company_id = $1 FOR UPDATE")
            .bind(company_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(last_id)
}

/// Reads the company's current dispatch cursor without locking (for preview).
pub async fn get_cursor(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<i64> {
    let last_id: Option<i64> =
        sqlx::query_scalar("SELECT last_event_id FROM webhook_dispatch_cursors WHERE company_id = $1")
            .bind(company_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(last_id.unwrap_or(0))
}

/// Advances the company's dispatch cursor monotonically (`GREATEST`).
pub async fn advance_cursor(
    tx: &mut Tx,
    company_id: Uuid,
    new_last_event_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO webhook_dispatch_cursors (company_id, last_event_id, updated_at) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (company_id) DO UPDATE \
         SET last_event_id = GREATEST(webhook_dispatch_cursors.last_event_id, EXCLUDED.last_event_id), \
             updated_at = EXCLUDED.updated_at",
    )
    .bind(company_id)
    .bind(new_last_event_id.max(0))
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The highest event id that is safe to advance the cursor to, or `None` while
/// a transaction that inserts this company's events is still in flight.
///
/// Event ids are assigned at insert, not at commit, so the highest VISIBLE id
/// can be above a lower id that commits a moment later; scanning past it would
/// skip that event forever. See `webhook_safe_event_bound` in the migration.
pub async fn safe_event_upper_bound(tx: &mut Tx) -> anyhow::Result<Option<i64>> {
    let bound: Option<i64> = sqlx::query_scalar("SELECT webhook_safe_event_bound()")
        .fetch_one(&mut **tx)
        .await?;
    Ok(bound)
}

/// Reads up to `limit` event-log rows strictly after `after_event_id` and at or
/// below `upper_bound` (from [`safe_event_upper_bound`]), oldest first.
pub async fn list_events_after_cursor(
    tx: &mut Tx,
    after_event_id: i64,
    upper_bound: i64,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let limit = limit.clamp(1, 500);
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id, \
                p.name AS actor_name, p.email AS actor_email, \
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at \
         FROM events e \
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id \
         WHERE e.id > $1 AND e.id <= $3 \
         ORDER BY e.id ASC \
         LIMIT $2",
    )
    .bind(after_event_id)
    .bind(limit)
    .bind(upper_bound)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event_from_row).collect())
}

// ── Deliveries ────────────────────────────────────────────────────────────────

pub struct NewWebhookDelivery<'a> {
    pub webhook_endpoint_id: Uuid,
    pub event_log_id: Option<i64>,
    pub event_id: &'a str,
    pub event_type: &'a str,
    pub request_body: &'a str,
    pub redelivery_of_id: Option<Uuid>,
}

/// Enqueues a pending delivery. Returns `Ok(None)` if an initial delivery for
/// `(company_id, webhook_endpoint_id, event_log_id, event_type)` already exists.
pub async fn enqueue_delivery(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewWebhookDelivery<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO webhook_deliveries ( \
             id, company_id, webhook_endpoint_id, event_log_id, event_id, \
             event_type, request_body, status, attempt, max_attempts, \
             next_attempt_at, redelivery_of_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, \
             $6, $7, 'pending', 0, $8, \
             $9, $10, $9, $9 \
         ) \
         ON CONFLICT (company_id, webhook_endpoint_id, event_log_id, event_type) \
             WHERE event_log_id IS NOT NULL AND redelivery_of_id IS NULL \
             DO NOTHING \
         RETURNING {DELIVERY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.webhook_endpoint_id)
        .bind(new.event_log_id)
        .bind(new.event_id)
        .bind(new.event_type)
        .bind(new.request_body)
        .bind(DEFAULT_MAX_ATTEMPTS)
        .bind(now)
        .bind(new.redelivery_of_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

pub struct DeliveryListFilter<'a> {
    pub webhook_endpoint_id: Uuid,
    pub status: Option<WebhookDeliveryStatus>,
    pub event_type: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

pub struct DeliveryPage {
    pub deliveries: Vec<WebhookDelivery>,
    pub total: i64,
}

pub async fn list_deliveries_for_endpoint(tx: &mut Tx, filter: DeliveryListFilter<'_>) -> anyhow::Result<DeliveryPage> {
    let limit = filter.limit.clamp(1, 100);
    let offset = filter.offset.max(0);

    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) \
         FROM webhook_deliveries \
         WHERE webhook_endpoint_id = $1 \
           AND ($2::text IS NULL OR status = $2) \
           AND ($3::text IS NULL OR event_type = $3)",
    )
    .bind(filter.webhook_endpoint_id)
    .bind(filter.status.map(WebhookDeliveryStatus::as_str))
    .bind(filter.event_type)
    .fetch_one(&mut **tx)
    .await?;

    let sql = format!(
        "SELECT {DELIVERY_COLS} \
         FROM webhook_deliveries \
         WHERE webhook_endpoint_id = $1 \
           AND ($2::text IS NULL OR status = $2) \
           AND ($3::text IS NULL OR event_type = $3) \
         ORDER BY created_at DESC, id DESC \
         LIMIT $4 OFFSET $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.webhook_endpoint_id)
        .bind(filter.status.map(WebhookDeliveryStatus::as_str))
        .bind(filter.event_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut **tx)
        .await?;
    let deliveries = rows.iter().map(delivery_from_row).collect::<anyhow::Result<Vec<_>>>()?;

    Ok(DeliveryPage { deliveries, total })
}

pub async fn get_delivery_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WebhookDelivery>> {
    let sql = format!("SELECT {DELIVERY_COLS} FROM webhook_deliveries WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

/// A claimed (`sending`) delivery whose worker died between the claim commit
/// and recording the result would otherwise stay `sending` forever. After this
/// lease (far longer than the HTTP timeout) it may be claimed again; the
/// receiver de-duplicates on the stable `event_id`.
pub const SENDING_LEASE_SECS: i64 = 300;

fn stale_sending_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::seconds(SENDING_LEASE_SECS)
}

/// Lists due `pending` delivery IDs (and `sending` ones whose lease expired)
/// for this company whose endpoint is `active`.
pub async fn list_due_delivery_ids_for_company(
    tx: &mut Tx,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    let limit = limit.clamp(1, 500);
    let rows = sqlx::query(
        "SELECT d.id \
         FROM webhook_deliveries d \
         JOIN webhook_endpoints e ON e.id = d.webhook_endpoint_id \
         WHERE e.status = 'active' \
           AND ( \
               (d.status = 'pending' AND (d.next_attempt_at IS NULL OR d.next_attempt_at <= $1)) \
               OR (d.status = 'sending' AND d.last_attempt_at <= $3) \
           ) \
         ORDER BY COALESCE(d.next_attempt_at, d.created_at) ASC, d.id ASC \
         LIMIT $2",
    )
    .bind(now)
    .bind(limit)
    .bind(stale_sending_cutoff(now))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Atomically claims one due `pending` delivery for sending (`pending -> sending`,
/// `attempt += 1`) ONLY if its endpoint is still `active`.
///
/// The caller MUST commit this transaction BEFORE performing the HTTP request
/// so two concurrent workers can never send the same delivery twice.
pub async fn claim_delivery_for_sending(
    tx: &mut Tx,
    delivery_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ClaimedWebhookDelivery>> {
    let sql = format!(
        "UPDATE webhook_deliveries d \
         SET status = 'sending', \
             attempt = d.attempt + 1, \
             last_attempt_at = $2, \
             updated_at = $2 \
         FROM webhook_endpoints e \
         WHERE d.id = $1 \
           AND e.id = d.webhook_endpoint_id \
           AND d.suppressed_at IS NULL \
           AND e.status = 'active' \
           AND ( \
               (d.status = 'pending' AND (d.next_attempt_at IS NULL OR d.next_attempt_at <= $2)) \
               OR (d.status = 'sending' AND d.last_attempt_at <= $3) \
           ) \
         RETURNING {DELIVERY_COLS_ALIASED}, \
                   e.url AS endpoint_url, \
                   e.secret_ciphertext AS endpoint_secret_ciphertext"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery_id)
        .bind(now)
        .bind(stale_sending_cutoff(now))
        .fetch_optional(&mut **tx)
        .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    Ok(Some(ClaimedWebhookDelivery {
        delivery: delivery_from_row(&r)?,
        endpoint_url: r.get("endpoint_url"),
        endpoint_secret_ciphertext: r.get("endpoint_secret_ciphertext"),
    }))
}

pub async fn mark_delivery_acknowledged(
    tx: &mut Tx,
    delivery_id: Uuid,
    deduplicated: bool,
    http_status: i32,
    response_body: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let status = if deduplicated {
        WebhookDeliveryStatus::Deduplicated
    } else {
        WebhookDeliveryStatus::Success
    };
    let sql = format!(
        "UPDATE webhook_deliveries \
         SET status = $2, \
             http_status = $3, \
             response_body = $4, \
             error_message = NULL, \
             next_attempt_at = NULL, \
             delivered_at = $5, \
             updated_at = $5 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {DELIVERY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery_id)
        .bind(status.as_str())
        .bind(http_status)
        .bind(response_body)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

pub async fn reschedule_delivery_retry(
    tx: &mut Tx,
    delivery_id: Uuid,
    http_status: Option<i32>,
    response_body: Option<&str>,
    error_message: &str,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let sql = format!(
        "UPDATE webhook_deliveries \
         SET status = 'pending', \
             http_status = $2, \
             response_body = $3, \
             error_message = $4, \
             next_attempt_at = $5, \
             updated_at = $6 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {DELIVERY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery_id)
        .bind(http_status)
        .bind(response_body)
        .bind(error_message)
        .bind(next_attempt_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

pub async fn mark_delivery_failed(
    tx: &mut Tx,
    delivery_id: Uuid,
    http_status: Option<i32>,
    response_body: Option<&str>,
    error_message: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let sql = format!(
        "UPDATE webhook_deliveries \
         SET status = 'failed', \
             http_status = $2, \
             response_body = $3, \
             error_message = $4, \
             next_attempt_at = NULL, \
             updated_at = $5 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {DELIVERY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery_id)
        .bind(http_status)
        .bind(response_body)
        .bind(error_message)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

pub async fn mark_delivery_suppressed(
    tx: &mut Tx,
    delivery_id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let sql = format!(
        "UPDATE webhook_deliveries \
         SET status = 'suppressed', \
             suppressed_at = $2, \
             error_message = $3, \
             next_attempt_at = NULL, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'sending' \
         RETURNING {DELIVERY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(delivery_id)
        .bind(now)
        .bind(reason)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(delivery_from_row).transpose()
}

// ── Cross-company worker discovery ────────────────────────────────────────────

/// Discovers every company that currently has at least one `active` webhook
/// endpoint or at least one due `pending` webhook delivery.
///
/// Must be called inside an unscoped transaction (`Store::begin_unscoped`).
/// Uses the narrow SELECT-only `visibooks.webhook_worker = '1'` RLS policies.
pub async fn list_companies_with_webhook_work(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.webhook_worker', '1', true)")
        .execute(&mut **tx)
        .await?;
    let rows = sqlx::query(
        "SELECT DISTINCT company_id FROM ( \
             SELECT company_id FROM webhook_endpoints WHERE status = 'active' \
             UNION \
             SELECT company_id FROM webhook_deliveries \
              WHERE status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= $1) \
         ) AS c \
         ORDER BY company_id ASC",
    )
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("company_id")).collect())
}

// ── Payload enrichment queries ────────────────────────────────────────────────

/// Returns every active payment application for `payment_id` joined with its
/// invoice's `external_id` and `invoice_number`, ordered deterministically.
///
/// Used both to snapshot active applications onto `payment_applied` events and
/// as a fallback when mapping legacy event rows.
pub async fn list_active_payment_applications_for_webhook(
    tx: &mut Tx,
    payment_id: Uuid,
) -> anyhow::Result<Vec<PaymentAppliedWebhookItem>> {
    let rows = sqlx::query(
        "SELECT pa.invoice_id, i.external_id AS invoice_external_id, i.invoice_number, pa.amount_cents \
         FROM payment_applications pa \
         LEFT JOIN invoices i ON i.id = pa.invoice_id \
         WHERE pa.payment_id = $1 AND pa.status = 'active' \
         ORDER BY pa.created_at ASC, pa.id ASC",
    )
    .bind(payment_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PaymentAppliedWebhookItem {
            invoice_id: r.get("invoice_id"),
            invoice_external_id: r.get("invoice_external_id"),
            invoice_number: r.get("invoice_number"),
            amount_cents: Cents(r.get("amount_cents")),
        })
        .collect())
}

/// Returns the invoice IDs linked to a credit note's active credit applications.
pub async fn list_credit_note_invoice_ids(tx: &mut Tx, credit_note_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT invoice_id \
         FROM credit_applications \
         WHERE credit_note_id = $1 AND status = 'active' \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(credit_note_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("invoice_id")).collect())
}
