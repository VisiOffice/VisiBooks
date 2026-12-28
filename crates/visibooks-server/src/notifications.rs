//! Notification recipient resolution, transactional email/push enqueueing, and
//! delivery-log recording (issue #111).
//!
//! Every notification sender in VisiBooks calls ONE recipient resolver:
//! [`recipients`], which applies:
//! 1. Fixed domain catalogue `(notification_type, channel)` support check.
//! 2. Company membership + required [`Permission`] (`Admin` for email notices
//!    and digests; `Control` for mobile invoice push alerts).
//! 3. Master `email_enabled` switch (for `email` channel).
//! 4. Per-`(company, person, notification_type, channel)` preference override
//!    or domain catalogue default.
//! 5. Email validation and installation-wide `email_suppressions` check (for
//!    `email` channel).
//!
//! Weekly health digest (`digest.send_weekly_health` / `WeeklyHealthDigestWorker`)
//! calls [`recipients`] with `NotificationType::WeeklyHealth` and
//! `NotificationChannel::Email`.

use std::collections::{BTreeMap, HashSet};

use chrono::DateTime;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::mail::{self, OutboxStatus};
use visibooks_domain::notification::{
    NotificationChannel, NotificationDeliveryOutcome, NotificationType, PeriodNotificationEmailInput,
    PushNotificationContent, ReconInvalidatedEmailInput, RenderedNotificationEmail, build_invoice_overdue_push,
    build_invoice_paid_push, build_period_closed_email, build_period_reopened_email,
    build_reconciliation_invalidated_email,
};
use visibooks_domain::payment::PaymentMethod;
use visibooks_domain::permissions::{Role, role_allows};
use visibooks_domain::public_invoice::{
    OwnerPaymentNoticeStatus, OwnerPaymentNotificationInput, build_owner_payment_notification_email,
};
use visibooks_store::Tx;
use visibooks_store::access;
use visibooks_store::mail::{self as mail_store, CapAttempt, NewOutboxEntry, QueuedOutboxEntry};
use visibooks_store::notifications::{self as store_notif, NewNotificationDelivery, QueuedPushEntry};

use crate::Actor;
use crate::commands::{CommandError, Cx};
use crate::mailer::OutboundEmail;
use crate::outbox::{OutboxDispatchKind, PendingOutboxDispatch};

/// One eligible notification recipient resolved by [`recipients`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationRecipient {
    pub person_id: Uuid,
    pub email: String,
    pub name: String,
    pub role: Role,
}

/// One role-eligible member skipped by [`recipients`] along with the stable
/// skip reason recorded in `notification_deliveries`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRecipient {
    pub person_id: Uuid,
    pub email: String,
    pub reason: &'static str,
}

/// Output of the single canonical [`recipients`] resolver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedRecipients {
    pub eligible: Vec<NotificationRecipient>,
    pub skipped: Vec<SkippedRecipient>,
}

