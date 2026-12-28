//! Crash-safe email outbox delivery, retry scheduling with backoff,
//! suppression filtering, and background retry worker.
//!
//! Delivery ALWAYS runs outside the originating command's database transaction:
//! 1. Command transaction validates, checks suppressions, consumes daily cap,
//!    and inserts a `pending` row in `email_outbox` with its serialized payload.
//! 2. After the command commits (or when the retry worker picks up a due row),
//!    [`deliver_outbox_row`] atomically claims the row (`pending -> sending`,
//!    `attempts += 1`) and COMMITS that claim BEFORE calling `Mailer::send`.
//!    A crash between provider send and final commit leaves the row in
//!    `'sending'` so it is NEVER sent twice.
//! 3. Outside any DB transaction, `Mailer::send` runs.
//! 4. A short final transaction records the result:
//!    - Success -> `sent` + `provider_message_id`, clears payload, updates
//!      invoice `last_sent_at` and appends `invoice_email_sent`.
//!    - Retryable error (429 / throttling / 5xx / network) with attempts left
//!      -> back to `pending` with `next_attempt_at` exponential backoff.
//!    - Permanent 4xx rejection, exhausted retries, disabled mailer, or
//!      suppressed recipient -> `failed`, clears payload, refunds daily cap.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::mail::{InvoiceSendStatus, retry_backoff_seconds};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{
    Tx, invoices, mail as mail_store, reminders as reminders_store, statement_schedules as store_schedules,
};

use crate::commands::CommandError;
use crate::mailer::OutboundEmail;
use crate::{Actor, AppState};

const RETRY_POLL_INTERVAL: Duration = Duration::from_secs(15);
const RETRY_BATCH_LIMIT: i64 = 50;

/// Result of filtering `to`/`cc`/`bcc` recipients against `email_suppressions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub suppressed: Vec<String>,
}

/// Filters `to`, `cc`, and `bcc` addresses against the installation-wide
/// `email_suppressions` table, returning the remaining unsuppressed recipients
/// and the list of addresses that were suppressed.
pub async fn filter_suppressed_recipients(
    tx: &mut Tx,
    to: &[String],
    cc: &[String],
    bcc: &[String],
) -> anyhow::Result<FilteredRecipients> {
    let mut all = Vec::with_capacity(to.len() + cc.len() + bcc.len());
    all.extend(to.iter().cloned());
    all.extend(cc.iter().cloned());
    all.extend(bcc.iter().cloned());

    let blocked_vec = mail_store::suppressed_addresses(tx, &all).await?;
    if blocked_vec.is_empty() {
        return Ok(FilteredRecipients {
            to: to.to_vec(),
            cc: cc.to_vec(),
            bcc: bcc.to_vec(),
            suppressed: Vec::new(),
        });
    }

    let blocked: HashSet<String> = blocked_vec.into_iter().collect();
    let mut suppressed = Vec::new();
    let mut keep_or_record = |list: &[String]| -> Vec<String> {
        let mut kept = Vec::with_capacity(list.len());
        for addr in list {
            let key = addr.trim().to_ascii_lowercase();
            if blocked.contains(&key) {
                if !suppressed.iter().any(|s: &String| s.eq_ignore_ascii_case(addr)) {
                    suppressed.push(addr.clone());
                }
            } else {
                kept.push(addr.clone());
            }
        }
        kept
    };

    let kept_to = keep_or_record(to);
    let kept_cc = keep_or_record(cc);
    let kept_bcc = keep_or_record(bcc);

    Ok(FilteredRecipients {
        to: kept_to,
        cc: kept_cc,
        bcc: kept_bcc,
        suppressed,
    })
}

/// Outcome of attempting to deliver one `email_outbox` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxDeliveryOutcome {
    Sent {
        outbox_id: Uuid,
        provider_message_id: String,
        emitted_event_id: Option<i64>,
    },
    QueuedRetry {
        outbox_id: Uuid,
        attempts: i32,
        next_attempt_at: DateTime<Utc>,
        error: String,
    },
    Failed {
        outbox_id: Uuid,
        error: String,
        suppressed: bool,
        emitted_event_id: Option<i64>,
    },
    AlreadyHandled,
}

