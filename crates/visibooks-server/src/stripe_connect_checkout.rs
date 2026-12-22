//! Inbound Stripe Connect Checkout webhook handling (`checkout.session.completed`,
//! `checkout.session.async_payment_succeeded`, `checkout.session.async_payment_failed`)
//! (issue #78).
//!
//! Every customer payment is created, updated, applied, and voided through the
//! existing `commands/payment.rs` handlers so there is ONE rule for clearing GL
//! posting (`receipt_mode = clearing`), invoice balance recomputation, and audit
//! events. Stripe API lookups happen outside database transactions; event
//! deduplication (`processed_stripe_events`) and payment/GL mutations commit
//! atomically in one transaction; notification emails are sent after commit
//! through the existing [`Mailer`](crate::mailer::Mailer) and `email_outbox` so
//! mail transport failures never roll back a settled payment.

use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{self as domain_account, AccountSubType, AccountType, NormalBalance};
use visibooks_domain::commands::{CommandSpec, RiskTier};
use visibooks_domain::invoice::InvoiceStatus;
use visibooks_domain::mail::{self, OutboxStatus, format_money};
use visibooks_domain::payment::{PaymentMethod, PaymentStatus};
use visibooks_domain::permissions::{Permission, Role};
use visibooks_domain::public_invoice::{
    OwnerPaymentNoticeStatus, OwnerPaymentNotificationInput, PaymentReceivedEmailInput, PaymentStatusEmailInput,
    ReceiptAppliedInvoice, RenderedPaymentEmail, build_owner_payment_notification_email, build_payment_failed_email,
    build_payment_initiated_email, build_payment_received_email,
};
use visibooks_domain::stripe_connect::{
    DEFAULT_PROCESSING_FEE_ACCOUNT_NAME, STRIPE_CONNECT_PROCESSOR_NAME, StripeCheckoutSessionEvent, StripeWebhookEvent,
    compute_checkout_application, parse_checkout_session_object, resolve_payment_method_from_stripe,
    stripe_fee_description,
};
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::mail::{self as mail_store, CapAttempt, NewOutboxEntry};
use visibooks_store::stripe_connect as store_connect;
use visibooks_store::{access, contacts, invoices, payments, settings};

use crate::commands::{self, CommandError, Cx, Mode, payment as payment_cmd};
use crate::mailer::OutboundEmail;
use crate::{Actor, AppState};

static STRIPE_CHECKOUT_WEBHOOK_SPEC: CommandSpec = CommandSpec {
    name: "stripe_connect.webhook_checkout",
    summary: "Internal system handler for Stripe Connect Checkout webhooks.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Post,
    input_schema: "{}",
};

struct QueuedEmail {
    payment_id: Uuid,
    email: OutboundEmail,
}

struct PrefetchedStripeInfo {
    method: PaymentMethod,
    fee_cents: Cents,
}

