//! Contact statement commands: PDF download, single send, and bulk send
//! (issue #80). Also exposes [`compute_statement_for_contact`] for
//! `report.contact_statement` so report, PDF, single send, and bulk send all
//! compute the exact same statement through the single domain function.

use std::collections::HashSet;
use std::time::Duration;

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::contact::ContactType;
use visibooks_domain::contact_statement::{self, ContactStatement, ContactStatementError, StatementEmailInput};
use visibooks_domain::contact_statement_pdf;
use visibooks_domain::invoice;
use visibooks_domain::mail::{self, EmailKind, OutboxStatus, StatementTracking};
use visibooks_store::contact_statement as store_statement;
use visibooks_store::mail::{self as mail_store, CapAttempt, NewOutboxEntry, QueuedOutboxEntry};
use visibooks_store::{access, contacts, statement_schedules as store_schedules};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::mailer::{MailAttachment, OutboundEmail};
use crate::storage::SignedDownloadRequest;

const PDF_CONTENT_TYPE: &str = "application/pdf";
const DOWNLOAD_URL_TTL_SECS: u64 = 300;
const MAX_BULK_CONTACTS: usize = 200;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "contact_statement.pdf" => pdf(cx, parse(input)?).await,
        "contact_statement.send" => send(cx, parse(input)?).await,
        "contact_statement.bulk_send" => bulk_send(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

/// Shared single entry point computing a [`ContactStatement`] for one contact
/// inside `cx.tx`. Used by `report.contact_statement`, `contact_statement.pdf`,
/// `contact_statement.send`, and `contact_statement.bulk_send`.
pub(crate) async fn compute_statement_for_contact(
    cx: &mut Cx<'_>,
    contact: &contacts::Contact,
    from: Option<NaiveDate>,
    to: NaiveDate,
    currency: &str,
    include_ap: bool,
) -> Result<ContactStatement, CommandError> {
    if let Some(f) = from
        && f > to
    {
        return Err(CommandError::Invalid(format!(
            "from date ({f}) must be on or before to date ({to})"
        )));
    }
    let loaded =
        store_statement::load_contact_statement_inputs(&mut cx.tx, cx.company_id, contact, to, currency, include_ap)
            .await?;
    let domain_input = loaded.as_domain_input(from, to, currency, include_ap);
    contact_statement::compute_contact_statement(&domain_input).map_err(|e| match e {
        ContactStatementError::InvalidDateRange { .. } | ContactStatementError::InvalidCurrency => {
            CommandError::Invalid(e.to_string())
        }
        ContactStatementError::Overflow(_) => CommandError::Internal(e.into()),
    })
}

/// Renders a contact statement PDF off the Tokio worker thread via `spawn_blocking`.
async fn render_contact_statement_pdf_async(
    statement: &ContactStatement,
    company_name: &str,
) -> anyhow::Result<Vec<u8>> {
    let statement_owned = statement.clone();
    let company_name_owned = company_name.to_owned();
    tokio::task::spawn_blocking(move || {
        contact_statement_pdf::render_contact_statement_pdf(&statement_owned, &company_name_owned)
    })
    .await
    .map_err(|e| anyhow::anyhow!("contact statement PDF rendering task failed: {e}"))
}

#[allow(clippy::too_many_arguments)]
async fn build_outbound_statement_email(
    cx: &Cx<'_>,
    company_name: &str,
    statement: &ContactStatement,
    recipients: Vec<String>,
    cc: Vec<String>,
    subject_template: Option<&str>,
    message_template: Option<&str>,
    event_id: Option<i64>,
    schedule_id: Option<Uuid>,
    schedule_run_key: Option<&str>,
    attach_pdf: bool,
) -> Result<(OutboundEmail, String), CommandError> {
    let cfg = cx.mailer.config();
    let rendered = contact_statement::build_contact_statement_email(StatementEmailInput {
        statement,
        company_name,
        from_email: &cfg.from_email,
        ses_configuration_set: cfg.ses_configuration_set.as_deref(),
        to: recipients,
        cc,
        subject_template,
        message_template,
        tracking: StatementTracking {
            statement_send_event_id: event_id.map(|id| id.to_string()),
            schedule_id: schedule_id.map(|id| id.to_string()),
            schedule_run_key: schedule_run_key.map(str::to_owned),
        },
    });

    let mut attachments = Vec::new();
    if attach_pdf {
        let pdf_bytes = render_contact_statement_pdf_async(statement, company_name)
            .await
            .map_err(CommandError::Internal)?;
        attachments.push(MailAttachment {
            filename: rendered.attachment_filename,
            content_type: PDF_CONTENT_TYPE.to_owned(),
            content: pdf_bytes,
        });
    }
    let rendered_message = rendered.rendered_message.clone();

    let outbound = OutboundEmail {
        kind: EmailKind::ContactStatement,
        from: rendered.from,
        to: rendered.to,
        cc: rendered.cc,
        bcc: Vec::new(),
        reply_to: None,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: Some(rendered.html_body),
        headers: rendered.headers,
        attachments,
    };
    Ok((outbound, rendered_message))
}

// ── contact_statement.pdf ─────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PdfInput {
    contact_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    currency: Option<String>,
    #[serde(default)]
    include_ap: bool,
}

