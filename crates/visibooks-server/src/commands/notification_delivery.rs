//! Notification delivery log query (`notification_delivery.list`, admin) and
//! single-company push queue processor (`notification_delivery.process_push_queue`)
//! (issue #111).

use chrono::Duration;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::notification::{
    DEFAULT_DELIVERY_LIST_LIMIT, DEFAULT_DELIVERY_LOOKBACK_DAYS, MAX_DELIVERY_LIST_LIMIT, MAX_DELIVERY_LOOKBACK_DAYS,
    NotificationChannel, NotificationDeliveryOutcome, NotificationType,
};
use visibooks_store::notifications::{self as store_notif, NotificationDeliveryFilter};

use super::{CommandError, Cx, parse};
use crate::push_outbox::{self, DEFAULT_PUSH_BATCH_LIMIT};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "notification_delivery.list" => list(cx, parse(input)?).await,
        "notification_delivery.process_push_queue" => process_push_queue(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    days: Option<i64>,
    notification_type: Option<NotificationType>,
    channel: Option<NotificationChannel>,
    outcome: Option<NotificationDeliveryOutcome>,
    person_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let days = input.days.unwrap_or(DEFAULT_DELIVERY_LOOKBACK_DAYS);
    if !(1..=MAX_DELIVERY_LOOKBACK_DAYS).contains(&days) {
        return Err(CommandError::Invalid(format!(
            "days must be between 1 and {MAX_DELIVERY_LOOKBACK_DAYS}"
        )));
    }
    let limit = input.limit.unwrap_or(DEFAULT_DELIVERY_LIST_LIMIT);
    if !(1..=MAX_DELIVERY_LIST_LIMIT).contains(&limit) {
        return Err(CommandError::Invalid(format!(
            "limit must be between 1 and {MAX_DELIVERY_LIST_LIMIT}"
        )));
    }

    let since = cx.now - Duration::days(days);
    let deliveries = store_notif::list_deliveries(
        &mut cx.tx,
        NotificationDeliveryFilter {
            since,
            notification_type: input.notification_type,
            channel: input.channel,
            outcome: input.outcome,
            person_id: input.person_id,
            limit,
        },
    )
    .await?;

    Ok(json!({
        "deliveries": deliveries,
        "window_days": days,
        "since": since,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessPushQueueInput {
    limit: Option<i64>,
}

async fn process_push_queue(cx: &mut Cx<'_>, input: ProcessPushQueueInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_PUSH_BATCH_LIMIT);
    if !(1..=200).contains(&limit) {
        return Err(CommandError::Invalid("limit must be between 1 and 200".into()));
    }

    if cx.preview {
        let due = store_notif::list_due_push_ids_for_company(&mut cx.tx, cx.now, limit).await?;
        cx.emit(
            "notification_delivery.push_queue_processed",
            None,
            json!({
                "examined": due.len(),
                "sent": 0,
                "retried": 0,
                "skipped": 0,
                "failed": 0,
                "already_handled": 0,
            }),
        )
        .await?;
        return Ok(json!({
            "examined": due.len(),
            "sent": 0,
            "retried": 0,
            "skipped": 0,
            "failed": 0,
            "already_handled": 0,
        }));
    }

    let report =
        push_outbox::process_due_push_for_company(cx.store, cx.expo_push, cx.company_id, cx.now, limit).await?;

    cx.emit(
        "notification_delivery.push_queue_processed",
        None,
        json!({
            "examined": report.examined,
            "sent": report.sent,
            "retried": report.retried,
            "skipped": report.skipped,
            "failed": report.failed,
            "already_handled": report.already_handled,
        }),
    )
    .await?;

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}