/// Processes a verified `checkout.session.*` Stripe Connect webhook event.
pub async fn handle_checkout_event(state: &AppState, event: &StripeWebhookEvent, now: DateTime<Utc>) -> Response {
    let session = match parse_checkout_session_object(&event.data_object) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(
                event_id = %event.id,
                event_type = %event.event_type,
                error = %err,
                "Stripe Connect checkout webhook payload invalid"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "code": "invalid_checkout_session_payload",
                        "message": err.to_string()
                    }
                })),
            )
                .into_response();
        }
    };

    // 1. Read-only preflight: fast-path duplicate events and resolve connected
    //    account -> company_id before making any external Stripe API calls.
    let (already_processed, resolved_company) = match preflight_event(state, event).await {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = ?err, event_id = %event.id, "failed preflight for Stripe checkout webhook");
            return internal_error();
        }
    };

    if already_processed {
        return duplicate_ok(event);
    }

    let Some((account_id, company_id)) = resolved_company else {
        // Unknown or disconnected connected account (or missing `account` field):
        // record event ID idempotently and acknowledge 200 OK.
        return match record_ignored_event_unscoped(state, event, now).await {
            Ok(true) => ok_response(event, None, Some("unknown_account")),
            Ok(false) => duplicate_ok(event),
            Err(err) => {
                tracing::error!(error = ?err, event_id = %event.id, "failed recording ignored Stripe event");
                internal_error()
            }
        };
    };

    // Guard against cross-company metadata tampering: if metadata carries a
    // company_id, it must match the company owning `event.account`.
    if let Some(meta_company_id) = session.company_id
        && meta_company_id != company_id
    {
        tracing::warn!(
            event_id = %event.id,
            company_id = %company_id,
            metadata_company_id = %meta_company_id,
            "Stripe Connect checkout webhook company_id metadata mismatch; ignoring"
        );
        return match record_ignored_event_unscoped(state, event, now).await {
            Ok(true) => ok_response(event, None, Some("company_mismatch")),
            Ok(false) => duplicate_ok(event),
            Err(err) => {
                tracing::error!(error = ?err, event_id = %event.id, "failed recording mismatched Stripe event");
                internal_error()
            }
        };
    }

    // 2. Perform external Stripe API lookups (PaymentIntent + balance
    //    transaction fee) OUTSIDE any database transaction.
    let prefetched = match prefetch_stripe_info(state, company_id, &account_id, event, &session).await {
        Ok(info) => info,
        Err(err) => {
            tracing::error!(error = ?err, event_id = %event.id, "failed pre-fetching Stripe checkout context");
            return internal_error();
        }
    };

    // 3. Apply event dedupe + payment mutations atomically through the existing
    //    payment command handlers under Actor::System.
    let queued_emails = std::sync::Arc::new(std::sync::Mutex::new(Vec::<QueuedEmail>::new()));
    let queued_ref = queued_emails.clone();
    let event_clone = event.clone();
    let session_clone = session.clone();

    let run_res = commands::run_spec(
        state,
        &Actor::System,
        company_id,
        &STRIPE_CHECKOUT_WEBHOOK_SPEC,
        json!({}),
        Mode::Commit { confirm_token: None },
        move |cx, _input| {
            Box::pin(async move {
                let inserted = store_connect::record_processed_event(
                    &mut cx.tx,
                    &event_clone.id,
                    &event_clone.event_type,
                    event_clone.account.as_deref(),
                    now,
                )
                .await?;
                if !inserted {
                    return Err(CommandError::refused(
                        "duplicate_stripe_event",
                        "Stripe event already processed",
                    ));
                }

                let (outcome, emails) = match event_clone.event_type.as_str() {
                    "checkout.session.completed" => {
                        apply_checkout_completed(cx, &event_clone, &session_clone, prefetched).await?
                    }
                    "checkout.session.async_payment_succeeded" => {
                        apply_async_payment_succeeded(cx, &event_clone, &session_clone, prefetched).await?
                    }
                    "checkout.session.async_payment_failed" => {
                        apply_async_payment_failed(cx, &event_clone, &session_clone).await?
                    }
                    _ => (json!({ "ignored": "unsupported_event" }), Vec::new()),
                };

                *queued_ref.lock().unwrap_or_else(|e| e.into_inner()) = emails;
                Ok(outcome)
            })
        },
    )
    .await;

    let outcome = match run_res {
        Ok(v) => v,
        Err(ref e) if e.code() == "duplicate_stripe_event" => return duplicate_ok(event),
        Err(err) => {
            tracing::error!(
                error = ?err,
                event_id = %event.id,
                event_type = %event.event_type,
                company_id = %company_id,
                "failed to process Stripe Connect checkout webhook"
            );
            return internal_error();
        }
    };

    // 4. Dispatch queued notification emails after the payment transaction has
    //    committed so mail transport errors never roll back a customer payment.
    let emails = std::mem::take(&mut *queued_emails.lock().unwrap_or_else(|e| e.into_inner()));
    if !emails.is_empty() {
        dispatch_webhook_emails(state, company_id, emails, now).await;
    }

    let payment_id = outcome
        .get("payment_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let ignored = outcome.get("ignored").and_then(Value::as_str);

    ok_response(event, payment_id, ignored)
}

async fn preflight_event(
    state: &AppState,
    event: &StripeWebhookEvent,
) -> anyhow::Result<(bool, Option<(String, Uuid)>)> {
    let mut tx = state.store.begin_unscoped().await?;
    let already = store_connect::is_event_processed(&mut tx, &event.id).await?;
    if already {
        tx.rollback().await.ok();
        return Ok((true, None));
    }
    let resolved = match event.account.as_deref() {
        Some(account_id) => store_connect::company_for_account_id(&mut tx, account_id)
            .await?
            .map(|cid| (account_id.to_owned(), cid)),
        None => None,
    };
    tx.rollback().await.ok();
    Ok((false, resolved))
}

async fn record_ignored_event_unscoped(
    state: &AppState,
    event: &StripeWebhookEvent,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let mut tx = state.store.begin_unscoped().await?;
    let inserted =
        store_connect::record_processed_event(&mut tx, &event.id, &event.event_type, event.account.as_deref(), now)
            .await?;
    if inserted {
        tx.commit().await?;
    } else {
        tx.rollback().await.ok();
    }
    Ok(inserted)
}