async fn pdf(cx: &mut Cx<'_>, input: PdfInput) -> Result<Value, CommandError> {
    let contact = contacts::get_by_id(&mut cx.tx, input.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let to = input.to.unwrap_or_else(|| cx.now.date_naive());
    let currency =
        invoice::normalize_currency(input.currency.as_deref()).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let statement = compute_statement_for_contact(cx, &contact, input.from, to, &currency, input.include_ap).await?;
    let pdf_bytes = render_contact_statement_pdf_async(&statement, &company.name)
        .await
        .map_err(CommandError::Internal)?;
    let sha256 = hex::encode(Sha256::digest(&pdf_bytes));
    let byte_size = i64::try_from(pdf_bytes.len()).map_err(|_| CommandError::Invalid("pdf size overflow".into()))?;
    let filename = contact_statement::statement_pdf_filename(&contact.name, statement.from, statement.to);
    let blob_key = format!(
        "companies/{}/contact_statement_pdfs/{}/{sha256}.pdf",
        cx.company_id, contact.id
    );

    if cx.preview {
        return Ok(json!({
            "contact_id": contact.id,
            "contact_name": contact.name,
            "from": statement.from,
            "to": statement.to,
            "currency": statement.currency,
            "balance_due_cents": statement.balance_due_cents,
            "filename": filename,
            "content_type": PDF_CONTENT_TYPE,
            "byte_size": byte_size,
            "sha256": sha256,
        }));
    }

    cx.blobs
        .put(&blob_key, &pdf_bytes, PDF_CONTENT_TYPE)
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;

    let download_url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &blob_key,
            filename: &filename,
            content_type: PDF_CONTENT_TYPE,
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);

    Ok(json!({
        "contact_id": contact.id,
        "contact_name": contact.name,
        "from": statement.from,
        "to": statement.to,
        "currency": statement.currency,
        "balance_due_cents": statement.balance_due_cents,
        "filename": filename,
        "content_type": PDF_CONTENT_TYPE,
        "byte_size": byte_size,
        "sha256": sha256,
        "download_url": download_url,
        "download_url_expires_at": expires_at,
    }))
}

// ── contact_statement.send ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendInput {
    contact_id: Uuid,
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    subject: Option<String>,
    message: Option<String>,
    from: Option<NaiveDate>,
    as_of: Option<NaiveDate>,
    currency: Option<String>,
}