/// THE ONE recipient resolver called by every notification sender.
///
/// Resolves all company members holding `notification_type.required_permission()`
/// into `eligible` (should receive the notification) and `skipped` (opted out,
/// master email switch off, invalid email, or suppressed address), in
/// deterministic grant order.
pub async fn recipients(
    tx: &mut Tx,
    company_id: Uuid,
    notification_type: NotificationType,
    channel: NotificationChannel,
) -> anyhow::Result<ResolvedRecipients> {
    let Some(default_enabled) = notification_type.default_enabled(channel) else {
        return Ok(ResolvedRecipients::default());
    };

    let required_perm = notification_type.required_permission();
    let grants = access::list_grants(tx, company_id).await?;
    let candidates: Vec<_> = grants
        .into_iter()
        .filter(|g| role_allows(g.role, required_perm))
        .collect();
    if candidates.is_empty() {
        return Ok(ResolvedRecipients::default());
    }

    let settings_map = store_notif::list_settings_for_company(tx).await?;
    let prefs_map = store_notif::list_preferences_for_type_channel(tx, notification_type, channel).await?;

    let suppressed: HashSet<String> = if channel == NotificationChannel::Email {
        let all_emails: Vec<String> = candidates.iter().map(|g| g.email.clone()).collect();
        mail_store::suppressed_addresses(tx, &all_emails)
            .await?
            .into_iter()
            .collect()
    } else {
        HashSet::new()
    };

    let mut result = ResolvedRecipients::default();
    for g in candidates {
        if channel == NotificationChannel::Email {
            let master_on = settings_map.get(&g.person_id).map(|s| s.email_enabled).unwrap_or(true);
            if !master_on {
                result.skipped.push(SkippedRecipient {
                    person_id: g.person_id,
                    email: g.email,
                    reason: "email_notifications_off",
                });
                continue;
            }
        }

        let enabled = prefs_map.get(&g.person_id).copied().unwrap_or(default_enabled);
        if !enabled {
            result.skipped.push(SkippedRecipient {
                person_id: g.person_id,
                email: g.email,
                reason: "preference_off",
            });
            continue;
        }

        if channel == NotificationChannel::Email {
            let valid_email = match mail::validate_email_address(&g.email) {
                Ok(addr) => addr,
                Err(_) => {
                    result.skipped.push(SkippedRecipient {
                        person_id: g.person_id,
                        email: g.email,
                        reason: "invalid_email",
                    });
                    continue;
                }
            };
            if suppressed.contains(&valid_email.to_ascii_lowercase()) {
                result.skipped.push(SkippedRecipient {
                    person_id: g.person_id,
                    email: valid_email,
                    reason: "recipient_suppressed",
                });
                continue;
            }
            result.eligible.push(NotificationRecipient {
                person_id: g.person_id,
                email: valid_email,
                name: g.name,
                role: g.role,
            });
        } else {
            result.eligible.push(NotificationRecipient {
                person_id: g.person_id,
                email: g.email,
                name: g.name,
                role: g.role,
            });
        }
    }

    Ok(result)
}

// ── Email outbox notification context & delivery logging ─────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NotificationEmailRecipientRef {
    pub person_id: Uuid,
    pub email: String,
}

/// Structured context stored on `email_outbox.notification_context` so
/// post-commit delivery and background retries record final
/// `notification_deliveries` rows atomically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NotificationEmailContext {
    pub notification_type: NotificationType,
    pub recipients: Vec<NotificationEmailRecipientRef>,
    #[serde(default)]
    pub metadata: Value,
}

/// Records final `notification_deliveries` rows for a delivered or failed
/// `email_outbox` row carrying `notification_context`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_email_outbox_delivery_outcomes(
    tx: &mut Tx,
    company_id: Uuid,
    outbox_id: Uuid,
    context_val: &Value,
    outcome: NotificationDeliveryOutcome,
    reason: Option<&str>,
    suppressed_emails: &[String],
    provider_message_id: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let ctx: NotificationEmailContext = match serde_json::from_value(context_val.clone()) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(outbox_id = %outbox_id, error = %err, "ignoring invalid email_outbox.notification_context");
            return Ok(());
        }
    };

    let suppressed_set: HashSet<String> = suppressed_emails
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();

    for rec in &ctx.recipients {
        let is_suppressed = suppressed_set.contains(&rec.email.trim().to_ascii_lowercase());
        let (final_outcome, final_reason) = if is_suppressed {
            (NotificationDeliveryOutcome::Skipped, Some("recipient_suppressed"))
        } else {
            (outcome, reason)
        };
        let mut meta = ctx.metadata.clone();
        if let Value::Object(ref mut map) = meta
            && let Some(msg_id) = provider_message_id
            && final_outcome == NotificationDeliveryOutcome::Sent
        {
            map.insert("provider_message_id".into(), json!(msg_id));
        }
        store_notif::record_delivery(
            tx,
            company_id,
            NewNotificationDelivery {
                person_id: rec.person_id,
                notification_type: ctx.notification_type,
                channel: NotificationChannel::Email,
                outcome: final_outcome,
                reason: final_reason,
                metadata: &meta,
                outbox_id: Some(outbox_id),
                push_queue_id: None,
            },
            now,
        )
        .await?;
    }
    Ok(())
}

