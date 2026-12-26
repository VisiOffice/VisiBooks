//! Outbound webhook delivery inspection, manual redelivery, and single-company
//! dispatch commands (`webhook_delivery.*`, issue #85).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::webhook::{WebhookDeliveryStatus, WebhookEndpointStatus};
use visibooks_store::webhooks::{self as store_wh, DeliveryListFilter, NewWebhookDelivery, WebhookDelivery};

use super::{CommandError, Cx, parse};
use crate::webhook_worker::{self, DEFAULT_DISPATCH_BATCH_LIMIT};

const DEFAULT_DELIVERIES_LIMIT: i64 = 25;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "webhook_delivery.list" => list(cx, parse(input)?).await,
        "webhook_delivery.get" => get(cx, parse(input)?).await,
        "webhook_delivery.redeliver" => redeliver(cx, parse(input)?).await,
        "webhook_delivery.dispatch" => dispatch(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct WebhookDeliveryView {
    pub id: Uuid,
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

impl From<WebhookDelivery> for WebhookDeliveryView {
    fn from(d: WebhookDelivery) -> Self {
        Self {
            id: d.id,
            webhook_endpoint_id: d.webhook_endpoint_id,
            event_log_id: d.event_log_id,
            event_id: d.event_id,
            event_type: d.event_type,
            request_body: d.request_body,
            status: d.status,
            http_status: d.http_status,
            response_body: d.response_body,
            error_message: d.error_message,
            attempt: d.attempt,
            max_attempts: d.max_attempts,
            next_attempt_at: d.next_attempt_at,
            last_attempt_at: d.last_attempt_at,
            delivered_at: d.delivered_at,
            suppressed_at: d.suppressed_at,
            redelivery_of_id: d.redelivery_of_id,
            created_at: d.created_at,
            updated_at: d.updated_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    webhook_endpoint_id: Uuid,
    status: Option<WebhookDeliveryStatus>,
    event_type: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if store_wh::get_endpoint_by_id(&mut cx.tx, input.webhook_endpoint_id)
        .await?
        .is_none()
    {
        return Err(CommandError::NotFound("webhook_endpoint"));
    }

    let limit = input.limit.unwrap_or(DEFAULT_DELIVERIES_LIMIT).clamp(1, 100);
    let offset = input.offset.unwrap_or(0).max(0);
    let event_type = input.event_type.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let page = store_wh::list_deliveries_for_endpoint(
        &mut cx.tx,
        DeliveryListFilter {
            webhook_endpoint_id: input.webhook_endpoint_id,
            status: input.status,
            event_type,
            limit,
            offset,
        },
    )
    .await?;

    let deliveries: Vec<WebhookDeliveryView> = page.deliveries.into_iter().map(WebhookDeliveryView::from).collect();
    Ok(json!({
        "deliveries": deliveries,
        "total": page.total,
        "limit": limit,
        "offset": offset,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let delivery = store_wh::get_delivery_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_delivery"))?;
    Ok(json!({ "delivery": WebhookDeliveryView::from(delivery) }))
}

async fn redeliver(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let original = store_wh::get_delivery_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_delivery"))?;

    if original.status == WebhookDeliveryStatus::Suppressed || original.suppressed_at.is_some() {
        return Err(CommandError::refused(
            "delivery_suppressed",
            "suppressed deliveries cannot be redelivered",
        ));
    }

    let endpoint = store_wh::get_endpoint_by_id(&mut cx.tx, original.webhook_endpoint_id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    if endpoint.status != WebhookEndpointStatus::Active {
        return Err(CommandError::refused(
            "endpoint_not_active",
            format!(
                "endpoint is {}; resume it before redelivering webhooks",
                endpoint.status
            ),
        ));
    }

    let created = store_wh::enqueue_delivery(
        &mut cx.tx,
        cx.company_id,
        NewWebhookDelivery {
            webhook_endpoint_id: original.webhook_endpoint_id,
            event_log_id: original.event_log_id,
            event_id: &original.event_id,
            event_type: &original.event_type,
            request_body: &original.request_body,
            redelivery_of_id: Some(original.id),
        },
        cx.now,
    )
    .await?
    .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("redelivery insert returned no row")))?;

    cx.emit(
        "webhook_delivery.redelivery_queued",
        Some(created.id),
        json!({
            "delivery_id": created.id,
            "redelivery_of_id": original.id,
            "webhook_endpoint_id": created.webhook_endpoint_id,
            "event_id": created.event_id,
            "event_type": created.event_type,
        }),
    )
    .await?;

    Ok(json!({ "delivery": WebhookDeliveryView::from(created) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchInput {
    limit: Option<i64>,
}

async fn dispatch(cx: &mut Cx<'_>, input: DispatchInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_DISPATCH_BATCH_LIMIT).clamp(1, 200);

    if cx.preview {
        // Preview never commits cursor changes or sends HTTP requests.
        let (events_scanned, deliveries_enqueued) =
            webhook_worker::enqueue_company_events_in_tx(&mut cx.tx, cx.company_id, cx.now, limit).await?;
        let due = store_wh::list_due_delivery_ids_for_company(&mut cx.tx, cx.now, limit).await?;
        cx.emit(
            "webhook_delivery.dispatched",
            None,
            json!({
                "events_scanned": events_scanned,
                "deliveries_enqueued": deliveries_enqueued,
                "due_deliveries": due.len(),
            }),
        )
        .await?;
        return Ok(json!({
            "events_scanned": events_scanned,
            "deliveries_enqueued": deliveries_enqueued,
            "due_deliveries": due.len(),
            "deliveries_attempted": 0,
            "succeeded": 0,
            "deduplicated": 0,
            "retried": 0,
            "failed": 0,
            "suppressed": 0,
            "skipped": 0,
        }));
    }

    let report = webhook_worker::dispatch_company_webhooks(
        cx.store,
        cx.credential_cipher,
        cx.webhook_http,
        cx.company_id,
        cx.now,
        limit,
    )
    .await?;

    cx.emit(
        "webhook_delivery.dispatched",
        None,
        json!({
            "events_scanned": report.events_scanned,
            "deliveries_enqueued": report.deliveries_enqueued,
            "deliveries_attempted": report.deliveries_attempted,
            "succeeded": report.succeeded,
            "deduplicated": report.deduplicated,
            "retried": report.retried,
            "failed": report.failed,
            "suppressed": report.suppressed,
            "skipped": report.skipped,
        }),
    )
    .await?;

    // Do NOT jump the cursor past `webhook_delivery.dispatched`: if `limit`
    // capped the scan or another transaction committed an event during HTTP
    // delivery, jumping the cursor to this summary event ID would skip those
    // events permanently. Scanning this unmapped event on the next pass is a
    // cheap no-op.

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}
