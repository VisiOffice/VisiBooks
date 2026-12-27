//! Crash-safe mobile push queue, retry scheduling with backoff, stale-token
//! cleanup, delivery logging, and background retry worker (issue #111).
//!
//! Copies the claim-before-send protocol from [`crate::outbox`]:
//! 1. Inside the originating command's transaction, a `pending` row is inserted
//!    into `push_outbox`. Rolled-back commands and previews never enqueue.
//! 2. After commit (or when [`PushOutboxWorker`] picks up a due retry),
//!    [`deliver_push_row`] atomically claims `pending -> sending` (`attempts += 1`)
//!    and COMMITS that claim BEFORE calling [`ExpoPush::deliver`]. A crash
//!    between send and final commit leaves the row in `'sending'`; after
//!    `PUSH_SENDING_LEASE_SECS` it is claimed again (at-least-once), and a
//!    reclaim past `max_attempts` is failed instead of sent.
//! 3. Outside any DB transaction, [`ExpoPush::deliver`] runs.
//! 4. A short final transaction clears any `DeviceNotRegistered` tokens from
//!    `device_push_tokens`, transitions `push_outbox` (`sent`, `pending` with
//!    exponential backoff, or `failed`), and logs the final outcome in
//!    `notification_deliveries`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::mail::retry_backoff_seconds;
use visibooks_domain::notification::{
    ExpoPushMessage, NotificationChannel, NotificationDeliveryOutcome, extract_push_failures, unregistered_tokens,
};
use visibooks_store::Store;
use visibooks_store::notifications::{self as store_notif, NewNotificationDelivery};

use crate::AppState;
use crate::expo_push::ExpoPush;

const PUSH_RETRY_POLL_INTERVAL: Duration = Duration::from_secs(15);
pub const DEFAULT_PUSH_BATCH_LIMIT: i64 = 50;

/// Outcome of attempting to deliver one `push_outbox` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushDeliveryOutcome {
    Sent {
        push_id: Uuid,
        device_count: usize,
        cleared_tokens: usize,
    },
    QueuedRetry {
        push_id: Uuid,
        attempts: i32,
        next_attempt_at: DateTime<Utc>,
        error: String,
    },
    Skipped {
        push_id: Uuid,
        reason: String,
    },
    Failed {
        push_id: Uuid,
        error: String,
        cleared_tokens: usize,
    },
    AlreadyHandled,
}

/// Summary of one push queue pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PushBatchReport {
    pub examined: usize,
    pub sent: usize,
    pub retried: usize,
    pub skipped: usize,
    pub failed: usize,
    pub already_handled: usize,
}