// ── Shared transactional enqueue helpers ─────────────────────────────────────

async fn resolve_actor_label(tx: &mut Tx, actor: &Actor) -> anyhow::Result<String> {
    match *actor {
        Actor::Person { person_id } => {
            let p = access::get_person(tx, person_id).await?;
            Ok(p.map(|person| {
                let name = person.name.trim();
                if name.is_empty() { person.email } else { name.to_owned() }
            })
            .unwrap_or_else(|| "User".to_owned()))
        }
        Actor::Agent { .. } => Ok("Agent".to_owned()),
        Actor::System => Ok("System".to_owned()),
    }
}

async fn log_skipped_recipients(
    tx: &mut Tx,
    company_id: Uuid,
    notification_type: NotificationType,
    channel: NotificationChannel,
    skipped: &[SkippedRecipient],
    metadata: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    for skip in skipped {
        store_notif::record_delivery(
            tx,
            company_id,
            NewNotificationDelivery {
                person_id: skip.person_id,
                notification_type,
                channel,
                outcome: NotificationDeliveryOutcome::Skipped,
                reason: Some(skip.reason),
                metadata,
                outbox_id: None,
                push_queue_id: None,
            },
            now,
        )
        .await?;
    }
    Ok(())
}

fn into_outbound_email(rendered: RenderedNotificationEmail) -> OutboundEmail {
    OutboundEmail {
        kind: rendered.kind,
        from: rendered.from,
        to: rendered.to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: None,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: Some(rendered.html_body),
        headers: BTreeMap::new(),
        attachments: Vec::new(),
    }
}

/// Enqueues a single notification email into `email_outbox` inside `cx.tx`,
/// respecting the shared daily email cap, and schedules post-commit delivery.
#[allow(clippy::too_many_arguments)]
async fn enqueue_single_notification_email_in_tx(
    cx: &mut Cx<'_>,
    notification_type: NotificationType,
    recipient_refs: Vec<NotificationEmailRecipientRef>,
    outbound: OutboundEmail,
    related_record_type: &str,
    related_record_id: Uuid,
    metadata: &Value,
) -> Result<(), CommandError> {
    let sent_date = cx.now.date_naive();
    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());
    let cap_attempt = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
    if matches!(cap_attempt, CapAttempt::Exceeded { .. }) {
        let outbox_row = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some(related_record_type),
                related_record_id: Some(related_record_id),
                status: OutboxStatus::SkippedDailyCap,
                error: Some("daily email limit reached"),
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        for rec in &recipient_refs {
            store_notif::record_delivery(
                &mut cx.tx,
                cx.company_id,
                NewNotificationDelivery {
                    person_id: rec.person_id,
                    notification_type,
                    channel: NotificationChannel::Email,
                    outcome: NotificationDeliveryOutcome::Skipped,
                    reason: Some("rate_limited"),
                    metadata,
                    outbox_id: Some(outbox_row.id),
                    push_queue_id: None,
                },
                cx.now,
            )
            .await?;
        }
        return Ok(());
    }

    let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
    let notif_ctx = serde_json::to_value(NotificationEmailContext {
        notification_type,
        recipients: recipient_refs,
        metadata: metadata.clone(),
    })
    .map_err(|e| CommandError::Internal(e.into()))?;

    let row = mail_store::enqueue_notification_outbox(
        &mut cx.tx,
        cx.company_id,
        QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some(related_record_type),
            related_record_id: Some(related_record_id),
            payload: &payload,
            sent_date: Some(sent_date),
            auto_send: true,
            attach_pdf: false,
            max_attempts: None,
        },
        &notif_ctx,
        cx.now,
    )
    .await?;

    cx.defer_outbox_delivery_after_commit(PendingOutboxDispatch {
        outbox_id: row.id,
        kind: OutboxDispatchKind::NotificationEmail,
    });
    Ok(())
}