async fn send(cx: &mut Cx<'_>, input: SendInput) -> Result<Value, CommandError> {
    let contact = contacts::get_by_id(&mut cx.tx, input.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    if !matches!(contact.contact_type, ContactType::Customer | ContactType::Both) {
        return Err(CommandError::refused(
            "contact_not_customer",
            format!(
                "cannot send a customer statement to non-customer contact {} (type: {})",
                contact.name, contact.contact_type
            ),
        ));
    }

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let to_date = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let currency =
        invoice::normalize_currency(input.currency.as_deref()).map_err(|e| CommandError::Invalid(e.to_string()))?;

    // Recipients default to the contact's primary email only when `to` is omitted or empty.
    let recipients = match input.to.as_ref().filter(|v| !v.is_empty()) {
        Some(raw) => mail::normalize_recipients(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => {
            let default_list: Vec<String> = contact.email.iter().cloned().collect();
            mail::normalize_recipients(&default_list).map_err(|e| CommandError::Invalid(e.to_string()))?
        }
    };
    if recipients.is_empty() {
        return Err(CommandError::refused(
            "no_recipients",
            format!("{} has no email; pass recipients", contact.name),
        ));
    }

    let raw_cc = match input.cc.as_ref() {
        Some(raw) => mail::normalize_recipients(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => Vec::new(),
    };

    let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &recipients, &raw_cc, &[]).await?;
    if filtered.to.is_empty() {
        return Err(CommandError::refused(
            "recipient_suppressed",
            format!(
                "all recipient addresses are suppressed due to a previous bounce or complaint ({})",
                filtered.suppressed.join(", ")
            ),
        ));
    }
    let recipients = filtered.to;
    let cc = filtered.cc;

    // Statements sent to customers NEVER include AP.
    let statement = compute_statement_for_contact(cx, &contact, input.from, to_date, &currency, false).await?;

    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());
    let sent_date = cx.now.date_naive();
    let cap_result = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
    let new_daily_count = match cap_result {
        CapAttempt::Allowed { new_count, .. } => new_count,
        CapAttempt::Exceeded { cap, .. } => {
            return Err(CommandError::refused(
                "daily_email_cap_reached",
                format!("daily email limit reached ({cap}); try again tomorrow"),
            ));
        }
    };

    let (source, api_key_id) = match cx.actor {
        Actor::Agent { key_id, .. } => ("agent", Some(*key_id)),
        Actor::Person { .. } => ("manual", None),
        Actor::System => ("system", None),
    };

    let message_present = input.message.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());

    // Build subject early so the event carries the rendered subject, then attach
    // the event id into the email tracking headers.
    let (preview_outbound, _) = build_outbound_statement_email(
        cx,
        &company.name,
        &statement,
        recipients.clone(),
        cc.clone(),
        input.subject.as_deref(),
        input.message.as_deref(),
        None,
        None,
        None,
        false,
    )
    .await?;

    let mut event_payload = json!({
        "contact_id": contact.id,
        "contact_name": contact.name,
        "from": statement.from,
        "to": statement.to,
        "currency": statement.currency,
        "subject": preview_outbound.subject,
        "recipients": recipients,
        "cc": cc,
        "message_present": message_present,
        "balance_due_cents": statement.balance_due_cents,
        "overdue_cents": statement.overdue_cents,
        "source": source,
    });
    if let Some(kid) = api_key_id {
        event_payload["api_key_id"] = json!(kid);
    }

    let event_id = cx
        .emit("contact_statement_email_sent", Some(contact.id), event_payload)
        .await?;

    let (outbound, rendered_message) = build_outbound_statement_email(
        cx,
        &company.name,
        &statement,
        recipients,
        cc,
        input.subject.as_deref(),
        input.message.as_deref(),
        Some(event_id),
        None,
        None,
        true,
    )
    .await?;

    let (outbox_row, provider_message_id) = if cx.preview {
        // Preview never dispatches an external email; transaction rolls back.
        let row = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("contact"),
                related_record_id: Some(contact.id),
                status: OutboxStatus::Pending,
                error: None,
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        (row, None::<String>)
    } else {
        let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
        let row = mail_store::enqueue_outbox(
            &mut cx.tx,
            cx.company_id,
            QueuedOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("contact"),
                related_record_id: Some(contact.id),
                payload: &payload,
                sent_date: Some(sent_date),
                auto_send: false,
                attach_pdf: true,
                max_attempts: None,
            },
            cx.now,
        )
        .await?;
        cx.defer_outbox_delivery_after_commit(crate::outbox::PendingOutboxDispatch {
            outbox_id: row.id,
            kind: crate::outbox::OutboxDispatchKind::ContactStatementSend,
        });
        (row, None::<String>)
    };

    let mut resp = json!({
        "dry_run": cx.preview,
        "sent": false,
        "contact_id": contact.id,
        "customer": contact.name,
        "recipients": outbound.to,
        "cc": outbound.cc,
        "from_address": outbound.from,
        "subject": outbound.subject,
        "rendered_message": rendered_message,
        "from": statement.from,
        "to": statement.to,
        "currency": statement.currency,
        "balance_due_cents": statement.balance_due_cents,
        "overdue_cents": statement.overdue_cents,
        "outbox_id": outbox_row.id,
        "provider_message_id": provider_message_id,
        "daily_emails_sent": new_daily_count,
        "daily_email_cap": cap,
    });
    if !cx.preview {
        resp["event_id"] = json!(event_id);
    }

    Ok(resp)
}

// ── contact_statement.bulk_send ───────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkSendInput {
    contact_ids: Vec<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    currency: Option<String>,
    cc: Option<Vec<String>>,
    subject: Option<String>,
    message: Option<String>,
}