async fn prefetch_stripe_info(
    state: &AppState,
    company_id: Uuid,
    account_id: &str,
    event: &StripeWebhookEvent,
    session: &StripeCheckoutSessionEvent,
) -> anyhow::Result<PrefetchedStripeInfo> {
    let async_payment = session.payment_status == "unpaid";

    match event.event_type.as_str() {
        "checkout.session.completed" => {
            // Check whether this session actually needs a Stripe API call.
            let mut tx = state.store.begin(company_id).await?;
            let existing = payments::find_by_processor_id(&mut tx, STRIPE_CONNECT_PROCESSOR_NAME, &session.id).await?;
            let posted_invoice = match session.invoice_id {
                Some(inv_id) => invoices::get_by_id(&mut tx, inv_id)
                    .await?
                    .is_some_and(|i| i.invoice.status == InvoiceStatus::Posted),
                None => false,
            };
            tx.rollback().await.ok();

            if existing.is_some() || !posted_invoice || session.amount_total_cents <= Cents::ZERO {
                return Ok(PrefetchedStripeInfo {
                    method: resolve_payment_method_from_stripe(None, &[], async_payment),
                    fee_cents: Cents::ZERO,
                });
            }

            let Some(ref pi_id) = session.payment_intent else {
                return Ok(PrefetchedStripeInfo {
                    method: resolve_payment_method_from_stripe(None, &[], async_payment),
                    fee_cents: Cents::ZERO,
                });
            };

            fetch_payment_intent_and_fee(state, account_id, pi_id, async_payment).await
        }
        "checkout.session.async_payment_succeeded" => {
            let mut tx = state.store.begin(company_id).await?;
            let pending = payments::find_by_processor_id(&mut tx, STRIPE_CONNECT_PROCESSOR_NAME, &session.id)
                .await?
                .filter(|p| p.status == PaymentStatus::Pending);
            tx.rollback().await.ok();

            let Some(p) = pending else {
                return Ok(PrefetchedStripeInfo {
                    method: PaymentMethod::Ach,
                    fee_cents: Cents::ZERO,
                });
            };

            if p.fee_cents.is_positive() {
                return Ok(PrefetchedStripeInfo {
                    method: p.method,
                    fee_cents: p.fee_cents,
                });
            }

            let pi_id = p.external_id.as_deref().or(session.payment_intent.as_deref());
            let Some(pi_id) = pi_id else {
                return Ok(PrefetchedStripeInfo {
                    method: p.method,
                    fee_cents: Cents::ZERO,
                });
            };

            let fetched = fetch_payment_intent_and_fee(state, account_id, pi_id, true).await?;
            Ok(PrefetchedStripeInfo {
                method: p.method,
                fee_cents: fetched.fee_cents,
            })
        }
        _ => Ok(PrefetchedStripeInfo {
            method: PaymentMethod::Ach,
            fee_cents: Cents::ZERO,
        }),
    }
}

/// Fetches the PaymentIntent (with expanded `latest_charge.balance_transaction`)
/// and falls back to `retrieve_balance_transaction` if Stripe returned an
/// unexpanded transaction ID.
///
/// A Stripe lookup error fails the webhook (HTTP 500) so Stripe retries the
/// delivery. Posting with `fee = 0` after a transient error would book the
/// gross amount to clearing while Stripe deposits the net, leaving clearing
/// permanently off by the fee. `fee = 0` is used only when Stripe reports no
/// balance transaction yet (for example an ACH payment still processing).
async fn fetch_payment_intent_and_fee(
    state: &AppState,
    account_id: &str,
    payment_intent_id: &str,
    async_payment: bool,
) -> anyhow::Result<PrefetchedStripeInfo> {
    let pi = state
        .stripe_connect
        .retrieve_payment_intent(account_id, payment_intent_id)
        .await
        .map_err(|err| anyhow::anyhow!("failed to retrieve Stripe PaymentIntent {payment_intent_id}: {err}"))?;
    let method = resolve_payment_method_from_stripe(
        pi.charge_payment_method_type.as_deref(),
        &pi.payment_method_types,
        async_payment,
    );
    let fee_cents = if let Some(bt) = pi.balance_transaction {
        Cents(bt.fee_cents.0.max(0))
    } else if let Some(bt_id) = pi.balance_transaction_id.as_deref() {
        let bt = state
            .stripe_connect
            .retrieve_balance_transaction(account_id, bt_id)
            .await
            .map_err(|err| anyhow::anyhow!("failed to retrieve Stripe balance transaction {bt_id}: {err}"))?;
        Cents(bt.fee_cents.0.max(0))
    } else {
        Cents::ZERO
    };
    Ok(PrefetchedStripeInfo { method, fee_cents })
}