/// Enqueues `period_closed` notification emails inside `period.close`'s tx.
pub(crate) async fn enqueue_period_closed_in_tx(
    cx: &mut Cx<'_>,
    period_id: Uuid,
    period_name: &str,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> Result<(), CommandError> {
    let resolved = recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::PeriodClosed,
        NotificationChannel::Email,
    )
    .await?;
    let metadata = json!({
        "period_id": period_id,
        "period_name": period_name,
        "start_date": start_date,
        "end_date": end_date,
    });
    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::PeriodClosed,
        NotificationChannel::Email,
        &resolved.skipped,
        &metadata,
        cx.now,
    )
    .await?;
    if resolved.eligible.is_empty() {
        return Ok(());
    }

    let actor_name = resolve_actor_label(&mut cx.tx, cx.actor).await?;
    let cfg = cx.mailer.config();
    let from_email = cfg.from_email.clone();
    let app_origin = cfg.app_origin.clone();

    for rec in resolved.eligible {
        let rendered = build_period_closed_email(&PeriodNotificationEmailInput {
            from_email: &from_email,
            app_origin: &app_origin,
            recipient_email: &rec.email,
            recipient_name: &rec.name,
            period_name,
            start_date,
            end_date,
            actor_name: &actor_name,
        });
        let outbound = into_outbound_email(rendered);
        enqueue_single_notification_email_in_tx(
            cx,
            NotificationType::PeriodClosed,
            vec![NotificationEmailRecipientRef {
                person_id: rec.person_id,
                email: rec.email,
            }],
            outbound,
            "period",
            period_id,
            &metadata,
        )
        .await?;
    }
    Ok(())
}

/// Enqueues `period_reopened` notification emails inside `period.reopen` /
/// `reconciliation.void`'s tx.
pub(crate) async fn enqueue_period_reopened_in_tx(
    cx: &mut Cx<'_>,
    period_id: Uuid,
    period_name: &str,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> Result<(), CommandError> {
    let resolved = recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::PeriodReopened,
        NotificationChannel::Email,
    )
    .await?;
    let metadata = json!({
        "period_id": period_id,
        "period_name": period_name,
        "start_date": start_date,
        "end_date": end_date,
    });
    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::PeriodReopened,
        NotificationChannel::Email,
        &resolved.skipped,
        &metadata,
        cx.now,
    )
    .await?;
    if resolved.eligible.is_empty() {
        return Ok(());
    }

    let actor_name = resolve_actor_label(&mut cx.tx, cx.actor).await?;
    let cfg = cx.mailer.config();
    let from_email = cfg.from_email.clone();
    let app_origin = cfg.app_origin.clone();

    for rec in resolved.eligible {
        let rendered = build_period_reopened_email(&PeriodNotificationEmailInput {
            from_email: &from_email,
            app_origin: &app_origin,
            recipient_email: &rec.email,
            recipient_name: &rec.name,
            period_name,
            start_date,
            end_date,
            actor_name: &actor_name,
        });
        let outbound = into_outbound_email(rendered);
        enqueue_single_notification_email_in_tx(
            cx,
            NotificationType::PeriodReopened,
            vec![NotificationEmailRecipientRef {
                person_id: rec.person_id,
                email: rec.email,
            }],
            outbound,
            "period",
            period_id,
            &metadata,
        )
        .await?;
    }
    Ok(())
}