/// Shared request for [`send_statement_batch`], used by both
/// `contact_statement.bulk_send` (`source = "bulk_send"`) and
/// `statement_schedule.run_due` (`source = "schedule"`).
pub(crate) struct StatementBatchRequest<'a> {
    pub contact_ids: Vec<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: NaiveDate,
    pub currency: &'a str,
    pub cc: &'a [String],
    pub subject: Option<&'a str>,
    pub message: Option<&'a str>,
    pub source: &'static str,
    pub schedule_id: Option<Uuid>,
    pub schedule_run_key: Option<&'a str>,
    /// When `Some`, deferred post-commit dispatches use
    /// [`crate::outbox::OutboxDispatchKind::ContactStatementScheduleItem`]
    /// linked to this `statement_schedule_runs.id`.
    pub schedule_run_id: Option<Uuid>,
}

/// Output of [`send_statement_batch`].
pub(crate) struct StatementBatchResult {
    pub sent: Vec<Value>,
    pub skipped: Vec<Value>,
    pub daily_emails_sent: i32,
    pub daily_email_cap: i32,
    pub dispatches: Vec<crate::outbox::PendingOutboxDispatch>,
}

/// Single shared batch statement sender used by both manual bulk sends and
/// scheduled statement runs (issues #80 and #81).
///
/// Does not call `cx.defer_outbox_delivery_after_commit` directly so callers
/// running inside a savepoint can register the returned `dispatches` only after
/// their savepoint succeeds.
pub(crate) async fn send_statement_batch(
    cx: &mut Cx<'_>,
    req: StatementBatchRequest<'_>,
) -> Result<StatementBatchResult, CommandError> {
    if let Some(from) = req.from
        && from > req.to
    {
        return Err(CommandError::Invalid(format!(
            "from date ({from}) must be on or before to date ({})",
            req.to
        )));
    }

    let currency = invoice::normalize_currency(Some(req.currency)).map_err(|e| CommandError::Invalid(e.to_string()))?;

    // Deduplicate preserving input order.
    let mut seen = HashSet::with_capacity(req.contact_ids.len());
    let contact_ids: Vec<Uuid> = req.contact_ids.into_iter().filter(|id| seen.insert(*id)).collect();

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());
    let sent_date = cx.now.date_naive();
    let initial_sent = mail_store::daily_sent_count(&mut cx.tx, cx.company_id, sent_date).await?;
    if initial_sent >= cap {
        return Err(CommandError::refused(
            "daily_email_cap_reached",
            format!("daily email limit reached ({cap}); try again tomorrow"),
        ));
    }

    let already_sent = match req.schedule_run_key {
        Some(rk) => store_schedules::already_sent_contacts_for_run_key(&mut cx.tx, rk).await?,
        None => HashSet::new(),
    };

    let message_present = req.message.map(str::trim).is_some_and(|s| !s.is_empty());
    let mut sent_items: Vec<Value> = Vec::new();
    let mut skipped_items: Vec<Value> = Vec::new();
    let mut dispatches: Vec<crate::outbox::PendingOutboxDispatch> = Vec::new();

    for contact_id in contact_ids {
        let Some(contact) = contacts::get_by_id(&mut cx.tx, contact_id).await? else {
            skipped_items.push(json!({
                "contact_id": contact_id,
                "contact_name": Value::Null,
                "code": "contact_not_found",
                "reason": "Contact not found",
            }));
            continue;
        };

        if contact.archived_at.is_some() {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "contact_archived",
                "reason": "Contact is archived",
            }));
            continue;
        }

        if !matches!(contact.contact_type, ContactType::Customer | ContactType::Both) {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "contact_not_customer",
                "reason": "Contact is not a customer",
            }));
            continue;
        }

        if already_sent.contains(&contact.id) {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "already_sent_for_run",
                "reason": "Statement already sent for this schedule run",
            }));
            continue;
        }

        let recipients = match mail::resolve_contact_recipients(contact.email.as_deref(), &contact.email_recipients) {
            Ok(list) => list,
            Err(err) => {
                skipped_items.push(json!({
                    "contact_id": contact.id,
                    "contact_name": contact.name,
                    "code": "invalid_recipients",
                    "reason": err.to_string(),
                }));
                continue;
            }
        };
        if recipients.is_empty() {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "no_recipients",
                "reason": "No email recipients",
            }));
            continue;
        }

        let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &recipients, req.cc, &[]).await?;
        if filtered.to.is_empty() {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "recipient_suppressed",
                "reason": format!(
                    "All recipient addresses are suppressed ({})",
                    filtered.suppressed.join(", ")
                ),
            }));
            continue;
        }
        let recipients = filtered.to;
        let contact_cc = filtered.cc;

        // Statements sent to customers NEVER include AP.
        let statement = compute_statement_for_contact(cx, &contact, req.from, req.to, &currency, false).await?;

        let cap_attempt = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
        if let CapAttempt::Exceeded { .. } = cap_attempt {
            skipped_items.push(json!({
                "contact_id": contact.id,
                "contact_name": contact.name,
                "code": "daily_email_cap_reached",
                "reason": "Daily email limit reached",
            }));
            continue;
        }

        let (preview_outbound, _) = build_outbound_statement_email(
            cx,
            &company.name,
            &statement,
            recipients.clone(),
            contact_cc.clone(),
            req.subject,
            req.message,
            None,
            req.schedule_id,
            req.schedule_run_key,
            false,
        )
        .await?;

        let contact_for_sp = contact.clone();
        let company_name_owned = company.name.clone();
        let statement_for_sp = statement.clone();
        let recipients_for_sp = recipients.clone();
        let cc_for_sp = contact_cc.clone();
        let subject_opt = req.subject.map(str::to_owned);
        let message_opt = req.message.map(str::to_owned);
        let preview_subject = preview_outbound.subject.clone();
        let source = req.source;
        let schedule_id = req.schedule_id;
        let schedule_run_key_opt = req.schedule_run_key.map(str::to_owned);

        let sp_result: Result<(i64, Uuid, Option<String>, String), CommandError> = cx
            .in_savepoint("bulk_send_contact", move |cx| {
                Box::pin(async move {
                    let mut event_payload = json!({
                        "contact_id": contact_for_sp.id,
                        "contact_name": contact_for_sp.name,
                        "from": statement_for_sp.from,
                        "to": statement_for_sp.to,
                        "currency": statement_for_sp.currency,
                        "subject": preview_subject,
                        "recipients": recipients_for_sp,
                        "cc": cc_for_sp,
                        "message_present": message_present,
                        "balance_due_cents": statement_for_sp.balance_due_cents,
                        "overdue_cents": statement_for_sp.overdue_cents,
                        "bulk_send": true,
                        "source": source,
                    });
                    if let Some(sid) = schedule_id {
                        event_payload["schedule_id"] = json!(sid);
                    }
                    if let Some(ref rk) = schedule_run_key_opt {
                        event_payload["schedule_run_key"] = json!(rk);
                    }

                    let event_id = cx
                        .emit("contact_statement_email_sent", Some(contact_for_sp.id), event_payload)
                        .await?;

                    let (outbound, _) = build_outbound_statement_email(
                        cx,
                        &company_name_owned,
                        &statement_for_sp,
                        recipients_for_sp,
                        cc_for_sp,
                        subject_opt.as_deref(),
                        message_opt.as_deref(),
                        Some(event_id),
                        schedule_id,
                        schedule_run_key_opt.as_deref(),
                        true,
                    )
                    .await?;

                    if cx.preview {
                        let row = mail_store::record_outbox(
                            &mut cx.tx,
                            cx.company_id,
                            NewOutboxEntry {
                                kind: outbound.kind,
                                recipients: &outbound.to,
                                from_address: &outbound.from,
                                subject: &outbound.subject,
                                related_record_type: Some("contact"),
                                related_record_id: Some(contact_for_sp.id),
                                status: OutboxStatus::Pending,
                                error: None,
                                provider_message_id: None,
                                sent_at: None,
                            },
                            cx.now,
                        )
                        .await?;
                        Ok((event_id, row.id, None, outbound.subject))
                    } else {
                        let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
                        let row = mail_store::enqueue_outbox(
                            &mut cx.tx,
                            cx.company_id,
                            QueuedOutboxEntry {
                                kind: outbound.kind,
                                recipients: &outbound.to,
                                from_address: &outbound.from,
                                subject: &outbound.subject,
                                related_record_type: Some("contact"),
                                related_record_id: Some(contact_for_sp.id),
                                payload: &payload,
                                sent_date: Some(sent_date),
                                auto_send: false,
                                attach_pdf: true,
                                max_attempts: None,
                            },
                            cx.now,
                        )
                        .await?;
                        Ok((event_id, row.id, None, outbound.subject))
                    }
                })
            })
            .await;

        match sp_result {
            Ok((event_id, outbox_id, provider_message_id, rendered_subject)) => {
                if !cx.preview {
                    let kind = match (req.schedule_run_id, req.schedule_id) {
                        (Some(run_id), Some(sid)) => crate::outbox::OutboxDispatchKind::ContactStatementScheduleItem {
                            run_id,
                            schedule_id: sid,
                            contact_id: contact.id,
                            contact_name: contact.name.clone(),
                        },
                        _ => crate::outbox::OutboxDispatchKind::ContactStatementBulkItem {
                            contact_id: contact.id,
                            contact_name: contact.name.clone(),
                        },
                    };
                    dispatches.push(crate::outbox::PendingOutboxDispatch { outbox_id, kind });
                }
                let mut entry = json!({
                    "contact_id": contact.id,
                    "contact_name": contact.name,
                    "recipients": recipients,
                    "cc": contact_cc,
                    "from": statement.from,
                    "to": statement.to,
                    "currency": statement.currency,
                    "subject": rendered_subject,
                    "balance_due_cents": statement.balance_due_cents,
                    "overdue_cents": statement.overdue_cents,
                    "outbox_id": outbox_id,
                    "provider_message_id": provider_message_id,
                });
                if !cx.preview {
                    entry["event_id"] = json!(event_id);
                }
                sent_items.push(entry);
            }
            Err(err) => {
                // Refund the quota slot and record the failed delivery attempt in email_outbox.
                mail_store::refund_daily_cap(&mut cx.tx, cx.company_id, sent_date, cx.now).await?;
                let err_msg = err.to_string();
                let _ = mail_store::record_outbox(
                    &mut cx.tx,
                    cx.company_id,
                    NewOutboxEntry {
                        kind: preview_outbound.kind,
                        recipients: &preview_outbound.to,
                        from_address: &preview_outbound.from,
                        subject: &preview_outbound.subject,
                        related_record_type: Some("contact"),
                        related_record_id: Some(contact.id),
                        status: OutboxStatus::Failed,
                        error: Some(&err_msg),
                        provider_message_id: None,
                        sent_at: None,
                    },
                    cx.now,
                )
                .await?;
                skipped_items.push(json!({
                    "contact_id": contact.id,
                    "contact_name": contact.name,
                    "code": "email_delivery_failed",
                    "reason": err_msg,
                }));
            }
        }
    }

    let final_daily_count = mail_store::daily_sent_count(&mut cx.tx, cx.company_id, sent_date).await?;

    Ok(StatementBatchResult {
        sent: sent_items,
        skipped: skipped_items,
        daily_emails_sent: final_daily_count,
        daily_email_cap: cap,
        dispatches,
    })
}