/// Delivers one persisted `push_outbox` row using the crash-safe claim-before-
/// send protocol.
pub async fn deliver_push_row(
    store: &Store,
    expo_push: &Arc<dyn ExpoPush>,
    company_id: Uuid,
    push_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<PushDeliveryOutcome> {
    // Step 1: Claim the row and COMMIT before calling the external provider.
    let mut claim_tx = store.begin(company_id).await?;
    let Some(claimed) = store_notif::claim_push_for_sending(&mut claim_tx, push_id, now).await? else {
        claim_tx.rollback().await.ok();
        return Ok(PushDeliveryOutcome::AlreadyHandled);
    };
    if claimed.attempts > claimed.max_attempts {
        // Reclaimed after an expired lease with no attempts left: fail it
        // instead of sending again.
        let reason = "attempts_exhausted_after_interrupted_send";
        store_notif::mark_push_failed(&mut claim_tx, push_id, reason, now).await?;
        store_notif::record_delivery(
            &mut claim_tx,
            company_id,
            NewNotificationDelivery {
                person_id: claimed.person_id,
                notification_type: claimed.notification_type,
                channel: NotificationChannel::Push,
                outcome: NotificationDeliveryOutcome::Failed,
                reason: Some(reason),
                metadata: &claimed.metadata,
                outbox_id: None,
                push_queue_id: Some(push_id),
            },
            now,
        )
        .await?;
        claim_tx.commit().await?;
        return Ok(PushDeliveryOutcome::Failed {
            push_id,
            error: reason.to_owned(),
            cleared_tokens: 0,
        });
    }
    let token_rows = store_notif::list_push_tokens_for_person(&mut claim_tx, claimed.person_id).await?;
    claim_tx.commit().await?;

    let tokens: Vec<String> = token_rows.into_iter().map(|r| r.token).collect();
    if tokens.is_empty() {
        let mut tx = store.begin(company_id).await?;
        store_notif::mark_push_failed(&mut tx, push_id, "no_registered_device", now).await?;
        store_notif::record_delivery(
            &mut tx,
            company_id,
            NewNotificationDelivery {
                person_id: claimed.person_id,
                notification_type: claimed.notification_type,
                channel: NotificationChannel::Push,
                outcome: NotificationDeliveryOutcome::Skipped,
                reason: Some("no_registered_device"),
                metadata: &claimed.metadata,
                outbox_id: None,
                push_queue_id: Some(push_id),
            },
            now,
        )
        .await?;
        tx.commit().await?;
        return Ok(PushDeliveryOutcome::Skipped {
            push_id,
            reason: "no_registered_device".to_owned(),
        });
    }

    let messages: Vec<ExpoPushMessage> = tokens
        .iter()
        .map(|token| ExpoPushMessage {
            to: token.clone(),
            title: claimed.title.clone(),
            body: claimed.body.clone(),
            sound: "default".to_owned(),
            channel_id: "payments".to_owned(),
            data: claimed.data.clone(),
        })
        .collect();

    // Step 2: Call Expo Push API OUTSIDE any database transaction.
    match expo_push.deliver(&messages).await {
        Ok(tickets) => {
            let failures = extract_push_failures(&tokens, &tickets);
            let stale = unregistered_tokens(&failures);

            let mut tx = store.begin(company_id).await?;
            let cleared = store_notif::delete_unregistered_tokens(&mut tx, &stale).await? as usize;

            if failures.len() == tokens.len() {
                let mut uniq_errors = Vec::new();
                for f in &failures {
                    if !uniq_errors.contains(&f.error) {
                        uniq_errors.push(f.error.clone());
                    }
                }
                let reason = uniq_errors.join(", ");
                store_notif::mark_push_failed(&mut tx, push_id, &reason, now).await?;
                store_notif::record_delivery(
                    &mut tx,
                    company_id,
                    NewNotificationDelivery {
                        person_id: claimed.person_id,
                        notification_type: claimed.notification_type,
                        channel: NotificationChannel::Push,
                        outcome: NotificationDeliveryOutcome::Failed,
                        reason: Some(&reason),
                        metadata: &claimed.metadata,
                        outbox_id: None,
                        push_queue_id: Some(push_id),
                    },
                    now,
                )
                .await?;
                tx.commit().await?;
                Ok(PushDeliveryOutcome::Failed {
                    push_id,
                    error: reason,
                    cleared_tokens: cleared,
                })
            } else {
                store_notif::mark_push_sent(&mut tx, push_id, now).await?;
                let mut meta = claimed.metadata.clone();
                if let Value::Object(ref mut map) = meta {
                    map.insert("device_count".into(), json!(tokens.len()));
                    if !failures.is_empty() {
                        map.insert("failed_device_count".into(), json!(failures.len()));
                    }
                }
                store_notif::record_delivery(
                    &mut tx,
                    company_id,
                    NewNotificationDelivery {
                        person_id: claimed.person_id,
                        notification_type: claimed.notification_type,
                        channel: NotificationChannel::Push,
                        outcome: NotificationDeliveryOutcome::Sent,
                        reason: None,
                        metadata: &meta,
                        outbox_id: None,
                        push_queue_id: Some(push_id),
                    },
                    now,
                )
                .await?;
                tx.commit().await?;
                Ok(PushDeliveryOutcome::Sent {
                    push_id,
                    device_count: tokens.len(),
                    cleared_tokens: cleared,
                })
            }
        }
        Err(err) if err.is_retryable() && claimed.attempts < claimed.max_attempts => {
            let err_msg = err.to_string();
            let backoff_secs = retry_backoff_seconds(claimed.attempts, err.retry_after_secs());
            let next_attempt_at = now + chrono::Duration::seconds(backoff_secs);
            let mut tx = store.begin(company_id).await?;
            store_notif::reschedule_push_retry(&mut tx, push_id, &err_msg, next_attempt_at, now).await?;
            tx.commit().await?;
            Ok(PushDeliveryOutcome::QueuedRetry {
                push_id,
                attempts: claimed.attempts,
                next_attempt_at,
                error: err_msg,
            })
        }
        Err(err) => {
            let err_msg = err.to_string();
            let mut tx = store.begin(company_id).await?;
            store_notif::mark_push_failed(&mut tx, push_id, &err_msg, now).await?;
            store_notif::record_delivery(
                &mut tx,
                company_id,
                NewNotificationDelivery {
                    person_id: claimed.person_id,
                    notification_type: claimed.notification_type,
                    channel: NotificationChannel::Push,
                    outcome: NotificationDeliveryOutcome::Failed,
                    reason: Some(&err_msg),
                    metadata: &claimed.metadata,
                    outbox_id: None,
                    push_queue_id: Some(push_id),
                },
                now,
            )
            .await?;
            tx.commit().await?;
            Ok(PushDeliveryOutcome::Failed {
                push_id,
                error: err_msg,
                cleared_tokens: 0,
            })
        }
    }
}

/// Processes all due `pending` push outbox rows for a single company.
pub async fn process_due_push_for_company(
    store: &Store,
    expo_push: &Arc<dyn ExpoPush>,
    company_id: Uuid,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<PushBatchReport> {
    let mut tx = store.begin(company_id).await?;
    let due_ids = store_notif::list_due_push_ids_for_company(&mut tx, now, limit).await?;
    tx.rollback().await.ok();

    let mut report = PushBatchReport {
        examined: due_ids.len(),
        ..Default::default()
    };
    for push_id in due_ids {
        match deliver_push_row(store, expo_push, company_id, push_id, now).await? {
            PushDeliveryOutcome::Sent { .. } => report.sent += 1,
            PushDeliveryOutcome::QueuedRetry { .. } => report.retried += 1,
            PushDeliveryOutcome::Skipped { .. } => report.skipped += 1,
            PushDeliveryOutcome::Failed { .. } => report.failed += 1,
            PushDeliveryOutcome::AlreadyHandled => report.already_handled += 1,
        }
    }
    Ok(report)
}

/// Processes up to `limit` due `pending` rows in `push_outbox` across all
/// companies (called by [`PushOutboxWorker`] and tests).
pub async fn process_due_push_outbox(
    state: &AppState,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<PushBatchReport> {
    let mut tx = state.store.begin_unscoped().await?;
    let due = store_notif::list_due_push_ids(&mut tx, now, limit).await?;
    tx.rollback().await.ok();

    let mut report = PushBatchReport {
        examined: due.len(),
        ..Default::default()
    };
    for item in due {
        match deliver_push_row(&state.store, &state.expo_push, item.company_id, item.id, now).await {
            Ok(PushDeliveryOutcome::Sent { .. }) => report.sent += 1,
            Ok(PushDeliveryOutcome::QueuedRetry { .. }) => report.retried += 1,
            Ok(PushDeliveryOutcome::Skipped { .. }) => report.skipped += 1,
            Ok(PushDeliveryOutcome::Failed { .. }) => report.failed += 1,
            Ok(PushDeliveryOutcome::AlreadyHandled) => report.already_handled += 1,
            Err(err) => {
                report.failed += 1;
                tracing::warn!(
                    company_id = %item.company_id,
                    push_id = %item.id,
                    error = ?err,
                    "push outbox delivery errored"
                );
            }
        }
    }
    Ok(report)
}

/// Dispatches all deferred push queue IDs registered inside a command AFTER
/// the command's database transaction commits. Delivery errors are logged and
/// persisted to `push_outbox` / `notification_deliveries` and NEVER fail the
/// already-committed command.
pub(crate) async fn dispatch_post_commit_push(
    state: &AppState,
    company_id: Uuid,
    push_ids: Vec<Uuid>,
    now: DateTime<Utc>,
) {
    for push_id in push_ids {
        if let Err(err) = deliver_push_row(&state.store, &state.expo_push, company_id, push_id, now).await {
            tracing::warn!(
                company_id = %company_id,
                push_id = %push_id,
                error = ?err,
                "post-commit mobile push delivery failed"
            );
        }
    }
}

/// Background retry worker that periodically delivers due `pending` rows in
/// `push_outbox` after transient (429 / 5xx) backoffs expire.
pub struct PushOutboxWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl PushOutboxWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, PUSH_RETRY_POLL_INTERVAL)
    }

    pub fn start_with_interval(state: AppState, interval: Duration) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        let now = (state.clock)();
                        match process_due_push_outbox(&state, now, DEFAULT_PUSH_BATCH_LIMIT).await {
                            Ok(report) => {
                                if report.sent > 0 || report.retried > 0 || report.failed > 0 || report.skipped > 0 {
                                    tracing::info!(
                                        examined = report.examined,
                                        sent = report.sent,
                                        retried = report.retried,
                                        skipped = report.skipped,
                                        failed = report.failed,
                                        "push outbox retry pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "push outbox retry pass failed");
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop_tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub async fn close(self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}