/// Enqueues `recon_invalidated` notification emails inside the invalidation tx.
pub(crate) async fn enqueue_recon_invalidated_in_tx(
    cx: &mut Cx<'_>,
    reconciliation_id: Uuid,
    account_id: Uuid,
    account_name: &str,
    period_id: Uuid,
    period_name: &str,
    stale_reason: &str,
) -> Result<(), CommandError> {
    let resolved = recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::ReconInvalidated,
        NotificationChannel::Email,
    )
    .await?;
    let metadata = json!({
        "reconciliation_id": reconciliation_id,
        "account_id": account_id,
        "account_name": account_name,
        "period_id": period_id,
        "period_name": period_name,
        "stale_reason": stale_reason,
    });
    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::ReconInvalidated,
        NotificationChannel::Email,
        &resolved.skipped,
        &metadata,
        cx.now,
    )
    .await?;
    if resolved.eligible.is_empty() {
        return Ok(());
    }

    let cfg = cx.mailer.config();
    let from_email = cfg.from_email.clone();
    let app_origin = cfg.app_origin.clone();

    for rec in resolved.eligible {
        let rendered = build_reconciliation_invalidated_email(&ReconInvalidatedEmailInput {
            from_email: &from_email,
            app_origin: &app_origin,
            recipient_email: &rec.email,
            recipient_name: &rec.name,
            account_name,
            period_name,
            stale_reason,
        });
        let outbound = into_outbound_email(rendered);
        enqueue_single_notification_email_in_tx(
            cx,
            NotificationType::ReconInvalidated,
            vec![NotificationEmailRecipientRef {
                person_id: rec.person_id,
                email: rec.email,
            }],
            outbound,
            "reconciliation",
            reconciliation_id,
            &metadata,
        )
        .await?;
    }
    Ok(())
}

/// Enqueues an owner/admin online payment notification (`payment_initiated` or
/// `payment_failed`) inside the Stripe Connect webhook transaction, honoring
/// preferences, master email switch, suppression list, and daily email cap.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue_owner_payment_notification_in_tx(
    cx: &mut Cx<'_>,
    notification_type: NotificationType,
    payment_id: Uuid,
    invoice_id: Option<Uuid>,
    invoice_number: &str,
    contact_name: &str,
    amount_cents: Cents,
    overpayment_cents: Cents,
    currency: &str,
    method: PaymentMethod,
    status: OwnerPaymentNoticeStatus,
) -> Result<(), CommandError> {
    let resolved = recipients(&mut cx.tx, cx.company_id, notification_type, NotificationChannel::Email).await?;
    let metadata = json!({
        "payment_id": payment_id,
        "invoice_id": invoice_id,
        "invoice_number": invoice_number,
        "amount_cents": amount_cents,
        "currency": currency,
        "status": status.title().to_ascii_lowercase(),
    });
    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        notification_type,
        NotificationChannel::Email,
        &resolved.skipped,
        &metadata,
        cx.now,
    )
    .await?;
    if resolved.eligible.is_empty() {
        return Ok(());
    }

    let from_email = cx.mailer.config().from_email.clone();
    let to_emails: Vec<String> = resolved.eligible.iter().map(|r| r.email.clone()).collect();
    let recipient_refs: Vec<NotificationEmailRecipientRef> = resolved
        .eligible
        .into_iter()
        .map(|r| NotificationEmailRecipientRef {
            person_id: r.person_id,
            email: r.email,
        })
        .collect();

    let rendered = build_owner_payment_notification_email(
        &OwnerPaymentNotificationInput {
            from_email: &from_email,
            invoice_number,
            contact_name,
            amount_cents,
            overpayment_cents,
            currency,
            method,
            status,
        },
        to_emails,
    );
    let outbound = OutboundEmail {
        kind: rendered.kind,
        from: rendered.from,
        to: rendered.to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: None,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: Some(rendered.html_body),
        headers: BTreeMap::new(),
        attachments: Vec::new(),
    };

    enqueue_single_notification_email_in_tx(
        cx,
        notification_type,
        recipient_refs,
        outbound,
        "payment",
        payment_id,
        &metadata,
    )
    .await
}

/// Enqueues a non-preference-gated email (e.g. customer payment receipt /
/// initiated / failed or overpayment notice) into `email_outbox` inside `cx.tx`
/// with suppression filtering and daily cap, and defers post-commit delivery.
pub(crate) async fn enqueue_customer_payment_email_in_tx(
    cx: &mut Cx<'_>,
    payment_id: Uuid,
    mut outbound: OutboundEmail,
) -> Result<(), CommandError> {
    let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &outbound.to, &[], &[]).await?;
    if filtered.to.is_empty() {
        return Ok(());
    }
    outbound.to = filtered.to;

    let sent_date = cx.now.date_naive();
    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());
    let cap_attempt = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
    if matches!(cap_attempt, CapAttempt::Exceeded { .. }) {
        mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("payment"),
                related_record_id: Some(payment_id),
                status: OutboxStatus::SkippedDailyCap,
                error: Some("daily email limit reached"),
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        return Ok(());
    }

    let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
    let row = mail_store::enqueue_outbox(
        &mut cx.tx,
        cx.company_id,
        QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some("payment"),
            related_record_id: Some(payment_id),
            payload: &payload,
            sent_date: Some(sent_date),
            auto_send: true,
            attach_pdf: false,
            max_attempts: None,
        },
        cx.now,
    )
    .await?;

    cx.defer_outbox_delivery_after_commit(PendingOutboxDispatch {
        outbox_id: row.id,
        kind: OutboxDispatchKind::NotificationEmail,
    });
    Ok(())
}

