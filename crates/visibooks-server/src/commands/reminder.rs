//! Invoice reminder scheduling, rescheduling, email building, and daily due
//! processing (`reminder.process_due`, issue #79).
//!
//! `reminder.process_due` runs under `Actor::System` (recording the triggering
//! caller on the run summary event), respects the company's shared daily email
//! cap (leaving capped reminders `pending` for tomorrow), checks the
//! installation-wide email suppression list (marking suppressed or recipient-
//! less reminders `skipped` with a reason, never `sent`), and queues reminder
//! emails with the invoice PDF attached through `email_outbox`.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::mail::{self, EmailKind, InvoiceEmailConfig, OutboxStatus};
use visibooks_domain::reminder::{self as domain_rem, InvoiceReminderEmailInput, ReminderSeverity, ReminderStatus};
use visibooks_store::events::ActorKind;
use visibooks_store::invoices::{self as store_invoices, Invoice};
use visibooks_store::mail::{self as mail_store, CapAttempt, NewOutboxEntry, QueuedOutboxEntry};
use visibooks_store::reminders::{self as store_rem, InvoiceReminder, InvoiceReminderWithStep, ReminderStep};
use visibooks_store::{access, contacts, new_id};

use super::invoice as invoice_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::mailer::{MailAttachment, OutboundEmail};

static SYSTEM_ACTOR: Actor = Actor::System;
const PDF_CONTENT_TYPE: &str = "application/pdf";

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "reminder.process_due" => process_due(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn caller_identity(actor: &Actor) -> (ActorKind, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    }
}

/// Serialized reminder row included on `invoice.get`, `invoice.post`, and
/// `invoice.send_reminder`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SerializedInvoiceReminder {
    pub id: Uuid,
    pub reminder_step_id: Uuid,
    pub position: i32,
    pub offset_days: i32,
    pub severity: ReminderSeverity,
    pub subject_template: String,
    pub body_template: Option<String>,
    pub scheduled_date: NaiveDate,
    pub status: ReminderStatus,
    pub sent_at: Option<DateTime<Utc>>,
    pub suppression_reason: Option<String>,
}

pub(crate) fn serialize_reminder(r: InvoiceReminderWithStep) -> SerializedInvoiceReminder {
    SerializedInvoiceReminder {
        id: r.reminder.id,
        reminder_step_id: r.reminder.reminder_step_id,
        position: r.step.position,
        offset_days: r.step.offset_days,
        severity: r.step.severity,
        subject_template: r.step.subject_template,
        body_template: r.step.body_template,
        scheduled_date: r.reminder.scheduled_date,
        status: r.reminder.status,
        sent_at: r.reminder.sent_at,
        suppression_reason: r.reminder.suppression_reason,
    }
}

/// Resolves the effective active reminder policy for `inv` (explicit policy if
/// assigned, otherwise the company's active default) and creates one `pending`
/// reminder per step that is not yet scheduled on `inv`.
///
/// Called from `invoice.post` inside the posting transaction.
pub(crate) async fn schedule_for_invoice_in_tx(
    cx: &mut Cx<'_>,
    inv: &Invoice,
) -> Result<Vec<InvoiceReminder>, CommandError> {
    let policy = match inv.reminder_policy_id {
        Some(pid) => store_rem::get_policy_by_id(&mut cx.tx, pid).await?,
        None => store_rem::get_default_policy(&mut cx.tx, true).await?,
    };
    let Some(policy) = policy.filter(|p| p.active) else {
        return Ok(Vec::new());
    };

    let steps = store_rem::list_steps_for_policy(&mut cx.tx, policy.id).await?;
    let mut created = Vec::new();
    for step in steps {
        let scheduled_date = domain_rem::scheduled_date_for(inv.due_date, step.offset_days);
        if let Some(rem) =
            store_rem::schedule_step_if_missing(&mut cx.tx, cx.company_id, inv.id, step.id, scheduled_date, cx.now)
                .await?
        {
            created.push(rem);
        }
    }
    Ok(created)
}

/// Reschedules still-`pending` reminders for a posted invoice after its
/// `reminder_policy_id` is set, changed, or cleared:
/// - keeps all `sent`, `skipped`, and `suppressed` reminders untouched,
/// - deletes all `pending` reminders,
/// - schedules `pending` reminders for the invoice's new effective active
///   policy (explicit policy or active company default if cleared), skipping
///   any step that already has a recorded reminder.
pub(crate) async fn reschedule_pending_for_invoice_in_tx(
    cx: &mut Cx<'_>,
    inv: &Invoice,
) -> Result<(u64, Vec<InvoiceReminder>), CommandError> {
    let removed = store_rem::delete_pending_reminders_for_invoice(&mut cx.tx, inv.id).await?;
    let created = schedule_for_invoice_in_tx(cx, inv).await?;
    Ok((removed, created))
}