async fn apply_checkout_completed(
    cx: &mut Cx<'_>,
    event: &StripeWebhookEvent,
    session: &StripeCheckoutSessionEvent,
    prefetched: PrefetchedStripeInfo,
) -> Result<(Value, Vec<QueuedEmail>), CommandError> {
    let Some(invoice_id) = session.invoice_id else {
        return emit_ignored(cx, event, session, "missing_invoice_id", None).await;
    };

    if let Some(existing) =
        payments::find_by_processor_id(&mut cx.tx, STRIPE_CONNECT_PROCESSOR_NAME, &session.id).await?
    {
        return emit_ignored(cx, event, session, "payment_already_recorded", Some(existing.id)).await;
    }

    let Some(inv) = invoices::get_for_update(&mut cx.tx, invoice_id).await? else {
        return emit_ignored(cx, event, session, "invoice_not_found", None).await;
    };
    if inv.status != InvoiceStatus::Posted {
        return emit_ignored(cx, event, session, "invoice_not_posted", None).await;
    }

    let gross = session.amount_total_cents;
    if gross <= Cents::ZERO {
        return emit_ignored(cx, event, session, "non_positive_amount", None).await;
    }

    let async_payment = session.payment_status == "unpaid";
    let method = prefetched.method;
    let fee_cents = if prefetched.fee_cents.is_positive() && prefetched.fee_cents <= gross {
        prefetched.fee_cents
    } else {
        Cents::ZERO
    };
    let fee_account_id = if fee_cents.is_positive() {
        Some(ensure_processing_fee_account_in_tx(cx).await?)
    } else {
        None
    };

    let inv_number = inv.invoice_number.clone().unwrap_or_else(|| inv.id.to_string());
    let split = compute_checkout_application(gross, inv.balance_due_cents);
    let payment_ref_target = session.payment_intent.as_deref().unwrap_or(&session.id);
    let payment_reference = format!("Stripe {payment_ref_target}");
    let notes = if !async_payment && split.excess_cents.is_positive() {
        Some(format!(
            "Overpayment of {} on Invoice {} (checkout amount exceeded remaining balance due at completion)",
            format_money(split.excess_cents, &inv.currency),
            inv_number
        ))
    } else {
        None
    };

    let mut record_input = json!({
        "contact_id": inv.contact_id,
        "received_at": cx.now.to_rfc3339(),
        "amount_cents": gross,
        "currency": inv.currency,
        "method": method,
        "status": if async_payment { "pending" } else { "confirmed" },
        "receipt_mode": "clearing",
        "payment_reference": payment_reference,
        "notes": notes,
        "fee_cents": fee_cents,
        "processor": STRIPE_CONNECT_PROCESSOR_NAME,
        "processor_id": session.id,
        "external_source": STRIPE_CONNECT_PROCESSOR_NAME,
        "external_id": payment_ref_target,
    });
    if fee_cents.is_positive()
        && let Some(obj) = record_input.as_object_mut()
    {
        obj.insert("gross_amount_cents".into(), json!(gross));
        obj.insert("fee_account_id".into(), json!(fee_account_id));
        obj.insert("fee_description".into(), json!(stripe_fee_description(method)));
    }

    let recorded = cx.run_subcommand("payment.record", record_input).await?;
    let payment_id = extract_payment_id(&recorded)?;

    let company_name = load_company_name(cx).await?;
    let contact = contacts::get_by_id(&mut cx.tx, inv.contact_id).await?;
    let from_email = cx.mailer.config().from_email.clone();
    let customer_recipients = contact_recipients(contact.as_ref());
    let contact_name = contact.as_ref().map(|c| c.name.as_str()).unwrap_or("Customer");
    let mut queued = Vec::new();

    if async_payment {
        // ACH: stays pending until `checkout.session.async_payment_succeeded` or
        // `checkout.session.async_payment_failed`. Notify customer + owners/admins.
        if !customer_recipients.is_empty() {
            let rendered = build_payment_initiated_email(
                &PaymentStatusEmailInput {
                    company_name: &company_name,
                    from_email: &from_email,
                    contact_name,
                    invoice_number: &inv_number,
                    amount_cents: gross,
                    currency: &inv.currency,
                },
                customer_recipients,
            );
            queued.push(QueuedEmail {
                payment_id,
                email: into_outbound(rendered),
            });
        }
        let owner_recipients = owner_and_admin_recipients(cx).await?;
        if !owner_recipients.is_empty() {
            let rendered = build_owner_payment_notification_email(
                &OwnerPaymentNotificationInput {
                    from_email: &from_email,
                    invoice_number: &inv_number,
                    contact_name,
                    amount_cents: gross,
                    overpayment_cents: Cents::ZERO,
                    currency: &inv.currency,
                    method,
                    status: OwnerPaymentNoticeStatus::Initiated,
                },
                owner_recipients,
            );
            queued.push(QueuedEmail {
                payment_id,
                email: into_outbound(rendered),
            });
        }

        return Ok((
            json!({
                "payment_id": payment_id,
                "status": "pending",
                "applied_cents": 0,
                "overpayment_cents": 0,
            }),
            queued,
        ));
    }

    // Card (or immediately paid): apply min(gross, current_balance) via
    // `payment.apply` so the single clearing GL rule posts Dr clearing (net) /
    // Dr fee / Cr A/R. Record any excess explicitly.
    if split.apply_cents.is_positive() {
        cx.run_subcommand(
            "payment.apply",
            json!({
                "payment_id": payment_id,
                "applications": [{
                    "invoice_id": inv.id,
                    "amount_cents": split.apply_cents,
                }],
                "applied_on": cx.now.date_naive(),
                "evidence": {
                    "source": "stripe_connect.checkout",
                    "stripe_session_id": session.id,
                    "stripe_event_id": event.id,
                }
            }),
        )
        .await?;
    }

    if split.excess_cents.is_positive() {
        cx.emit(
            "stripe_connect.payment_overpaid",
            Some(inv.id),
            json!({
                "invoice_id": inv.id,
                "invoice_number": inv_number,
                "payment_id": payment_id,
                "session_id": session.id,
                "payment_intent_id": session.payment_intent,
                "gross_cents": gross,
                "applied_cents": split.apply_cents,
                "overpayment_cents": split.excess_cents,
                "currency": inv.currency,
            }),
        )
        .await?;
    }

    queue_receipt_and_overpayment_emails(
        cx,
        payment_id,
        &company_name,
        &from_email,
        contact_name,
        customer_recipients,
        &inv_number,
        &inv.currency,
        gross,
        split.apply_cents,
        split.excess_cents,
        method,
        Some(&payment_reference),
        &mut queued,
    )
    .await?;

    Ok((
        json!({
            "payment_id": payment_id,
            "status": "confirmed",
            "applied_cents": split.apply_cents,
            "overpayment_cents": split.excess_cents,
        }),
        queued,
    ))
}

