//! Bank deposit matching to customer invoices and bounced deposit returns
//! (`bank_transaction.invoice_candidates`,
//! `bank_transaction.apply_invoice_payment`,
//! `bank_transaction.apply_payment_return`) — issue #76.

use std::collections::{BTreeMap, HashMap};

use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::categorization::{self, ControlAccountPolicy};
use visibooks_domain::invoice_payment_match::{
    self as domain, CandidateRowContext, DEFAULT_MATCH_NOTE, DifferenceHandling, InvoiceCandidateRow,
    InvoicePaymentError, InvoicePaymentTarget, PaymentReturnError,
};
use visibooks_domain::ledger::EntrySource;
use visibooks_domain::payment::{
    self as payment_domain, END_REASON_PAYMENT_RETURNED, MAX_NOTES_CHARS, PaymentMethod, PaymentStatus, ReceiptMode,
};
use visibooks_store::events::ActorKind;
use visibooks_store::invoices::{self, Invoice};
use visibooks_store::payments::{self, NewPayment, NewPaymentApplication, WriteError as PaymentWriteError};
use visibooks_store::{accounts, bank_transactions, clearing as store_clearing, contacts, settings};

use super::{
    CommandError, Cx, bank_transaction as bank_txn_cmd, journal as journal_cmd, parse, payment as payment_cmd,
    period as period_cmd,
};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "bank_transaction.invoice_candidates" => invoice_candidates(cx, parse(input)?).await,
        "bank_transaction.apply_invoice_payment" => apply_invoice_payment(cx, parse(input)?).await,
        "bank_transaction.apply_payment_return" => apply_payment_return(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn invoice_payment_err(e: InvoicePaymentError) -> CommandError {
    match e {
        InvoicePaymentError::NonPositiveAmount => CommandError::Invalid(e.to_string()),
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn return_err(e: PaymentReturnError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn payment_write_err(e: PaymentWriteError) -> CommandError {
    match e {
        PaymentWriteError::DuplicateActiveApplication => CommandError::refused(
            "application_already_exists",
            "payment already has an active application to this invoice",
        ),
        PaymentWriteError::ImmutableApplication => {
            CommandError::conflict_with("application_immutable", e.to_string(), Map::new())
        }
        PaymentWriteError::ExceedsInvoiceTotal => CommandError::refused("EXCEEDS_INVOICE_BALANCE", e.to_string()),
        PaymentWriteError::Db(err) => CommandError::Internal(err),
        other => CommandError::refused("payment_write_error", other.to_string()),
    }
}

/// Returns `Some(contact_id)` if the contact exists and is not archived, else
/// `None` so archived customers paying old open invoices don't trip
/// `categorize_row`'s active-contact guard (matching `clearing.settle`).
async fn active_contact_id_or_none(cx: &mut Cx<'_>, contact_id: Uuid) -> Result<Option<Uuid>, CommandError> {
    Ok(contacts::get_by_id(&mut cx.tx, contact_id)
        .await?
        .filter(|c| c.archived_at.is_none())
        .map(|c| c.id))
}

// ── bank_transaction.invoice_candidates ───────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvoiceCandidatesInput {
    id: Uuid,
    limit: Option<usize>,
}

async fn invoice_candidates(cx: &mut Cx<'_>, input: InvoiceCandidatesInput) -> Result<Value, CommandError> {
    let limit = domain::validate_candidates_limit(input.limit).map_err(|e| CommandError::Invalid(e.to_owned()))?;

    let txn = bank_transactions::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let reasons = domain::check_candidate_row_prerequisites(txn.status, txn.amount_cents);
    let (candidates, groups) = if reasons.is_empty() {
        let open = invoices::list_open_posted_for_matching(&mut cx.tx, &txn.currency, txn.contact_id).await?;
        let domain_rows: Vec<InvoiceCandidateRow> = open
            .into_iter()
            .map(|iwc| InvoiceCandidateRow {
                id: iwc.invoice.id,
                invoice_number: iwc.invoice.invoice_number,
                contact_id: iwc.invoice.contact_id,
                contact_name: iwc.contact_name,
                status: iwc.invoice.status,
                issue_date: iwc.invoice.issue_date,
                due_date: iwc.invoice.due_date,
                currency: iwc.invoice.currency,
                total_cents: iwc.invoice.total_cents,
                amount_paid_cents: iwc.invoice.amount_paid_cents,
                balance_due_cents: iwc.invoice.balance_due_cents,
            })
            .collect();
        let row_ctx = CandidateRowContext {
            status: txn.status,
            posted_on: txn.posted_on,
            amount_cents: txn.amount_cents,
            currency: &txn.currency,
            contact_id: txn.contact_id,
        };
        let singles = domain::rank_invoice_candidates(&row_ctx, &domain_rows, limit);
        let multi = domain::find_invoice_candidate_groups(&row_ctx, &domain_rows);
        (singles, multi)
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(json!({
        "transaction": {
            "id": txn.id,
            "feed_account_id": txn.feed_account_id,
            "posted_on": txn.posted_on,
            "description": txn.description,
            "amount_cents": txn.amount_cents,
            "currency": txn.currency,
            "status": txn.status,
            "contact_id": txn.contact_id,
        },
        "eligible": reasons.is_empty(),
        "reasons": reasons,
        "count": candidates.len(),
        "candidates": candidates,
        "groups": groups,
    }))
}

// ── bank_transaction.apply_invoice_payment ────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInvoiceItemInput {
    invoice_id: Uuid,
    amount_cents: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInvoicePaymentInput {
    id: Uuid,
    applications: Vec<ApplyInvoiceItemInput>,
    difference_handling: Option<DifferenceHandling>,
    write_off_account_id: Option<Uuid>,
    memo: Option<String>,
    notes: Option<String>,
    period_id: Option<Uuid>,
}

async fn apply_invoice_payment(cx: &mut Cx<'_>, input: ApplyInvoicePaymentInput) -> Result<Value, CommandError> {
    if input.applications.is_empty() {
        return Err(invoice_payment_err(InvoicePaymentError::NoApplications));
    }

    let notes = match input.notes.as_deref() {
        Some(raw) => payment_domain::normalize_optional_text(Some(raw), "notes", MAX_NOTES_CHARS)
            .map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => Some(DEFAULT_MATCH_NOTE.to_owned()),
    };

    // Canonical lock order: imported_transactions -> invoices (sorted UUID ASC).
    let row = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let mut invoice_ids: Vec<Uuid> = input.applications.iter().map(|a| a.invoice_id).collect();
    invoice_ids.sort();
    invoice_ids.dedup();
    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &invoice_ids).await?;
    let by_id: HashMap<Uuid, &Invoice> = locked_invoices.iter().map(|i| (i.id, i)).collect();

    let mut missing = Vec::new();
    for item in &input.applications {
        if !by_id.contains_key(&item.invoice_id) {
            missing.push(item.invoice_id.to_string());
        }
    }
    if !missing.is_empty() {
        return Err(CommandError::refused(
            "INVOICE_NOT_FOUND",
            format!("invoice(s) not found: {}", missing.join(", ")),
        ));
    }

    let targets: Vec<InvoicePaymentTarget<'_>> = input
        .applications
        .iter()
        .map(|item| {
            let inv = by_id[&item.invoice_id];
            InvoicePaymentTarget {
                invoice_id: inv.id,
                invoice_number: inv.invoice_number.as_deref(),
                invoice_status: inv.status,
                invoice_contact_id: inv.contact_id,
                invoice_currency: &inv.currency,
                invoice_balance_due: inv.balance_due_cents,
                apply_amount: item.amount_cents,
            }
        })
        .collect();

    let plan = domain::validate_and_plan_invoice_payment(
        row.status,
        row.amount_cents,
        &row.currency,
        &targets,
        input.difference_handling,
        input.write_off_account_id,
    )
    .map_err(invoice_payment_err)?;

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let ar_account = payment_cmd::resolve_ar_account(cx, company_settings.ar_account_id)
        .await?
        .ok_or_else(|| CommandError::refused("ar_account_missing", "No accounts receivable account"))?;

    // Explicitly validate write_off_account_id when writing off a difference so
    // an AR/AP control account can never slip through AllowAccountsReceivable.
    if plan.difference_handling == Some(DifferenceHandling::WriteOff) {
        let wo_id = input.write_off_account_id.expect("validated by domain plan");
        let wo_acct = accounts::get_by_id(&mut cx.tx, wo_id).await?.ok_or_else(|| {
            CommandError::refused("account_not_found", format!("write_off_account_id {wo_id} not found"))
        })?;
        if !wo_acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("write-off account '{}' is inactive", wo_acct.name),
            ));
        }
        if let Some(sub_type) = wo_acct.sub_type
            && categorization::is_ar_or_ap_sub_type(Some(sub_type))
        {
            return Err(CommandError::refused(
                "control_account_not_allowed",
                format!("write_off_account_id cannot be an {sub_type} control account"),
            ));
        }
        if Some(wo_acct.id) == row.feed_account_gl_account_id {
            return Err(CommandError::refused(
                "same_as_feed_account",
                "write_off_account_id cannot be the same as the feed account's GL account",
            ));
        }
    }

    let invoice_numbers: Vec<Option<&str>> = input
        .applications
        .iter()
        .map(|item| by_id[&item.invoice_id].invoice_number.as_deref())
        .collect();
    let default_memo = domain::build_invoice_payment_memo(&invoice_numbers);
    let entry_memo = match input.memo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => m.to_owned(),
        None => default_memo.clone(),
    };

    // 1. Create the confirmed bank_deposit customer payment.
    let received_at = Utc.from_utc_datetime(
        &row.posted_on
            .and_hms_opt(0, 0, 0)
            .expect("midnight is always a valid time"),
    );
    let payment_reference = domain::truncate_payment_reference(row.description.as_deref());
    let created_payment = payments::create(
        &mut cx.tx,
        cx.company_id,
        NewPayment {
            contact_id: plan.contact_id,
            received_at,
            amount_cents: plan.payment_amount_cents,
            currency: &plan.currency,
            method: PaymentMethod::Other,
            status: PaymentStatus::Confirmed,
            receipt_mode: ReceiptMode::BankDeposit,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            gross_amount_cents: None,
            fee_cents: Cents::ZERO,
            fee_account_id: None,
            fee_description: None,
            processor: None,
            processor_id: None,
            originated_from: None,
            external_source: None,
            external_id: None,
        },
        cx.now,
    )
    .await
    .map_err(payment_write_err)?;

    // 2. Apply to every selected invoice and recompute invoice balances.
    let (actor_kind, actor_id) = actor_identity(cx.actor);
    let app_evidence = json!({
        "imported_transaction_id": row.id,
        "source": "bank_transaction.apply_invoice_payment",
    });

    let mut applied_rows = Vec::with_capacity(input.applications.len());
    let mut event_apps = Vec::with_capacity(input.applications.len());
    let mut application_ids = Vec::with_capacity(input.applications.len());
    let mut paid_invoices = Vec::new();

    for item in &input.applications {
        let inv = by_id[&item.invoice_id];
        let balance_before = inv.balance_due_cents;
        let created_app = payments::create_application(
            &mut cx.tx,
            cx.company_id,
            NewPaymentApplication {
                payment_id: created_payment.id,
                invoice_id: inv.id,
                amount_cents: item.amount_cents,
                applied_on: row.posted_on,
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
                evidence: &app_evidence,
            },
            cx.now,
        )
        .await
        .map_err(payment_write_err)?;

        let updated_inv = payment_cmd::recompute_and_save_invoice_balances(cx, inv).await?;
        if balance_before > Cents::ZERO && updated_inv.balance_due_cents == Cents::ZERO {
            paid_invoices.push((
                updated_inv.id,
                updated_inv.external_id.clone(),
                updated_inv.invoice_number.clone(),
                updated_inv.total_cents,
                updated_inv.currency.clone(),
            ));
        }
        application_ids.push(created_app.id);
        applied_rows.push(json!({
            "id": created_app.id,
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "applied_on": row.posted_on,
            "amount_cents": item.amount_cents,
            "balance_before_cents": balance_before,
            "balance_after_cents": updated_inv.balance_due_cents,
        }));
        event_apps.push(json!({
            "application_id": created_app.id,
            "invoice_id": inv.id,
            "amount_cents": item.amount_cents,
            "applied_on": row.posted_on,
        }));
    }

    // 3. Categorize the bank deposit through the ONE categorizer (`categorize_row`).
    let cat_target = match plan.difference_handling {
        None => bank_txn_cmd::CategorizationTarget::Single {
            account_id: ar_account.id,
        },
        Some(DifferenceHandling::Unapplied) => {
            // Post two explicit A/R credit lines: one for the applied invoice
            // total and one for the unapplied customer credit on the payment.
            bank_txn_cmd::CategorizationTarget::Splits(vec![
                bank_txn_cmd::CategorizationSplit {
                    account_id: ar_account.id,
                    amount: plan.applied_cents,
                    memo: Some(default_memo.clone()),
                    segments: Vec::new(),
                },
                bank_txn_cmd::CategorizationSplit {
                    account_id: ar_account.id,
                    amount: plan.unapplied_cents,
                    memo: Some("Unapplied customer credit".to_owned()),
                    segments: Vec::new(),
                },
            ])
        }
        Some(DifferenceHandling::WriteOff) => {
            let wo_id = input.write_off_account_id.expect("validated by domain plan");
            let wo_memo = if plan.write_off_cents > Cents::ZERO {
                "Overpayment write-off"
            } else {
                "Short-payment write-off"
            };
            bank_txn_cmd::CategorizationTarget::Splits(vec![
                bank_txn_cmd::CategorizationSplit {
                    account_id: ar_account.id,
                    amount: plan.applied_cents,
                    memo: Some(default_memo.clone()),
                    segments: Vec::new(),
                },
                bank_txn_cmd::CategorizationSplit {
                    account_id: wo_id,
                    amount: plan.write_off_cents,
                    memo: Some(wo_memo.to_owned()),
                    segments: Vec::new(),
                },
            ])
        }
    };

    let cat_contact_id = active_contact_id_or_none(cx, plan.contact_id).await?;
    let outcome = bank_txn_cmd::categorize_row_with_policy(
        cx,
        &row,
        bank_txn_cmd::Categorization {
            target: cat_target,
            period_id: input.period_id,
            memo: Some(entry_memo),
            contact_id: cat_contact_id,
            segments: Vec::new(),
            source: EntrySource::Import,
            learn_merchant_memory: false,
        },
        bank_txn_cmd::CategorizationLineage {
            actor_kind,
            actor_id,
            mutation_decision_id: cx.mutation_decision_id,
            rule_type: Some("invoice_payment_match".to_owned()),
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: json!({
                "source": "bank_transaction.apply_invoice_payment",
                "payment_id": created_payment.id,
                "invoice_ids": invoice_ids,
                "application_ids": application_ids,
                "difference_cents": plan.difference_cents,
                "difference_handling": plan.difference_handling,
                "write_off_account_id": input.write_off_account_id,
            }),
        },
        ControlAccountPolicy::AllowAccountsReceivable,
    )
    .await?;

    // 4. Emit payment events in the same transaction.
    cx.emit(
        "payment.recorded",
        Some(created_payment.id),
        json!({
            "payment_id": created_payment.id,
            "contact_id": created_payment.contact_id,
            "amount_cents": created_payment.amount_cents,
            "currency": created_payment.currency,
            "method": created_payment.method,
            "status": created_payment.status,
            "receipt_mode": created_payment.receipt_mode,
            "received_at": created_payment.received_at,
            "imported_transaction_id": row.id,
        }),
    )
    .await?;

    let active_applications =
        visibooks_store::webhooks::list_active_payment_applications_for_webhook(&mut cx.tx, created_payment.id).await?;

    cx.emit(
        "payment_applied",
        Some(created_payment.id),
        json!({
            "payment_id": created_payment.id,
            "contact_id": created_payment.contact_id,
            "amount_cents": created_payment.amount_cents,
            "applied_cents": plan.applied_cents,
            "unapplied_cents": plan.unapplied_cents,
            "difference_cents": plan.difference_cents,
            "difference_handling": plan.difference_handling,
            "write_off_cents": plan.write_off_cents,
            "write_off_account_id": input.write_off_account_id,
            "receipt_mode": created_payment.receipt_mode,
            "imported_transaction_id": row.id,
            "journal_entry_id": outcome.journal_entry.id,
            "applications": event_apps,
            "active_applications": active_applications,
        }),
    )
    .await?;

    let paid_contact_name = if paid_invoices.is_empty() {
        None
    } else {
        contacts::get_by_id(&mut cx.tx, created_payment.contact_id)
            .await?
            .map(|c| c.name)
    };
    for (inv_id, inv_ext_id, inv_number, inv_total_cents, inv_currency) in paid_invoices {
        cx.emit(
            "invoice.paid",
            Some(inv_id),
            json!({
                "invoice_id": inv_id,
                "external_id": inv_ext_id,
                "invoice_number": inv_number,
                "payment_id": created_payment.id,
                "originated_from": created_payment.originated_from.as_deref().or(created_payment.external_source.as_deref()),
            }),
        )
        .await?;

        crate::notifications::enqueue_invoice_paid_push_in_tx(
            cx,
            inv_id,
            paid_contact_name.as_deref(),
            inv_total_cents,
            &inv_currency,
        )
        .await?;
    }

    // Outbound `books.payment.applied` and `books.invoice.paid` webhooks are
    // dispatched post-commit from the committed event log (`webhook_worker`).

    let transaction = bank_txn_cmd::serialize_transaction_view(outcome.transaction)?;
    let journal_entry = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    let payment = payment_cmd::serialize_payment_detail(cx, created_payment.id).await?;

    Ok(json!({
        "transaction": transaction,
        "payment": payment,
        "journal_entry": journal_entry,
        "posting": outcome.posting,
        "applications": applied_rows,
        "deposit_cents": plan.deposit_cents,
        "applied_cents": plan.applied_cents,
        "difference_cents": plan.difference_cents,
        "difference_handling": plan.difference_handling,
        "unapplied_cents": plan.unapplied_cents,
        "write_off_cents": plan.write_off_cents,
        "write_off_account_id": input.write_off_account_id,
    }))
}