// ── Mobile push transactional enqueueing ─────────────────────────────────────

async fn enqueue_push_content_in_tx(
    cx: &mut Cx<'_>,
    content: PushNotificationContent,
    related_record_type: &str,
    related_record_id: Uuid,
) -> Result<(), CommandError> {
    let resolved = recipients(
        &mut cx.tx,
        cx.company_id,
        content.notification_type,
        NotificationChannel::Push,
    )
    .await?;

    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        content.notification_type,
        NotificationChannel::Push,
        &resolved.skipped,
        &content.metadata,
        cx.now,
    )
    .await?;

    for rec in resolved.eligible {
        let tokens = store_notif::list_push_tokens_for_person(&mut cx.tx, rec.person_id).await?;
        if tokens.is_empty() {
            store_notif::record_delivery(
                &mut cx.tx,
                cx.company_id,
                NewNotificationDelivery {
                    person_id: rec.person_id,
                    notification_type: content.notification_type,
                    channel: NotificationChannel::Push,
                    outcome: NotificationDeliveryOutcome::Skipped,
                    reason: Some("no_registered_device"),
                    metadata: &content.metadata,
                    outbox_id: None,
                    push_queue_id: None,
                },
                cx.now,
            )
            .await?;
            continue;
        }

        let row = store_notif::enqueue_push(
            &mut cx.tx,
            cx.company_id,
            QueuedPushEntry {
                person_id: rec.person_id,
                notification_type: content.notification_type,
                title: &content.title,
                body: &content.body,
                data: &content.data,
                metadata: &content.metadata,
                related_record_type: Some(related_record_type),
                related_record_id: Some(related_record_id),
                max_attempts: None,
            },
            cx.now,
        )
        .await?;

        cx.defer_push_delivery_after_commit(row.id);
    }

    Ok(())
}

/// Enqueues `invoice_paid` mobile push notifications when an applied payment
/// brings an invoice balance to zero (resolves `SEAM(mobile_push)`).
pub(crate) async fn enqueue_invoice_paid_push_in_tx(
    cx: &mut Cx<'_>,
    invoice_id: Uuid,
    contact_name: Option<&str>,
    amount_cents: Cents,
    currency: &str,
) -> Result<(), CommandError> {
    let content = build_invoice_paid_push(invoice_id, contact_name, amount_cents, currency);
    enqueue_push_content_in_tx(cx, content, "invoice", invoice_id).await
}

/// Outcome of enqueueing weekly health digest emails inside `digest.send_weekly_health`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WeeklyHealthEnqueueOutcome {
    pub queued_count: usize,
    pub skipped_count: usize,
    pub rate_limited_count: usize,
}