async fn apply_async_payment_succeeded(
    cx: &mut Cx<'_>,
    event: &StripeWebhookEvent,
    session: &StripeCheckoutSessionEvent,
    prefetched: PrefetchedStripeInfo,
) -> Result<(Value, Vec<QueuedEmail>), CommandError> {
    let Some(payment_row) =
        payments::find_by_processor_id(&mut cx.tx, STRIPE_CONNECT_PROCESSOR_NAME, &session.id).await?
    else {
        // Stripe does not guarantee delivery order: this async event can
        // arrive before (or concurrently with) `checkout.session.completed`.
        // Fail without recording the event so Stripe retries it once the
        // pending payment exists, instead of dropping it and leaving that
        // payment pending forever.
        return Err(CommandError::refused(
            "pending_payment_not_found",
            "no payment recorded yet for this checkout session; retry after checkout.session.completed",
        ));
    };
    if payment_row.status != PaymentStatus::Pending {
        return emit_ignored(cx, event, session, "payment_not_pending", Some(payment_row.id)).await;
    }

    let Some(invoice_id) = session.invoice_id else {
        return emit_ignored(cx, event, session, "missing_invoice_id", Some(payment_row.id)).await;
    };
    let Some(inv) = invoices::get_for_update(&mut cx.tx, invoice_id).await? else {
        return emit_ignored(cx, event, session, "invoice_not_found", Some(payment_row.id)).await;
    };
    if inv.status != InvoiceStatus::Posted {
        return emit_ignored(cx, event, session, "invoice_not_posted", Some(payment_row.id)).await;
    }

    let gross = payment_row.gross_amount_cents.unwrap_or(payment_row.amount_cents);
    let split = compute_checkout_application(gross, inv.balance_due_cents);
    let inv_number = inv.invoice_number.clone().unwrap_or_else(|| inv.id.to_string());

    let mut update_input = json!({
        "id": payment_row.id,
        "status": "confirmed",
        "received_at": cx.now.to_rfc3339(),
    });

    if payment_row.fee_cents == Cents::ZERO
        && prefetched.fee_cents.is_positive()
        && prefetched.fee_cents <= payment_row.amount_cents
    {
        let fee_account_id = ensure_processing_fee_account_in_tx(cx).await?;
        if let Some(obj) = update_input.as_object_mut() {
            obj.insert("gross_amount_cents".into(), json!(payment_row.amount_cents));
            obj.insert("fee_cents".into(), json!(prefetched.fee_cents));
            obj.insert("fee_account_id".into(), json!(fee_account_id));
            obj.insert(
                "fee_description".into(),
                json!(stripe_fee_description(payment_row.method)),
            );
        }
    }

    if split.excess_cents.is_positive()
        && let Some(obj) = update_input.as_object_mut()
    {
        obj.insert(
            "notes".into(),
            json!(format!(
                "Overpayment of {} on Invoice {} (ACH settled after invoice balance decreased)",
                format_money(split.excess_cents, &inv.currency),
                inv_number
            )),
        );
    }

    cx.run_subcommand("payment.update", update_input).await?;

    if split.apply_cents.is_positive() {
        cx.run_subcommand(
            "payment.apply",
            json!({
                "payment_id": payment_row.id,
                "applications": [{
                    "invoice_id": inv.id,
                    "amount_cents": split.apply_cents,
                }],
                "applied_on": cx.now.date_naive(),
                "evidence": {
                    "source": "stripe_connect.async_payment_succeeded",
                    "stripe_session_id": session.id,
                    "stripe_event_id": event.id,
                }
            }),
        )
        .await?;
    }

    if split.excess_cents.is_positive() {
        cx.emit(
            "stripe_connect.payment_overpaid",
            Some(inv.id),
            json!({
                "invoice_id": inv.id,
                "invoice_number": inv_number,
                "payment_id": payment_row.id,
                "session_id": session.id,
                "payment_intent_id": payment_row.external_id,
                "gross_cents": gross,
                "applied_cents": split.apply_cents,
                "overpayment_cents": split.excess_cents,
                "currency": inv.currency,
            }),
        )
        .await?;
    }

    let company_name = load_company_name(cx).await?;
    let contact = contacts::get_by_id(&mut cx.tx, inv.contact_id).await?;
    let from_email = cx.mailer.config().from_email.clone();
    let customer_recipients = contact_recipients(contact.as_ref());
    let contact_name = contact.as_ref().map(|c| c.name.as_str()).unwrap_or("Customer");
    let mut queued = Vec::new();

    queue_receipt_and_overpayment_emails(
        cx,
        payment_row.id,
        &company_name,
        &from_email,
        contact_name,
        customer_recipients,
        &inv_number,
        &inv.currency,
        gross,
        split.apply_cents,
        split.excess_cents,
        payment_row.method,
        payment_row.payment_reference.as_deref(),
        &mut queued,
    )
    .await?;

    Ok((
        json!({
            "payment_id": payment_row.id,
            "status": "confirmed",
            "applied_cents": split.apply_cents,
            "overpayment_cents": split.excess_cents,
        }),
        queued,
    ))
}