/// Renders an invoice reminder email with the invoice PDF attached and a
/// signed 90-day pause link.
pub(crate) async fn build_outbound_reminder_email(
    cx: &mut Cx<'_>,
    company_name: &str,
    inv: &Invoice,
    contact: &contacts::Contact,
    step: &ReminderStep,
    as_of: NaiveDate,
    recipients: Vec<String>,
) -> Result<(OutboundEmail, String), CommandError> {
    let lines = store_invoices::list_lines(&mut cx.tx, inv.id).await?;
    let (pdf_bytes, _) = invoice_cmd::render_public_invoice_pdf_in_tx(&mut cx.tx, company_name, inv, contact, &lines)
        .await
        .map_err(CommandError::Internal)?;

    let cfg = cx.mailer.config();
    let public_origin = cx
        .public_origin
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.public_origin);
    let pause_url = cx
        .pause_reminders_key
        .pause_url(public_origin, cx.company_id, inv.id, cx.now);

    let number = inv.invoice_number.as_deref().unwrap_or("Draft");
    let rendered = domain_rem::build_invoice_reminder_email(
        &InvoiceReminderEmailInput {
            company_name,
            invoice_id: inv.id,
            invoice_number: number,
            contact_name: &contact.name,
            due_date: inv.due_date,
            as_of,
            currency: &inv.currency,
            balance_due_cents: inv.balance_due_cents,
            amount_paid_cents: inv.amount_paid_cents,
            payment_token: inv.payment_token.as_deref(),
            pause_url: &pause_url,
            severity: step.severity,
            subject_template: &step.subject_template,
            body_template: step.body_template.as_deref(),
        },
        &InvoiceEmailConfig {
            from_email: &cfg.from_email,
            public_origin,
            app_origin: &cfg.app_origin,
            ses_configuration_set: cfg.ses_configuration_set.as_deref(),
        },
        recipients,
    );

    let outbound = OutboundEmail {
        kind: EmailKind::InvoiceReminder,
        from: rendered.from,
        to: rendered.to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: None,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: Some(rendered.html_body),
        headers: rendered.headers,
        attachments: vec![MailAttachment {
            filename: rendered.attachment_filename,
            content_type: PDF_CONTENT_TYPE.to_owned(),
            content: pdf_bytes,
        }],
    };
    Ok((outbound, pause_url))
}

// ── reminder.process_due ──────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessDueInput {
    as_of: Option<NaiveDate>,
}

async fn process_due(cx: &mut Cx<'_>, input: ProcessDueInput) -> Result<Value, CommandError> {
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let prev_actor = cx.actor;
    let prev_role = cx.role;
    let prev_decision = cx.mutation_decision_id;

    cx.actor = &SYSTEM_ACTOR;
    cx.role = None;
    cx.mutation_decision_id = None;

    let res = process_due_as_system(cx, input.as_of, triggered_by_kind, triggered_by_id).await;

    cx.actor = prev_actor;
    cx.role = prev_role;
    cx.mutation_decision_id = prev_decision;

    res
}