// ── bank_transaction.apply_payment_return ─────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyPaymentReturnInput {
    id: Uuid,
    payment_id: Uuid,
    memo: Option<String>,
    period_id: Option<Uuid>,
}

async fn apply_payment_return(cx: &mut Cx<'_>, input: ApplyPaymentReturnInput) -> Result<Value, CommandError> {
    // Canonical lock order: imported_transactions -> payments -> invoices (sorted UUID ASC).
    let row = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let payment_row = payments::get_for_update(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    let has_active_refunds = payments::has_active_refunds(&mut cx.tx, payment_row.id).await?;
    let _return_abs = domain::validate_payment_return(
        row.status,
        row.amount_cents,
        &row.currency,
        payment_row.status,
        payment_row.amount_cents,
        payment_row.refunded_cents,
        has_active_refunds,
        &payment_row.currency,
    )
    .map_err(return_err)?;

    // A clearing payment that posted its clearing JE but was never settled in
    // the bank cannot be returned as a bounced bank deposit (doing so would
    // leave the clearing account out of balance).
    if payment_row.receipt_mode == ReceiptMode::Clearing
        && payment_row.journal_entry_id.is_some()
        && store_clearing::find_by_customer_payment(&mut cx.tx, payment_row.id)
            .await?
            .is_none()
    {
        return Err(CommandError::refused(
            "payment_not_settled",
            "clearing payment has not settled against a bank deposit; use payment.void instead",
        ));
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let ar_account = payment_cmd::resolve_ar_account(cx, company_settings.ar_account_id)
        .await?
        .ok_or_else(|| CommandError::refused("ar_account_missing", "No accounts receivable account"))?;

    let active_apps = payments::list_active_applications_for_payment(&mut cx.tx, payment_row.id).await?;
    let mut invoice_ids: Vec<Uuid> = active_apps.iter().map(|a| a.invoice_id).collect();
    invoice_ids.sort();
    invoice_ids.dedup();
    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &invoice_ids).await?;
    let invoices_by_id: BTreeMap<Uuid, Invoice> = locked_invoices.into_iter().map(|i| (i.id, i)).collect();

    // 1. Void every active payment application with reason `payment_returned`,
    //    keeping full history and setting `voided_on` to the return posting date
    //    (clamped >= applied_on) so closed cash-basis periods stay untouched.
    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let mut voided_application_ids = Vec::with_capacity(active_apps.len());
    for app in &active_apps {
        let voided_on = row.posted_on.max(app.applied_on);
        if voided_on != row.posted_on {
            period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;
        }
        if let Some(voided_app) = payments::void_application(
            &mut cx.tx,
            app.id,
            voided_by_kind,
            voided_by_id,
            END_REASON_PAYMENT_RETURNED,
            voided_on,
            cx.now,
        )
        .await
        .map_err(payment_write_err)?
        {
            voided_application_ids.push(voided_app.id);
        }
    }

    // 2. Recompute affected invoice balances from their remaining active applications.
    let mut recomputed_invoices = Vec::with_capacity(invoices_by_id.len());
    for inv in invoices_by_id.values() {
        let updated_inv = payment_cmd::recompute_and_save_invoice_balances(cx, inv).await?;
        recomputed_invoices.push(json!({
            "id": updated_inv.id,
            "invoice_number": updated_inv.invoice_number,
            "total_cents": updated_inv.total_cents,
            "amount_paid_cents": updated_inv.amount_paid_cents,
            "balance_due_cents": updated_inv.balance_due_cents,
        }));
    }

    // 3. Mark the payment void.
    let voided_payment = payments::mark_void(
        &mut cx.tx,
        payment_row.id,
        payment_row.reversal_entry_id,
        payment_row.gl_status,
        cx.now,
    )
    .await
    .map_err(payment_write_err)?
    .ok_or_else(|| CommandError::refused("payment_already_void", "payment is already void"))?;

    // 4. Categorize the negative bank row Dr A/R / Cr bank through `categorize_row`.
    let invoice_numbers: Vec<Option<&str>> = invoices_by_id
        .values()
        .map(|inv| inv.invoice_number.as_deref())
        .collect();
    let default_memo = domain::build_payment_return_memo(&invoice_numbers, voided_payment.payment_reference.as_deref());
    let entry_memo = match input.memo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => m.to_owned(),
        None => default_memo,
    };

    let cat_contact_id = active_contact_id_or_none(cx, voided_payment.contact_id).await?;
    let outcome = bank_txn_cmd::categorize_row_with_policy(
        cx,
        &row,
        bank_txn_cmd::Categorization {
            target: bank_txn_cmd::CategorizationTarget::Single {
                account_id: ar_account.id,
            },
            period_id: input.period_id,
            memo: Some(entry_memo),
            contact_id: cat_contact_id,
            segments: Vec::new(),
            source: EntrySource::Import,
            learn_merchant_memory: false,
        },
        bank_txn_cmd::CategorizationLineage {
            actor_kind: voided_by_kind,
            actor_id: voided_by_id,
            mutation_decision_id: cx.mutation_decision_id,
            rule_type: Some("payment_return_match".to_owned()),
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: json!({
                "source": "bank_transaction.apply_payment_return",
                "payment_id": voided_payment.id,
                "voided_application_ids": voided_application_ids,
                "invoice_ids": invoice_ids,
            }),
        },
        ControlAccountPolicy::AllowAccountsReceivable,
    )
    .await?;

    // 5. Emit `payment_voided` event with reason `"returned"`.
    cx.emit(
        "payment_voided",
        Some(voided_payment.id),
        json!({
            "payment_id": voided_payment.id,
            "contact_id": voided_payment.contact_id,
            "reason": "returned",
            "voided_application_count": voided_application_ids.len(),
            "imported_transaction_id": row.id,
            "journal_entry_id": outcome.journal_entry.id,
        }),
    )
    .await?;

    // Outbound `books.payment.voided` webhooks (with `reason: "returned"`) are
    // dispatched post-commit from the committed event log (`webhook_worker`).

    let transaction = bank_txn_cmd::serialize_transaction_view(outcome.transaction)?;
    let journal_entry = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    let payment = payment_cmd::serialize_payment_detail(cx, voided_payment.id).await?;

    Ok(json!({
        "transaction": transaction,
        "payment": payment,
        "journal_entry": journal_entry,
        "posting": outcome.posting,
        "voided_application_count": voided_application_ids.len(),
        "invoices": recomputed_invoices,
    }))
}