/// Enqueues `weekly_health` digest emails for all eligible company members
/// through [`recipients`] and `email_outbox`, recording every skip, rate-limit,
/// and delivery in `notification_deliveries`.
pub(crate) async fn enqueue_weekly_health_digest_in_tx(
    cx: &mut Cx<'_>,
    functional_currency: &str,
    digest: &visibooks_domain::exceptions::WeeklyHealthDigestPayload,
) -> Result<WeeklyHealthEnqueueOutcome, CommandError> {
    let resolved = recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::WeeklyHealth,
        NotificationChannel::Email,
    )
    .await?;
    let metadata = json!({
        "health_score": digest.health_score,
        "direction": digest.direction,
        "subject_line": digest.subject_line,
    });
    log_skipped_recipients(
        &mut cx.tx,
        cx.company_id,
        NotificationType::WeeklyHealth,
        NotificationChannel::Email,
        &resolved.skipped,
        &metadata,
        cx.now,
    )
    .await?;

    let mut outcome = WeeklyHealthEnqueueOutcome {
        queued_count: 0,
        skipped_count: resolved.skipped.len(),
        rate_limited_count: 0,
    };
    if resolved.eligible.is_empty() {
        return Ok(outcome);
    }

    let cfg = cx.mailer.config();
    let from_email = cfg.from_email.clone();
    let app_origin = cfg.app_origin.clone();
    let sent_date = cx.now.date_naive();
    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());

    for rec in resolved.eligible {
        let rendered = visibooks_domain::digest::build_weekly_health_digest_email(
            &visibooks_domain::digest::WeeklyHealthDigestEmailInput {
                from_email: &from_email,
                app_origin: &app_origin,
                recipient_email: &rec.email,
                recipient_name: &rec.name,
                functional_currency,
                digest,
            },
        );
        let outbound = into_outbound_email(rendered);
        let cap_attempt = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
        if matches!(cap_attempt, CapAttempt::Exceeded { .. }) {
            let outbox_row = mail_store::record_outbox(
                &mut cx.tx,
                cx.company_id,
                NewOutboxEntry {
                    kind: outbound.kind,
                    recipients: &outbound.to,
                    from_address: &outbound.from,
                    subject: &outbound.subject,
                    related_record_type: Some("company"),
                    related_record_id: Some(cx.company_id),
                    status: OutboxStatus::SkippedDailyCap,
                    error: Some("daily email limit reached"),
                    provider_message_id: None,
                    sent_at: None,
                },
                cx.now,
            )
            .await?;
            store_notif::record_delivery(
                &mut cx.tx,
                cx.company_id,
                NewNotificationDelivery {
                    person_id: rec.person_id,
                    notification_type: NotificationType::WeeklyHealth,
                    channel: NotificationChannel::Email,
                    outcome: NotificationDeliveryOutcome::Skipped,
                    reason: Some("rate_limited"),
                    metadata: &metadata,
                    outbox_id: Some(outbox_row.id),
                    push_queue_id: None,
                },
                cx.now,
            )
            .await?;
            outcome.rate_limited_count += 1;
            continue;
        }

        let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
        let notif_ctx = serde_json::to_value(NotificationEmailContext {
            notification_type: NotificationType::WeeklyHealth,
            recipients: vec![NotificationEmailRecipientRef {
                person_id: rec.person_id,
                email: rec.email,
            }],
            metadata: metadata.clone(),
        })
        .map_err(|e| CommandError::Internal(e.into()))?;

        let row = mail_store::enqueue_notification_outbox(
            &mut cx.tx,
            cx.company_id,
            QueuedOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("company"),
                related_record_id: Some(cx.company_id),
                payload: &payload,
                sent_date: Some(sent_date),
                auto_send: true,
                attach_pdf: false,
                max_attempts: None,
            },
            &notif_ctx,
            cx.now,
        )
        .await?;

        cx.defer_outbox_delivery_after_commit(PendingOutboxDispatch {
            outbox_id: row.id,
            kind: OutboxDispatchKind::NotificationEmail,
        });
        outcome.queued_count += 1;
    }

    Ok(outcome)
}

/// Enqueues `invoice_overdue` mobile push notifications when a reminder with
/// positive `offset_days` is sent (resolves `SEAM(push)`).
pub(crate) async fn enqueue_invoice_overdue_push_in_tx(
    cx: &mut Cx<'_>,
    invoice_id: Uuid,
    contact_name: Option<&str>,
    balance_due_cents: Cents,
    currency: &str,
    severity: Option<&str>,
) -> Result<(), CommandError> {
    let content = build_invoice_overdue_push(invoice_id, contact_name, balance_due_cents, currency, severity);
    enqueue_push_content_in_tx(cx, content, "invoice", invoice_id).await
}