/// Actor metadata attached to events emitted during immediate post-commit
/// delivery (background retries fall back to [`ActorKind::System`]).
#[derive(Debug, Clone)]
pub struct DeliveryActor {
    pub actor_kind: ActorKind,
    pub actor_id: Option<Uuid>,
    pub command: Option<&'static str>,
    pub mutation_decision_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
}

impl DeliveryActor {
    pub fn from_actor(
        actor: &Actor,
        command: &'static str,
        mutation_decision_id: Option<Uuid>,
        run_id: Option<Uuid>,
    ) -> Self {
        let (actor_kind, actor_id) = match actor {
            Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
            Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
            Actor::System => (ActorKind::System, None),
        };
        Self {
            actor_kind,
            actor_id,
            command: Some(command),
            mutation_decision_id,
            run_id,
        }
    }

    pub fn system() -> Self {
        Self {
            actor_kind: ActorKind::System,
            actor_id: None,
            command: None,
            mutation_decision_id: None,
            run_id: None,
        }
    }
}

/// Deferred post-commit email delivery registered inside a command handler.
#[derive(Debug, Clone)]
pub struct PendingOutboxDispatch {
    pub outbox_id: Uuid,
    pub kind: OutboxDispatchKind,
}

#[derive(Debug, Clone)]
pub enum OutboxDispatchKind {
    InvoiceSend,
    InvoiceAutoSend,
    InvoiceReminderManual {
        reminder_id: Uuid,
        was_pending: bool,
    },
    InvoiceReminderProcessDue {
        reminder_id: Uuid,
        invoice_id: Uuid,
    },
    ContactStatementSend,
    ContactStatementBulkItem {
        contact_id: Uuid,
        contact_name: String,
    },
    ContactStatementScheduleItem {
        run_id: Uuid,
        schedule_id: Uuid,
        contact_id: Uuid,
        contact_name: String,
    },
    /// Transactional notification email (period closed/reopened, recon
    /// invalidated, owner/customer online payment notice). Non-fatal: delivery
    /// errors are persisted in `email_outbox` and `notification_deliveries` and
    /// never fail the already-committed command.
    NotificationEmail,
}

/// Summary of one [`process_due_outbox`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxBatchReport {
    pub examined: usize,
    pub sent: usize,
    pub retried: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// Delivers one persisted `email_outbox` row using the crash-safe claim-before-