async fn bulk_send(cx: &mut Cx<'_>, input: BulkSendInput) -> Result<Value, CommandError> {
    if input.contact_ids.is_empty() {
        return Err(CommandError::Invalid(
            "contact_ids must contain at least one contact".into(),
        ));
    }
    if input.contact_ids.len() > MAX_BULK_CONTACTS {
        return Err(CommandError::Invalid(format!(
            "contact_ids cannot exceed {MAX_BULK_CONTACTS} contacts"
        )));
    }

    let to_date = input.to.unwrap_or_else(|| cx.now.date_naive());
    let currency =
        invoice::normalize_currency(input.currency.as_deref()).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let cc = match input.cc.as_ref() {
        Some(raw) => mail::normalize_recipients(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => Vec::new(),
    };

    let result = send_statement_batch(
        cx,
        StatementBatchRequest {
            contact_ids: input.contact_ids,
            from: input.from,
            to: to_date,
            currency: &currency,
            cc: &cc,
            subject: input.subject.as_deref(),
            message: input.message.as_deref(),
            source: "bulk_send",
            schedule_id: None,
            schedule_run_key: None,
            schedule_run_id: None,
        },
    )
    .await?;

    for d in result.dispatches {
        cx.defer_outbox_delivery_after_commit(d);
    }

    cx.emit(
        "contact_statement_bulk_send_completed",
        None,
        json!({
            "sent_count": result.sent.len(),
            "skipped_count": result.skipped.len(),
            "from": input.from,
            "to": to_date,
            "currency": currency,
            "skipped": result.skipped,
        }),
    )
    .await?;

    Ok(json!({
        "sent_count": result.sent.len(),
        "skipped_count": result.skipped.len(),
        "daily_emails_sent": result.daily_emails_sent,
        "daily_email_cap": result.daily_email_cap,
        "sent": result.sent,
        "skipped": result.skipped,
    }))
}