async fn process_due_as_system(
    cx: &mut Cx<'_>,
    as_of_override: Option<NaiveDate>,
    triggered_by_kind: ActorKind,
    triggered_by_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let run_id = new_id();
    let sent_date = cx.now.date_naive();
    let as_of = as_of_override.unwrap_or(sent_date);
    // A future `as_of` would send reminders before their scheduled date.
    if as_of > sent_date {
        return Err(CommandError::refused(
            "as_of_in_future",
            format!("as_of {as_of} is after today ({sent_date}); reminders cannot be sent early"),
        ));
    }
    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let due = store_rem::list_due_pending_for_update(&mut cx.tx, as_of).await?;

    let mut sent_items: Vec<Value> = Vec::new();
    let mut suppressed_count: usize = 0;
    let mut skipped_count: usize = 0;
    let mut deferred_daily_cap_count: usize = 0;

    for item in due {
        let rem = item.reminder;
        let step = item.step;

        let Some(found_inv) = store_invoices::get_by_id(&mut cx.tx, rem.invoice_id).await? else {
            store_rem::mark_reminder_suppressed(&mut cx.tx, rem.id, "not_posted", cx.now).await?;
            suppressed_count += 1;
            continue;
        };
        let inv = found_inv.invoice;

        if let Some(reason) = domain_rem::suppression_reason(inv.status, inv.balance_due_cents, inv.reminders_paused) {
            store_rem::mark_reminder_suppressed(&mut cx.tx, rem.id, reason, cx.now).await?;
            suppressed_count += 1;
            continue;
        }

        let Some(contact) = contacts::get_by_id(&mut cx.tx, inv.contact_id).await? else {
            store_rem::mark_reminder_skipped(&mut cx.tx, rem.id, "no_recipients", cx.now).await?;
            skipped_count += 1;
            continue;
        };

        let raw_recipients = match mail::resolve_contact_recipients(contact.email.as_deref(), &contact.email_recipients)
        {
            Ok(list) => list,
            Err(_) => {
                store_rem::mark_reminder_skipped(&mut cx.tx, rem.id, "invalid_recipients", cx.now).await?;
                skipped_count += 1;
                continue;
            }
        };

        if raw_recipients.is_empty() {
            store_rem::mark_reminder_skipped(&mut cx.tx, rem.id, "no_recipients", cx.now).await?;
            skipped_count += 1;
            continue;
        }

        let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &raw_recipients, &[], &[]).await?;
        if filtered.to.is_empty() {
            store_rem::mark_reminder_skipped(&mut cx.tx, rem.id, "recipient_suppressed", cx.now).await?;
            skipped_count += 1;
            continue;
        }
        let recipients = filtered.to;

        // Daily cap is shared across all email kinds; capped reminders stay
        // `pending` so tomorrow's pass sends them.
        let cap_attempt = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
        if matches!(cap_attempt, CapAttempt::Exceeded { .. }) {
            deferred_daily_cap_count += 1;
            continue;
        }

        let (outbound, _pause_url) =
            build_outbound_reminder_email(cx, &company.name, &inv, &contact, &step, as_of, recipients).await?;

        let outbox_row = if cx.preview {
            mail_store::record_outbox(
                &mut cx.tx,
                cx.company_id,
                NewOutboxEntry {
                    kind: outbound.kind,
                    recipients: &outbound.to,
                    from_address: &outbound.from,
                    subject: &outbound.subject,
                    related_record_type: Some("invoice_reminder"),
                    related_record_id: Some(rem.id),
                    status: OutboxStatus::Pending,
                    error: None,
                    provider_message_id: None,
                    sent_at: None,
                },
                cx.now,
            )
            .await?
        } else {
            let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
            mail_store::enqueue_outbox(
                &mut cx.tx,
                cx.company_id,
                QueuedOutboxEntry {
                    kind: outbound.kind,
                    recipients: &outbound.to,
                    from_address: &outbound.from,
                    subject: &outbound.subject,
                    related_record_type: Some("invoice_reminder"),
                    related_record_id: Some(rem.id),
                    payload: &payload,
                    sent_date: Some(sent_date),
                    auto_send: true,
                    attach_pdf: true,
                    max_attempts: None,
                },
                cx.now,
            )
            .await?
        };

        store_rem::mark_reminder_sent(&mut cx.tx, rem.id, cx.now).await?;

        cx.emit(
            "invoice_reminder_sent",
            Some(inv.id),
            json!({
                "invoice_id": inv.id,
                "invoice_number": inv.invoice_number,
                "reminder_id": rem.id,
                "reminder_step_id": step.id,
                "reminder_step_position": step.position,
                "severity": step.severity,
                "recipients": outbound.to,
                "suppressed_recipients": filtered.suppressed,
                "outbox_id": outbox_row.id,
                "manual": false,
            }),
        )
        .await?;

        if step.offset_days > 0 {
            crate::notifications::enqueue_invoice_overdue_push_in_tx(
                cx,
                inv.id,
                Some(contact.name.as_str()),
                inv.balance_due_cents,
                &inv.currency,
                Some(step.severity.as_str()),
            )
            .await?;
        }

        if !cx.preview {
            cx.defer_outbox_delivery_after_commit(crate::outbox::PendingOutboxDispatch {
                outbox_id: outbox_row.id,
                kind: crate::outbox::OutboxDispatchKind::InvoiceReminderProcessDue {
                    reminder_id: rem.id,
                    invoice_id: inv.id,
                },
            });
        }

        sent_items.push(json!({
            "reminder_id": rem.id,
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "reminder_step_id": step.id,
            "position": step.position,
            "severity": step.severity,
            "recipients": outbound.to,
            "subject": outbound.subject,
            "outbox_id": outbox_row.id,
        }));
    }

    let sent_count = sent_items.len();
    let daily_sent = mail_store::daily_sent_count(&mut cx.tx, cx.company_id, sent_date).await?;

    cx.emit(
        "reminder.process_due_completed",
        Some(run_id),
        json!({
            "run_id": run_id,
            "as_of": as_of,
            "sent": sent_count,
            "suppressed": suppressed_count,
            "skipped": skipped_count,
            "deferred_daily_cap": deferred_daily_cap_count,
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
        }),
    )
    .await?;

    Ok(json!({
        "run_id": run_id,
        "as_of": as_of,
        "sent": sent_count,
        "suppressed": suppressed_count,
        "skipped": skipped_count,
        "deferred_daily_cap": deferred_daily_cap_count,
        "failed": 0,
        "daily_emails_sent": daily_sent,
        "daily_email_cap": cap,
        "sent_reminders": sent_items,
        "failed_reminders": [],
    }))
}