/// send protocol.
pub async fn deliver_outbox_row(
    state: &AppState,
    company_id: Uuid,
    outbox_id: Uuid,
    now: DateTime<Utc>,
    actor: &DeliveryActor,
) -> anyhow::Result<OutboxDeliveryOutcome> {
    // Step 1: Claim the row and COMMIT before calling the external provider.
    let mut claim_tx = state.store.begin(company_id).await?;
    let Some(claimed) = mail_store::claim_outbox_for_sending(&mut claim_tx, outbox_id, now).await? else {
        claim_tx.rollback().await.ok();
        return Ok(OutboxDeliveryOutcome::AlreadyHandled);
    };
    claim_tx.commit().await?;

    // Step 2: Deserialize the stored OutboundEmail payload.
    let Some(payload_val) = claimed.payload.clone() else {
        return finalize_permanent_failure(
            state,
            company_id,
            &claimed,
            "missing serialized email payload on outbox row",
            false,
            &[],
            now,
            actor,
        )
        .await;
    };
    let mut outbound: OutboundEmail = match serde_json::from_value(payload_val) {
        Ok(email) => email,
        Err(err) => {
            return finalize_permanent_failure(
                state,
                company_id,
                &claimed,
                &format!("corrupt serialized email payload: {err}"),
                false,
                &[],
                now,
                actor,
            )
            .await;
        }
    };

    // Step 2b: Re-check installation-wide suppressions right before sending
    // (protects retries if a bounce/complaint arrived during backoff).
    let mut suppressed_on_send = Vec::new();
    {
        let mut check_tx = state.store.begin_unscoped().await?;
        let filtered = filter_suppressed_recipients(&mut check_tx, &outbound.to, &outbound.cc, &outbound.bcc).await?;
        check_tx.rollback().await.ok();
        if !filtered.suppressed.is_empty() {
            suppressed_on_send = filtered.suppressed.clone();
            outbound.to = filtered.to;
            outbound.cc = filtered.cc;
            outbound.bcc = filtered.bcc;
            if outbound.to.is_empty() {
                let err_msg = format!(
                    "recipient_suppressed: all recipients are suppressed ({})",
                    filtered.suppressed.join(", ")
                );
                return finalize_permanent_failure(
                    state,
                    company_id,
                    &claimed,
                    &err_msg,
                    true,
                    &suppressed_on_send,
                    now,
                    actor,
                )
                .await;
            }
        }
    }

    // Step 3: Call external mail provider OUTSIDE any database transaction.
    match state.mailer.send(&outbound).await {
        Ok(receipt) => {
            let mut tx = state.store.begin(company_id).await?;
            mail_store::mark_outbox_sent(&mut tx, outbox_id, &receipt.message_id, now).await?;
            if let Some(ref notif_ctx) = claimed.notification_context {
                crate::notifications::record_email_outbox_delivery_outcomes(
                    &mut tx,
                    company_id,
                    outbox_id,
                    notif_ctx,
                    visibooks_domain::notification::NotificationDeliveryOutcome::Sent,
                    None,
                    &suppressed_on_send,
                    Some(&receipt.message_id),
                    now,
                )
                .await?;
            }
            let mut emitted_event_id = None;
            if claimed.related_record_type.as_deref() == Some("invoice")
                && let Some(inv_id) = claimed.related_record_id
            {
                let updated = invoices::record_email_sent(&mut tx, inv_id, now).await?;
                let inv_number = updated.as_ref().and_then(|i| i.invoice_number.clone());
                let event_id = events::append(
                    &mut tx,
                    NewEvent {
                        company_id,
                        kind: "invoice_email_sent",
                        entity_id: Some(inv_id),
                        actor_kind: actor.actor_kind,
                        actor_id: actor.actor_id,
                        command: actor.command,
                        mutation_decision_id: actor.mutation_decision_id,
                        run_id: actor.run_id,
                        payload: &json!({
                            "invoice_id": inv_id,
                            "invoice_number": inv_number,
                            "recipients": outbound.to,
                            "outbox_id": outbox_id,
                            "attach_pdf": claimed.attach_pdf,
                            "auto_sent": claimed.auto_send,
                            "provider_message_id": receipt.message_id,
                        }),
                        at: now,
                    },
                )
                .await?;
                emitted_event_id = Some(event_id);
            }
            tx.commit().await?;
            Ok(OutboxDeliveryOutcome::Sent {
                outbox_id,
                provider_message_id: receipt.message_id,
                emitted_event_id,
            })
        }
        Err(err) if err.is_retryable() && claimed.attempts < claimed.max_attempts => {
            let err_msg = err.to_string();
            let backoff_secs = retry_backoff_seconds(claimed.attempts, err.retry_after_secs());
            let next_attempt_at = now + chrono::Duration::seconds(backoff_secs);
            let mut tx = state.store.begin(company_id).await?;
            mail_store::reschedule_outbox_retry(&mut tx, outbox_id, &err_msg, next_attempt_at, now).await?;
            tx.commit().await?;
            Ok(OutboxDeliveryOutcome::QueuedRetry {
                outbox_id,
                attempts: claimed.attempts,
                next_attempt_at,
                error: err_msg,
            })
        }
        Err(err) => {
            let err_msg = err.to_string();
            finalize_permanent_failure(
                state,
                company_id,
                &claimed,
                &err_msg,
                false,
                &suppressed_on_send,
                now,
                actor,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_permanent_failure(
    state: &AppState,
    company_id: Uuid,
    claimed: &mail_store::EmailOutboxRow,
    err_msg: &str,
    suppressed: bool,
    suppressed_emails: &[String],
    now: DateTime<Utc>,
    actor: &DeliveryActor,
) -> anyhow::Result<OutboxDeliveryOutcome> {
    let mut tx = state.store.begin(company_id).await?;
    mail_store::mark_outbox_failed(&mut tx, claimed.id, err_msg, now).await?;
    if let Some(sent_date) = claimed.sent_date {
        mail_store::refund_daily_cap(&mut tx, company_id, sent_date, now).await?;
    }
    if let Some(ref notif_ctx) = claimed.notification_context {
        let outcome = if suppressed {
            visibooks_domain::notification::NotificationDeliveryOutcome::Skipped
        } else {
            visibooks_domain::notification::NotificationDeliveryOutcome::Failed
        };
        let reason = if suppressed { "recipient_suppressed" } else { err_msg };
        crate::notifications::record_email_outbox_delivery_outcomes(
            &mut tx,
            company_id,
            claimed.id,
            notif_ctx,
            outcome,
            Some(reason),
            suppressed_emails,
            None,
            now,
        )
        .await?;
    }
    let mut emitted_event_id = None;
    if claimed.related_record_type.as_deref() == Some("invoice")
        && let Some(inv_id) = claimed.related_record_id
        && (claimed.auto_send || claimed.attempts > 1)
    {
        let updated =
            invoices::record_send_status(&mut tx, inv_id, InvoiceSendStatus::Failed, Some(err_msg), now).await?;
        let inv_number = updated.as_ref().and_then(|i| i.invoice_number.clone());
        let event_id = events::append(
            &mut tx,
            NewEvent {
                company_id,
                kind: "invoice_email_failed",
                entity_id: Some(inv_id),
                actor_kind: actor.actor_kind,
                actor_id: actor.actor_id,
                command: actor.command,
                mutation_decision_id: actor.mutation_decision_id,
                run_id: actor.run_id,
                payload: &json!({
                    "invoice_id": inv_id,
                    "invoice_number": inv_number,
                    "recipients": claimed.recipients,
                    "outbox_id": claimed.id,
                    "error": err_msg,
                    "suppressed": suppressed,
                }),
                at: now,
            },
        )
        .await?;
        emitted_event_id = Some(event_id);
    }
    if claimed.related_record_type.as_deref() == Some("invoice_reminder")
        && let Some(rem_id) = claimed.related_record_id
    {
        let reason = if suppressed {
            "recipient_suppressed"
        } else {
            "delivery_failed"
        };
        let _ = reminders_store::mark_reminder_delivery_failed(&mut tx, rem_id, reason, now).await?;
    }
    tx.commit().await?;
    Ok(OutboxDeliveryOutcome::Failed {
        outbox_id: claimed.id,
        error: err_msg.to_owned(),
        suppressed,
        emitted_event_id,
    })
}

/// Processes up to `limit` due `pending` rows across all companies.
pub async fn process_due_outbox(state: &AppState, now: DateTime<Utc>, limit: i64) -> anyhow::Result<OutboxBatchReport> {
    let mut list_tx = state.store.begin_unscoped().await?;
    let due = mail_store::list_due_outbox_ids(&mut list_tx, now, limit).await?;
    list_tx.rollback().await.ok();

    let actor = DeliveryActor::system();
    let mut report = OutboxBatchReport {
        examined: due.len(),
        ..Default::default()
    };
    for item in due {
        match deliver_outbox_row(state, item.company_id, item.id, now, &actor).await? {
            OutboxDeliveryOutcome::Sent { .. } => report.sent += 1,
            OutboxDeliveryOutcome::QueuedRetry { .. } => report.retried += 1,
            OutboxDeliveryOutcome::Failed { .. } => report.failed += 1,
            OutboxDeliveryOutcome::AlreadyHandled => report.skipped += 1,
        }
    }
    Ok(report)
}

/// Runs all deferred outbox dispatches registered by a command AFTER its
/// database transaction has committed, patching the command response JSON with
/// the delivery outcome.
pub(crate) async fn dispatch_post_commit_outbox(
    state: &AppState,
    company_id: Uuid,
    dispatches: Vec<PendingOutboxDispatch>,
    now: DateTime<Utc>,
    actor: &DeliveryActor,
    value: &mut Value,
    events_list: &mut Vec<i64>,
) -> Result<(), CommandError> {
    let mut bulk_refunded = false;
    let mut schedule_refunded = false;

    for dispatch in dispatches {
        let outcome = deliver_outbox_row(state, company_id, dispatch.outbox_id, now, actor)
            .await
            .map_err(CommandError::Internal)?;

        match dispatch.kind {
            OutboxDispatchKind::InvoiceSend => match outcome {
                OutboxDeliveryOutcome::Sent {
                    provider_message_id,
                    emitted_event_id,
                    ..
                } => {
                    if let Some(eid) = emitted_event_id {
                        events_list.push(eid);
                    }
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(true));
                        obj.insert("provider_message_id".into(), json!(provider_message_id));
                        obj.insert("last_sent_at".into(), json!(now));
                        if let Some(inv_obj) = obj.get_mut("invoice").and_then(Value::as_object_mut) {
                            inv_obj.insert("last_sent_at".into(), json!(now));
                            inv_obj.insert("last_send_status".into(), json!(InvoiceSendStatus::Sent));
                            inv_obj.insert("last_send_error".into(), Value::Null);
                        }
                    }
                }
                OutboxDeliveryOutcome::QueuedRetry {
                    attempts,
                    next_attempt_at,
                    error,
                    ..
                } => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(false));
                        obj.insert("queued".into(), json!(true));
                        obj.insert("status".into(), json!("pending"));
                        obj.insert("attempts".into(), json!(attempts));
                        obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                        obj.insert("error".into(), json!(error));
                    }
                }
                OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                    let code = if suppressed {
                        "recipient_suppressed"
                    } else {
                        "email_delivery_failed"
                    };
                    return Err(CommandError::refused(
                        code,
                        format!("failed to send invoice email: {error}"),
                    ));
                }
                OutboxDeliveryOutcome::AlreadyHandled => {}
            },
            OutboxDispatchKind::InvoiceAutoSend => match outcome {
                OutboxDeliveryOutcome::Sent {
                    outbox_id,
                    provider_message_id,
                    emitted_event_id,
                } => {
                    if let Some(eid) = emitted_event_id {
                        events_list.push(eid);
                    }
                    if let Some(obj) = value.as_object_mut() {
                        if let Some(inv_obj) = obj.get_mut("invoice").and_then(Value::as_object_mut) {
                            inv_obj.insert("last_sent_at".into(), json!(now));
                            inv_obj.insert("last_send_status".into(), json!(InvoiceSendStatus::Sent));
                            inv_obj.insert("last_send_error".into(), Value::Null);
                        }
                        if let Some(auto_obj) = obj.get_mut("auto_send").and_then(Value::as_object_mut) {
                            auto_obj.insert("sent".into(), json!(true));
                            auto_obj.insert("status".into(), json!(InvoiceSendStatus::Sent));
                            auto_obj.insert("outbox_id".into(), json!(outbox_id));
                            auto_obj.insert("provider_message_id".into(), json!(provider_message_id));
                        }
                    }
                }
                OutboxDeliveryOutcome::QueuedRetry {
                    outbox_id,
                    attempts,
                    next_attempt_at,
                    error,
                } => {
                    if let Some(obj) = value.as_object_mut()
                        && let Some(auto_obj) = obj.get_mut("auto_send").and_then(Value::as_object_mut)
                    {
                        auto_obj.insert("sent".into(), json!(false));
                        auto_obj.insert("queued".into(), json!(true));
                        auto_obj.insert("status".into(), json!("pending"));
                        auto_obj.insert("outbox_id".into(), json!(outbox_id));
                        auto_obj.insert("attempts".into(), json!(attempts));
                        auto_obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                        auto_obj.insert("error".into(), json!(error));
                    }
                }
                OutboxDeliveryOutcome::Failed {
                    outbox_id,
                    error,
                    emitted_event_id,
                    ..
                } => {
                    if let Some(eid) = emitted_event_id {
                        events_list.push(eid);
                    }
                    if let Some(obj) = value.as_object_mut() {
                        if let Some(inv_obj) = obj.get_mut("invoice").and_then(Value::as_object_mut) {
                            inv_obj.insert("last_sent_at".into(), Value::Null);
                            inv_obj.insert("last_send_status".into(), json!(InvoiceSendStatus::Failed));
                            inv_obj.insert("last_send_error".into(), json!(error));
                        }
                        if let Some(auto_obj) = obj.get_mut("auto_send").and_then(Value::as_object_mut) {
                            auto_obj.insert("sent".into(), json!(false));
                            auto_obj.insert("status".into(), json!(InvoiceSendStatus::Failed));
                            auto_obj.insert("error".into(), json!(error));
                            auto_obj.insert("outbox_id".into(), json!(outbox_id));
                        }
                    }
                }
                OutboxDeliveryOutcome::AlreadyHandled => {}
            },
            OutboxDispatchKind::InvoiceReminderManual { .. } => match outcome {
                OutboxDeliveryOutcome::Sent {
                    provider_message_id, ..
                } => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(true));
                        obj.insert("provider_message_id".into(), json!(provider_message_id));
                    }
                }
                OutboxDeliveryOutcome::QueuedRetry {
                    attempts,
                    next_attempt_at,
                    error,
                    ..
                } => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(false));
                        obj.insert("queued".into(), json!(true));
                        obj.insert("status".into(), json!("pending"));
                        obj.insert("attempts".into(), json!(attempts));
                        obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                        obj.insert("error".into(), json!(error));
                    }
                }
                OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                    let code = if suppressed {
                        "recipient_suppressed"
                    } else {
                        "email_delivery_failed"
                    };
                    return Err(CommandError::refused(
                        code,
                        format!("failed to send invoice reminder: {error}"),
                    ));
                }
                OutboxDeliveryOutcome::AlreadyHandled => {}
            },
            OutboxDispatchKind::InvoiceReminderProcessDue {
                reminder_id,
                invoice_id,
            } => {
                let target_id = dispatch.outbox_id.to_string();
                match outcome {
                    OutboxDeliveryOutcome::Sent {
                        provider_message_id, ..
                    } => {
                        if let Some(arr) = value.get_mut("sent_reminders").and_then(Value::as_array_mut) {
                            for item in arr.iter_mut() {
                                if item.get("outbox_id").and_then(Value::as_str) == Some(target_id.as_str())
                                    && let Some(obj) = item.as_object_mut()
                                {
                                    obj.insert("provider_message_id".into(), json!(provider_message_id));
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::QueuedRetry {
                        attempts,
                        next_attempt_at,
                        error,
                        ..
                    } => {
                        if let Some(arr) = value.get_mut("sent_reminders").and_then(Value::as_array_mut) {
                            for item in arr.iter_mut() {
                                if item.get("outbox_id").and_then(Value::as_str) == Some(target_id.as_str())
                                    && let Some(obj) = item.as_object_mut()
                                {
                                    obj.insert("queued".into(), json!(true));
                                    obj.insert("status".into(), json!("pending"));
                                    obj.insert("attempts".into(), json!(attempts));
                                    obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                                    obj.insert("error".into(), json!(error));
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                        if let Some(arr) = value.get_mut("sent_reminders").and_then(Value::as_array_mut) {
                            arr.retain(|item| {
                                item.get("outbox_id").and_then(Value::as_str) != Some(target_id.as_str())
                            });
                        }
                        if let Some(arr) = value.get_mut("failed_reminders").and_then(Value::as_array_mut) {
                            arr.push(json!({
                                "reminder_id": reminder_id,
                                "invoice_id": invoice_id,
                                "outbox_id": dispatch.outbox_id,
                                "suppressed": suppressed,
                                "error": error,
                            }));
                        }
                        if let Some(obj) = value.as_object_mut() {
                            let sent_len = obj
                                .get("sent_reminders")
                                .and_then(Value::as_array)
                                .map(Vec::len)
                                .unwrap_or(0);
                            let failed_len = obj
                                .get("failed_reminders")
                                .and_then(Value::as_array)
                                .map(Vec::len)
                                .unwrap_or(0);
                            obj.insert("sent".into(), json!(sent_len));
                            obj.insert("failed".into(), json!(failed_len));
                            if suppressed {
                                let prev_skipped = obj.get("skipped").and_then(Value::as_u64).unwrap_or(0);
                                obj.insert("skipped".into(), json!(prev_skipped + 1));
                            }
                        }
                    }
                    OutboxDeliveryOutcome::AlreadyHandled => {}
                }
            }
            OutboxDispatchKind::ContactStatementSend => match outcome {
                OutboxDeliveryOutcome::Sent {
                    provider_message_id, ..
                } => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(true));
                        obj.insert("provider_message_id".into(), json!(provider_message_id));
                    }
                }
                OutboxDeliveryOutcome::QueuedRetry {
                    attempts,
                    next_attempt_at,
                    error,
                    ..
                } => {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("sent".into(), json!(false));
                        obj.insert("queued".into(), json!(true));
                        obj.insert("status".into(), json!("pending"));
                        obj.insert("attempts".into(), json!(attempts));
                        obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                        obj.insert("error".into(), json!(error));
                    }
                }
                OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                    let code = if suppressed {
                        "recipient_suppressed"
                    } else {
                        "email_delivery_failed"
                    };
                    return Err(CommandError::refused(
                        code,
                        format!("failed to send statement email: {error}"),
                    ));
                }
                OutboxDeliveryOutcome::AlreadyHandled => {}
            },
            OutboxDispatchKind::ContactStatementBulkItem {
                contact_id,
                contact_name,
            } => {
                let target_id = dispatch.outbox_id.to_string();
                match outcome {
                    OutboxDeliveryOutcome::Sent {
                        provider_message_id, ..
                    } => {
                        if let Some(arr) = value.get_mut("sent").and_then(Value::as_array_mut) {
                            for item in arr.iter_mut() {
                                if item.get("outbox_id").and_then(Value::as_str) == Some(target_id.as_str())
                                    && let Some(obj) = item.as_object_mut()
                                {
                                    obj.insert("provider_message_id".into(), json!(provider_message_id));
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::QueuedRetry {
                        attempts,
                        next_attempt_at,
                        error,
                        ..
                    } => {
                        if let Some(arr) = value.get_mut("sent").and_then(Value::as_array_mut) {
                            for item in arr.iter_mut() {
                                if item.get("outbox_id").and_then(Value::as_str) == Some(target_id.as_str())
                                    && let Some(obj) = item.as_object_mut()
                                {
                                    obj.insert("queued".into(), json!(true));
                                    obj.insert("status".into(), json!("pending"));
                                    obj.insert("attempts".into(), json!(attempts));
                                    obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                                    obj.insert("error".into(), json!(error));
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                        bulk_refunded = true;
                        let code = if suppressed {
                            "recipient_suppressed"
                        } else {
                            "email_delivery_failed"
                        };
                        if let Some(arr) = value.get_mut("sent").and_then(Value::as_array_mut) {
                            arr.retain(|item| {
                                item.get("outbox_id").and_then(Value::as_str) != Some(target_id.as_str())
                            });
                        }
                        if let Some(arr) = value.get_mut("skipped").and_then(Value::as_array_mut) {
                            arr.push(json!({
                                "contact_id": contact_id,
                                "contact_name": contact_name,
                                "code": code,
                                "reason": error,
                            }));
                        }
                    }
                    OutboxDeliveryOutcome::AlreadyHandled => {}
                }
            }
            OutboxDispatchKind::ContactStatementScheduleItem {
                run_id,
                schedule_id: _,
                contact_id,
                contact_name,
            } => {
                let target_outbox = dispatch.outbox_id.to_string();
                let target_run = run_id.to_string();
                match outcome {
                    OutboxDeliveryOutcome::Sent {
                        provider_message_id, ..
                    } => {
                        if let Some(runs) = value.get_mut("runs").and_then(Value::as_array_mut) {
                            for run in runs.iter_mut() {
                                if run.get("id").and_then(Value::as_str) == Some(target_run.as_str())
                                    && let Some(arr) = run.get_mut("sent").and_then(Value::as_array_mut)
                                {
                                    for item in arr.iter_mut() {
                                        if item.get("outbox_id").and_then(Value::as_str) == Some(target_outbox.as_str())
                                            && let Some(obj) = item.as_object_mut()
                                        {
                                            obj.insert("provider_message_id".into(), json!(provider_message_id));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::QueuedRetry {
                        attempts,
                        next_attempt_at,
                        error,
                        ..
                    } => {
                        if let Some(runs) = value.get_mut("runs").and_then(Value::as_array_mut) {
                            for run in runs.iter_mut() {
                                if run.get("id").and_then(Value::as_str) == Some(target_run.as_str())
                                    && let Some(arr) = run.get_mut("sent").and_then(Value::as_array_mut)
                                {
                                    for item in arr.iter_mut() {
                                        if item.get("outbox_id").and_then(Value::as_str) == Some(target_outbox.as_str())
                                            && let Some(obj) = item.as_object_mut()
                                        {
                                            obj.insert("queued".into(), json!(true));
                                            obj.insert("status".into(), json!("pending"));
                                            obj.insert("attempts".into(), json!(attempts));
                                            obj.insert("next_attempt_at".into(), json!(next_attempt_at));
                                            obj.insert("error".into(), json!(error));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::Failed { error, suppressed, .. } => {
                        schedule_refunded = true;
                        let code = if suppressed {
                            "recipient_suppressed"
                        } else {
                            "email_delivery_failed"
                        };
                        let skipped_entry = json!({
                            "contact_id": contact_id,
                            "contact_name": contact_name,
                            "code": code,
                            "reason": error,
                        });
                        let mut tx = state.store.begin(company_id).await?;
                        store_schedules::record_post_commit_delivery_failure(&mut tx, run_id, &skipped_entry, now)
                            .await?;
                        tx.commit().await?;

                        if let Some(runs) = value.get_mut("runs").and_then(Value::as_array_mut) {
                            for run in runs.iter_mut() {
                                if run.get("id").and_then(Value::as_str) == Some(target_run.as_str()) {
                                    if let Some(arr) = run.get_mut("sent").and_then(Value::as_array_mut) {
                                        arr.retain(|item| {
                                            item.get("outbox_id").and_then(Value::as_str)
                                                != Some(target_outbox.as_str())
                                        });
                                    }
                                    if let Some(arr) = run.get_mut("skipped").and_then(Value::as_array_mut) {
                                        arr.push(skipped_entry.clone());
                                    }
                                    if let Some(obj) = run.as_object_mut() {
                                        let sent_len =
                                            obj.get("sent").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                                        let skipped_len =
                                            obj.get("skipped").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                                        obj.insert("sent_count".into(), json!(sent_len));
                                        obj.insert("skipped_count".into(), json!(skipped_len));
                                    }
                                }
                            }
                        }
                    }
                    OutboxDeliveryOutcome::AlreadyHandled => {}
                }
            }
            OutboxDispatchKind::NotificationEmail => match outcome {
                OutboxDeliveryOutcome::Sent { .. }
                | OutboxDeliveryOutcome::QueuedRetry { .. }
                | OutboxDeliveryOutcome::AlreadyHandled => {}
                OutboxDeliveryOutcome::Failed { error, .. } => {
                    tracing::warn!(
                        company_id = %company_id,
                        outbox_id = %dispatch.outbox_id,
                        error = %error,
                        "notification email delivery failed"
                    );
                }
            },
        }
    }

    if schedule_refunded && let Some(obj) = value.as_object_mut() {
        let mut total_sent = 0usize;
        let mut total_skipped = 0usize;
        if let Some(runs) = obj.get("runs").and_then(Value::as_array) {
            for run in runs {
                total_sent += run.get("sent_count").and_then(Value::as_u64).unwrap_or(0) as usize;
                total_skipped += run.get("skipped_count").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
        obj.insert("sent_count".into(), json!(total_sent));
        obj.insert("skipped_count".into(), json!(total_skipped));
    }

    if bulk_refunded && let Some(obj) = value.as_object_mut() {
        let sent_len = obj.get("sent").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        let skipped_len = obj.get("skipped").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        obj.insert("sent_count".into(), json!(sent_len));
        obj.insert("skipped_count".into(), json!(skipped_len));
        let mut tx = state.store.begin(company_id).await?;
        let final_count = mail_store::daily_sent_count(&mut tx, company_id, now.date_naive()).await?;
        tx.rollback().await.ok();
        obj.insert("daily_emails_sent".into(), json!(final_count));
    }

    Ok(())
}

/// Background retry worker that periodically delivers due `pending` rows in
/// `email_outbox` after transient (429 / 5xx) backoffs expire.
pub struct OutboxRetryWorker {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl OutboxRetryWorker {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, RETRY_POLL_INTERVAL)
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
                        match process_due_outbox(&state, now, RETRY_BATCH_LIMIT).await {
                            Ok(report) => {
                                if report.sent > 0 || report.retried > 0 || report.failed > 0 {
                                    tracing::info!(
                                        examined = report.examined,
                                        sent = report.sent,
                                        retried = report.retried,
                                        failed = report.failed,
                                        "email outbox retry pass completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "email outbox retry pass failed");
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