async fn apply_async_payment_failed(
    cx: &mut Cx<'_>,
    event: &StripeWebhookEvent,
    session: &StripeCheckoutSessionEvent,
) -> Result<(Value, Vec<QueuedEmail>), CommandError> {
    let Some(payment_row) =
        payments::find_by_processor_id(&mut cx.tx, STRIPE_CONNECT_PROCESSOR_NAME, &session.id).await?
    else {
        // Stripe does not guarantee delivery order: this async event can
        // arrive before (or concurrently with) `checkout.session.completed`.
        // Fail without recording the event so Stripe retries it once the
        // pending payment exists, instead of dropping it and leaving that
        // payment pending forever.
        return Err(CommandError::refused(
            "pending_payment_not_found",
            "no payment recorded yet for this checkout session; retry after checkout.session.completed",
        ));
    };
    if payment_row.status != PaymentStatus::Pending {
        return emit_ignored(cx, event, session, "payment_not_pending", Some(payment_row.id)).await;
    }

    payment_cmd::void_in_tx(cx, payment_row.id, Some("ach_payment_failed".to_owned()), None).await?;

    let inv = match session.invoice_id {
        Some(inv_id) => invoices::get_by_id(&mut cx.tx, inv_id).await?.map(|iwc| iwc.invoice),
        None => None,
    };
    let contact = contacts::get_by_id(&mut cx.tx, payment_row.contact_id).await?;
    let contact_name = contact.as_ref().map(|c| c.name.as_str()).unwrap_or("Customer");
    let inv_number = inv
        .as_ref()
        .and_then(|i| i.invoice_number.clone())
        .or_else(|| inv.as_ref().map(|i| i.id.to_string()));

    // Emit an explicit in-app notification event so failed ACH payments are
    // surfaced inside the app's event/activity feed, not only by email
    // (#78 "Don't carry over").
    cx.emit(
        "stripe_connect.ach_payment_failed",
        inv.as_ref().map(|i| i.id).or(Some(payment_row.id)),
        json!({
            "payment_id": payment_row.id,
            "invoice_id": inv.as_ref().map(|i| i.id),
            "invoice_number": inv_number,
            "contact_id": payment_row.contact_id,
            "contact_name": contact_name,
            "amount_cents": payment_row.amount_cents,
            "currency": payment_row.currency,
            "session_id": session.id,
            "payment_intent_id": payment_row.external_id,
            "event_id": event.id,
            "message": match inv_number.as_deref() {
                Some(num) => format!(
                    "ACH payment of {} from {} for Invoice {} failed and was voided.",
                    format_money(payment_row.amount_cents, &payment_row.currency),
                    contact_name,
                    num
                ),
                None => format!(
                    "ACH payment of {} from {} failed and was voided.",
                    format_money(payment_row.amount_cents, &payment_row.currency),
                    contact_name
                ),
            },
        }),
    )
    .await?;

    let mut queued = Vec::new();
    if let Some(ref inv_num) = inv_number {
        let company_name = load_company_name(cx).await?;
        let from_email = cx.mailer.config().from_email.clone();
        let customer_recipients = contact_recipients(contact.as_ref());
        if !customer_recipients.is_empty() {
            let rendered = build_payment_failed_email(
                &PaymentStatusEmailInput {
                    company_name: &company_name,
                    from_email: &from_email,
                    contact_name,
                    invoice_number: inv_num,
                    amount_cents: payment_row.amount_cents,
                    currency: &payment_row.currency,
                },
                customer_recipients,
            );
            queued.push(QueuedEmail {
                payment_id: payment_row.id,
                email: into_outbound(rendered),
            });
        }
        let owner_recipients = owner_and_admin_recipients(cx).await?;
        if !owner_recipients.is_empty() {
            let rendered = build_owner_payment_notification_email(
                &OwnerPaymentNotificationInput {
                    from_email: &from_email,
                    invoice_number: inv_num,
                    contact_name,
                    amount_cents: payment_row.amount_cents,
                    overpayment_cents: Cents::ZERO,
                    currency: &payment_row.currency,
                    method: payment_row.method,
                    status: OwnerPaymentNoticeStatus::Failed,
                },
                owner_recipients,
            );
            queued.push(QueuedEmail {
                payment_id: payment_row.id,
                email: into_outbound(rendered),
            });
        }
    }

    Ok((
        json!({
            "payment_id": payment_row.id,
            "status": "void",
        }),
        queued,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn queue_receipt_and_overpayment_emails(
    cx: &mut Cx<'_>,
    payment_id: Uuid,
    company_name: &str,
    from_email: &str,
    contact_name: &str,
    customer_recipients: Vec<String>,
    invoice_number: &str,
    currency: &str,
    gross: Cents,
    apply_cents: Cents,
    excess_cents: Cents,
    method: PaymentMethod,
    payment_reference: Option<&str>,
    queued: &mut Vec<QueuedEmail>,
) -> Result<(), CommandError> {
    if !customer_recipients.is_empty() {
        let applied_slice = if apply_cents.is_positive() {
            vec![ReceiptAppliedInvoice {
                invoice_number,
                amount_cents: apply_cents,
            }]
        } else {
            Vec::new()
        };
        let rendered = build_payment_received_email(
            &PaymentReceivedEmailInput {
                company_name,
                from_email,
                contact_name,
                amount_cents: gross,
                unapplied_cents: excess_cents,
                currency,
                received_at: cx.now,
                method,
                payment_reference,
                applied_invoices: &applied_slice,
            },
            customer_recipients,
        );
        queued.push(QueuedEmail {
            payment_id,
            email: into_outbound(rendered),
        });
    }

    if excess_cents.is_positive() {
        let owner_recipients = owner_and_admin_recipients(cx).await?;
        if !owner_recipients.is_empty() {
            let rendered = build_owner_payment_notification_email(
                &OwnerPaymentNotificationInput {
                    from_email,
                    invoice_number,
                    contact_name,
                    amount_cents: gross,
                    overpayment_cents: excess_cents,
                    currency,
                    method,
                    status: OwnerPaymentNoticeStatus::Received,
                },
                owner_recipients,
            );
            queued.push(QueuedEmail {
                payment_id,
                email: into_outbound(rendered),
            });
        }
    }

    Ok(())
}

/// Resolves the company's processing fee expense account:
/// 1. `company_settings.processing_fee_account_id` (if set and active)
/// 2. First active expense account matching `ILIKE '%processing fee%'`
/// 3. Creates `"Payment Processing Fees"` (`AccountType::Expense`, `OtherExpense`)
async fn ensure_processing_fee_account_in_tx(cx: &mut Cx<'_>) -> Result<Uuid, CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if let Some(id) = company_settings.processing_fee_account_id
        && let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await?
        && acct.active
    {
        return Ok(acct.id);
    }

    if let Some(existing) = payments::find_processing_fee_account(&mut cx.tx).await? {
        return Ok(existing.id);
    }

    let used_numbers = accounts::list_numbers(&mut cx.tx).await?;
    let number = domain_account::next_available_number(AccountType::Expense, used_numbers.iter().map(String::as_str))
        .map_err(|e| CommandError::refused("processing_fee_account_creation_failed", e.to_string()))?;
    let created = accounts::create(
        &mut cx.tx,
        cx.company_id,
        NewAccount {
            number: &number,
            name: DEFAULT_PROCESSING_FEE_ACCOUNT_NAME,
            account_type: AccountType::Expense,
            sub_type: Some(AccountSubType::OtherExpense),
            normal_balance: NormalBalance::Debit,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_company_id: None,
            faces_owner: false,
        },
        cx.now,
    )
    .await
    .map_err(|e| CommandError::Internal(anyhow::anyhow!(e)))?;

    cx.emit(
        "account.created",
        Some(created.id),
        json!({
            "number": created.number,
            "name": created.name,
            "account_type": created.account_type,
            "sub_type": created.sub_type,
            "source": "stripe_connect.webhook_checkout",
        }),
    )
    .await?;

    Ok(created.id)
}

async fn emit_ignored(
    cx: &mut Cx<'_>,
    event: &StripeWebhookEvent,
    session: &StripeCheckoutSessionEvent,
    reason: &'static str,
    payment_id: Option<Uuid>,
) -> Result<(Value, Vec<QueuedEmail>), CommandError> {
    cx.emit(
        "stripe_connect.webhook_ignored",
        payment_id.or(session.invoice_id),
        json!({
            "event_id": event.id,
            "event_type": event.event_type,
            "session_id": session.id,
            "reason": reason,
            "payment_id": payment_id,
        }),
    )
    .await?;
    Ok((json!({ "ignored": reason, "payment_id": payment_id }), Vec::new()))
}

async fn load_company_name(cx: &mut Cx<'_>) -> Result<String, CommandError> {
    Ok(access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_else(|| "VisiBooks".to_owned()))
}

fn contact_recipients(contact: Option<&contacts::Contact>) -> Vec<String> {
    let Some(c) = contact else {
        return Vec::new();
    };
    mail::resolve_contact_recipients(c.email.as_deref(), &c.email_recipients).unwrap_or_default()
}

async fn owner_and_admin_recipients(cx: &mut Cx<'_>) -> Result<Vec<String>, CommandError> {
    let grants = access::list_grants(&mut cx.tx, cx.company_id).await?;
    let raw: Vec<String> = grants
        .into_iter()
        .filter(|g| matches!(g.role, Role::Owner | Role::Admin))
        .map(|g| g.email)
        .collect();
    Ok(mail::normalize_recipients(&raw).unwrap_or_default())
}

fn into_outbound(rendered: RenderedPaymentEmail) -> OutboundEmail {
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

fn extract_payment_id(value: &Value) -> Result<Uuid, CommandError> {
    value
        .get("payment")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("payment.record did not return payment.id")))
}

async fn dispatch_webhook_emails(state: &AppState, company_id: Uuid, emails: Vec<QueuedEmail>, now: DateTime<Utc>) {
    let cap = mail::daily_email_cap_for_plan(None);
    let sent_date = now.date_naive();

    for item in emails {
        let Ok(mut tx) = state.store.begin(company_id).await else {
            tracing::warn!(company_id = %company_id, payment_id = %item.payment_id, "failed to open tx for payment email");
            continue;
        };

        let cap_attempt = match mail_store::try_consume_daily_cap(&mut tx, company_id, sent_date, cap, now).await {
            Ok(a) => a,
            Err(err) => {
                tx.rollback().await.ok();
                tracing::warn!(error = ?err, company_id = %company_id, "failed checking daily email cap");
                continue;
            }
        };

        if matches!(cap_attempt, CapAttempt::Exceeded { .. }) {
            let _ = mail_store::record_outbox(
                &mut tx,
                company_id,
                NewOutboxEntry {
                    kind: item.email.kind,
                    recipients: &item.email.to,
                    from_address: &item.email.from,
                    subject: &item.email.subject,
                    related_record_type: Some("payment"),
                    related_record_id: Some(item.payment_id),
                    status: OutboxStatus::SkippedDailyCap,
                    error: Some("daily email limit reached"),
                    provider_message_id: None,
                    sent_at: None,
                },
                now,
            )
            .await;
            let _ = tx.commit().await;
            continue;
        }

        match state.mailer.send(&item.email).await {
            Ok(receipt) => {
                let _ = mail_store::record_outbox(
                    &mut tx,
                    company_id,
                    NewOutboxEntry {
                        kind: item.email.kind,
                        recipients: &item.email.to,
                        from_address: &item.email.from,
                        subject: &item.email.subject,
                        related_record_type: Some("payment"),
                        related_record_id: Some(item.payment_id),
                        status: OutboxStatus::Sent,
                        error: None,
                        provider_message_id: Some(&receipt.message_id),
                        sent_at: Some(now),
                    },
                    now,
                )
                .await;
                let _ = tx.commit().await;
            }
            Err(err) => {
                let err_msg = err.to_string();
                let _ = mail_store::refund_daily_cap(&mut tx, company_id, sent_date, now).await;
                let _ = mail_store::record_outbox(
                    &mut tx,
                    company_id,
                    NewOutboxEntry {
                        kind: item.email.kind,
                        recipients: &item.email.to,
                        from_address: &item.email.from,
                        subject: &item.email.subject,
                        related_record_type: Some("payment"),
                        related_record_id: Some(item.payment_id),
                        status: OutboxStatus::Failed,
                        error: Some(&err_msg),
                        provider_message_id: None,
                        sent_at: None,
                    },
                    now,
                )
                .await;
                let _ = tx.commit().await;
                tracing::warn!(
                    company_id = %company_id,
                    payment_id = %item.payment_id,
                    kind = %item.email.kind,
                    error = %err_msg,
                    "failed to send Stripe Connect payment notification email"
                );
            }
        }
    }
}

fn duplicate_ok(event: &StripeWebhookEvent) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "duplicate": true,
            "event_id": event.id,
            "type": event.event_type,
        })),
    )
        .into_response()
}

fn ok_response(event: &StripeWebhookEvent, payment_id: Option<Uuid>, ignored: Option<&str>) -> Response {
    let mut body = json!({
        "ok": true,
        "duplicate": false,
        "event_id": event.id,
        "type": event.event_type,
    });
    if let Some(pid) = payment_id {
        body["payment_id"] = json!(pid);
    }
    if let Some(reason) = ignored {
        body["ignored"] = json!(reason);
    }
    (StatusCode::OK, Json(body)).into_response()
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
    )
        .into_response()
}
