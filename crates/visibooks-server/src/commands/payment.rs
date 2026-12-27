use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::invoice::InvoiceStatus;
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::payment::{
    self, ApplicationError, ApplicationStatus, ApplicationTarget, END_REASON_PAYMENT_REFUNDED,
    END_REASON_PAYMENT_VOIDED, END_REASON_REFUND_VOIDED, END_REASON_UNAPPLIED, GlStatus, MAX_EXTERNAL_CHARS,
    MAX_FEE_DESCRIPTION_CHARS, MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS, MAX_PROCESSOR_CHARS, MAX_PROCESSOR_ID_CHARS,
    MAX_REASON_CHARS, MAX_REFERENCE_CHARS, PaymentGlInput, PaymentMethod, PaymentStatus, PaymentValidationError,
    ReceiptMode, RefundError, RefundGlInput, RefundStatus, RefundableApplication, UnappliedApplicationRecord,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::events::ActorKind;
use visibooks_store::invoices::{self, Invoice};
use visibooks_store::payments::{
    self, NewPayment, NewPaymentApplication, NewPaymentRefund, Payment, PaymentApplication,
    PaymentApplicationWithInvoice, PaymentFilter, PaymentRefund, UpdatePayment, WriteError,
};
use visibooks_store::{bank_transactions, contacts, credit_notes, journal, periods, settings};

use super::credit_note as credit_note_cmd;
use super::journal as journal_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "payment.list" => list(cx, parse(input)?).await,
        "payment.get" => get(cx, parse(input)?).await,
        "payment.record" => record(cx, parse(input)?).await,
        "payment.update" => update(cx, parse(input)?).await,
        "payment.apply" => apply(cx, parse(input)?).await,
        "payment.unapply" => unapply(cx, parse(input)?).await,
        "payment.void" => void(cx, parse(input)?).await,
        "payment.post_gl" => post_gl(cx, parse(input)?).await,
        "payment.refund" => refund(cx, parse(input)?).await,
        "payment.refund_void" => refund_void(cx, parse(input)?).await,
        "payment.list_page" => list_page(cx, parse(input)?).await,
        "payment.get_by_external_id" => get_by_external_id(cx, parse(input)?).await,
        "payment.record_with_split" => record_with_split(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: PaymentValidationError) -> CommandError {
    match e {
        PaymentValidationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
        PaymentValidationError::MissingFeeAccount => CommandError::refused("fee_account_missing", e.to_string()),
        _ => CommandError::Invalid(e.to_string()),
    }
}

fn app_err(e: ApplicationError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a payment with this external_source and external_id already exists in this company",
        ),
        WriteError::DuplicateProcessorId => CommandError::refused(
            "duplicate_processor_id",
            "a payment with this processor and processor_id already exists in this company",
        ),
        WriteError::DuplicateActiveApplication => CommandError::refused(
            "application_already_exists",
            "payment already has an active application to this invoice",
        ),
        WriteError::ImmutableApplication => {
            CommandError::conflict_with("application_immutable", e.to_string(), Map::new())
        }
        WriteError::ImmutableRefund => CommandError::conflict_with("refund_immutable", e.to_string(), Map::new()),
        WriteError::ExceedsInvoiceTotal => CommandError::refused("EXCEEDS_INVOICE_BALANCE", e.to_string()),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn invoice_write_err(e: invoices::WriteError) -> CommandError {
    match e {
        invoices::WriteError::ImmutableInvoice => CommandError::conflict_with(
            "INVOICE_NOT_POSTED",
            "invoice cannot receive payment balance updates in its current status",
            Map::new(),
        ),
        other => CommandError::Internal(anyhow::anyhow!(other)),
    }
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Parses an ISO-8601 timestamp (`2026-01-20T12:00:00Z`) or calendar date
/// (`2026-01-20`, interpreted as `00:00:00Z` UTC).
fn parse_received_at(raw: &str) -> Result<DateTime<Utc>, CommandError> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        && let Some(ndt) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(Utc.from_utc_datetime(&ndt));
    }
    Err(CommandError::Invalid(format!(
        "received_at must be an RFC3339 timestamp or YYYY-MM-DD date, got {raw:?}"
    )))
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}

// ── Serialization ─────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SerializedApplication {
    id: Uuid,
    payment_id: Uuid,
    invoice_id: Uuid,
    invoice_number: Option<String>,
    amount_cents: Cents,
    applied_on: NaiveDate,
    status: ApplicationStatus,
    created_by_kind: Option<ActorKind>,
    created_by_id: Option<Uuid>,
    voided_at: Option<DateTime<Utc>>,
    voided_on: Option<NaiveDate>,
    voided_by_kind: Option<ActorKind>,
    voided_by_id: Option<Uuid>,
    void_reason: Option<String>,
    mutation_decision_id: Option<Uuid>,
    evidence: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedPaymentSummary {
    id: Uuid,
    contact_id: Uuid,
    contact_name: String,
    received_at: DateTime<Utc>,
    amount_cents: Cents,
    refunded_cents: Cents,
    refundable_cents: Cents,
    applied_cents: Cents,
    unapplied_cents: Cents,
    applied_invoice_numbers: Vec<String>,
    currency: String,
    method: PaymentMethod,
    status: PaymentStatus,
    receipt_mode: ReceiptMode,
    payment_reference: Option<String>,
    notes: Option<String>,
    gross_amount_cents: Option<Cents>,
    fee_cents: Cents,
    fee_account_id: Option<Uuid>,
    fee_description: Option<String>,
    processor: Option<String>,
    processor_id: Option<String>,
    journal_entry_id: Option<Uuid>,
    reversal_entry_id: Option<Uuid>,
    gl_status: Option<GlStatus>,
    gl_error: Option<String>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedPaymentRefund {
    id: Uuid,
    payment_id: Uuid,
    amount_cents: Cents,
    refund_date: NaiveDate,
    reason: Option<String>,
    concession: bool,
    cash_account_id: Uuid,
    journal_entry_id: Uuid,
    credit_note_id: Option<Uuid>,
    unapplied_applications: Vec<UnappliedApplicationRecord>,
    status: RefundStatus,
    reversal_entry_id: Option<Uuid>,
    created_by_kind: Option<ActorKind>,
    created_by_id: Option<Uuid>,
    voided_at: Option<DateTime<Utc>>,
    voided_by_kind: Option<ActorKind>,
    voided_by_id: Option<Uuid>,
    void_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedPaymentDetail {
    #[serde(flatten)]
    summary: SerializedPaymentSummary,
    applications: Vec<SerializedApplication>,
    application_history: Vec<SerializedApplication>,
    refunds: Vec<SerializedPaymentRefund>,
}

fn serialize_refund(r: PaymentRefund) -> SerializedPaymentRefund {
    SerializedPaymentRefund {
        id: r.id,
        payment_id: r.payment_id,
        amount_cents: r.amount_cents,
        refund_date: r.refund_date,
        reason: r.reason,
        concession: r.concession,
        cash_account_id: r.cash_account_id,
        journal_entry_id: r.journal_entry_id,
        credit_note_id: r.credit_note_id,
        unapplied_applications: r.unapplied_applications,
        status: r.status,
        reversal_entry_id: r.reversal_entry_id,
        created_by_kind: r.created_by_kind,
        created_by_id: r.created_by_id,
        voided_at: r.voided_at,
        voided_by_kind: r.voided_by_kind,
        voided_by_id: r.voided_by_id,
        void_reason: r.void_reason,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }
}

fn serialize_application(app: PaymentApplication, invoice_number: Option<String>) -> SerializedApplication {
    SerializedApplication {
        id: app.id,
        payment_id: app.payment_id,
        invoice_id: app.invoice_id,
        invoice_number,
        amount_cents: app.amount_cents,
        applied_on: app.applied_on,
        status: app.status,
        created_by_kind: app.created_by_kind,
        created_by_id: app.created_by_id,
        voided_at: app.voided_at,
        voided_on: app.voided_on,
        voided_by_kind: app.voided_by_kind,
        voided_by_id: app.voided_by_id,
        void_reason: app.void_reason,
        mutation_decision_id: app.mutation_decision_id,
        evidence: app.evidence,
        created_at: app.created_at,
        updated_at: app.updated_at,
    }
}

fn serialize_payment_summary(
    p: Payment,
    contact_name: String,
    active_apps: &[PaymentApplicationWithInvoice],
) -> SerializedPaymentSummary {
    let applied_cents = Cents(active_apps.iter().map(|a| a.application.amount_cents.0).sum());
    let unapplied_cents = payment::net_unapplied_cents(p.amount_cents, p.refunded_cents, applied_cents);
    let refundable_cents = if p.status == PaymentStatus::Void {
        Cents::ZERO
    } else {
        payment::refundable_cents(p.amount_cents, p.refunded_cents)
    };
    let applied_invoice_numbers: Vec<String> = active_apps.iter().filter_map(|a| a.invoice_number.clone()).collect();

    SerializedPaymentSummary {
        id: p.id,
        contact_id: p.contact_id,
        contact_name,
        received_at: p.received_at,
        amount_cents: p.amount_cents,
        refunded_cents: p.refunded_cents,
        refundable_cents,
        applied_cents,
        unapplied_cents,
        applied_invoice_numbers,
        currency: p.currency,
        method: p.method,
        status: p.status,
        receipt_mode: p.receipt_mode,
        payment_reference: p.payment_reference,
        notes: p.notes,
        gross_amount_cents: p.gross_amount_cents,
        fee_cents: p.fee_cents,
        fee_account_id: p.fee_account_id,
        fee_description: p.fee_description,
        processor: p.processor,
        processor_id: p.processor_id,
        journal_entry_id: p.journal_entry_id,
        reversal_entry_id: p.reversal_entry_id,
        gl_status: p.gl_status,
        gl_error: p.gl_error,
        originated_from: p.originated_from,
        external_source: p.external_source,
        external_id: p.external_id,
        created_at: p.created_at,
        updated_at: p.updated_at,
    }
}

pub(crate) async fn serialize_payment_detail(cx: &mut Cx<'_>, payment_id: Uuid) -> Result<Value, CommandError> {
    let detail = load_payment_detail(cx, payment_id).await?;
    serde_json::to_value(detail).map_err(|e| CommandError::Internal(e.into()))
}

async fn load_payment_detail(cx: &mut Cx<'_>, payment_id: Uuid) -> Result<SerializedPaymentDetail, CommandError> {
    let found = payments::get_by_id(&mut cx.tx, payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    let all_apps = payments::list_applications_for_payment(&mut cx.tx, found.payment.id).await?;
    let refunds = payments::list_refunds_for_payment(&mut cx.tx, found.payment.id)
        .await?
        .into_iter()
        .map(serialize_refund)
        .collect();
    let active_refs: Vec<PaymentApplicationWithInvoice> = all_apps
        .iter()
        .filter(|a| a.application.status == ApplicationStatus::Active)
        .cloned()
        .collect();
    let summary = serialize_payment_summary(found.payment, found.contact_name, &active_refs);
    let mut active = Vec::new();
    let mut history = Vec::new();
    for item in all_apps {
        let ser = serialize_application(item.application, item.invoice_number);
        match ser.status {
            ApplicationStatus::Active => active.push(ser),
            ApplicationStatus::Voided => history.push(ser),
        }
    }
    Ok(SerializedPaymentDetail {
        summary,
        applications: active,
        application_history: history,
        refunds,
    })
}

async fn ensure_contact(cx: &mut Cx<'_>, contact_id: Uuid, allow_archived: bool) -> Result<String, CommandError> {
    let Some(contact) = contacts::get_by_id(&mut cx.tx, contact_id).await? else {
        return Err(CommandError::refused("contact_not_found", "contact not found"));
    };
    if !allow_archived && contact.archived_at.is_some() {
        return Err(CommandError::refused(
            "contact_archived",
            format!("contact '{}' is archived", contact.name),
        ));
    }
    Ok(contact.name)
}

async fn ensure_fee_account(cx: &mut Cx<'_>, account_id: Uuid, allow_inactive: bool) -> Result<(), CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, account_id).await? else {
        return Err(CommandError::refused("account_not_found", "fee account not found"));
    };
    if !allow_inactive && !acct.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("fee account '{}' is inactive", acct.name),
        ));
    }
    Ok(())
}

/// Recomputes and persists `amount_paid_cents` and `balance_due_cents` on a
/// locked posted invoice strictly from its active payment and credit
/// applications (never its document totals).
pub(crate) async fn recompute_and_save_invoice_balances(
    cx: &mut Cx<'_>,
    inv: &Invoice,
) -> Result<Invoice, CommandError> {
    let active_payments = payments::active_applied_sum_for_invoice(&mut cx.tx, inv.id).await?;
    let active_credits = credit_notes::active_applied_sum_for_invoice(&mut cx.tx, inv.id).await?;
    let recomputed = payment::recompute_invoice_balances(inv.total_cents, inv.status, active_payments, active_credits)
        .map_err(validation_err)?;
    let updated = invoices::update_payment_balances(
        &mut cx.tx,
        inv.id,
        recomputed.amount_paid_cents,
        recomputed.balance_due_cents,
        cx.now,
    )
    .await
    .map_err(invoice_write_err)?
    .ok_or_else(|| CommandError::conflict_with("INVOICE_NOT_POSTED", "invoice is no longer posted", Map::new()))?;
    Ok(updated)
}

// ── Clearing account & GL posting ─────────────────────────────────────────────

/// Resolves the payment clearing account per the single clearing rule:
/// 1. `company_settings.payment_clearing_account_id` (must be active asset)
/// 2. First active asset account named `"Undeposited%"` (case-insensitive)
/// 3. Otherwise refused with `clearing_account_missing` (never auto-created)
pub(crate) async fn resolve_clearing_account(
    cx: &mut Cx<'_>,
    configured_id: Option<Uuid>,
) -> Result<Account, CommandError> {
    if let Some(id) = configured_id {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
            return Err(CommandError::refused(
                "clearing_account_not_found",
                "configured payment clearing account not found",
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "clearing_account_inactive",
                format!("configured payment clearing account '{}' is inactive", acct.name),
            ));
        }
        return Ok(acct);
    }

    if let Some(undeposited) = payments::find_undeposited_asset_account(&mut cx.tx).await? {
        return Ok(undeposited);
    }

    // No silent account creation (#58 "Don't carry over"): the chart template
    // seeds "Undeposited Funds"; a company without one must configure
    // `payment_clearing_account_id`. Posting records `gl_status = failed` and
    // can be retried with `payment.post_gl` once the setting is in place.
    Err(CommandError::refused(
        "clearing_account_missing",
        "no payment clearing account: set payment_clearing_account_id or add an active asset account named Undeposited Funds",
    ))
}

pub(crate) async fn resolve_ar_account(
    cx: &mut Cx<'_>,
    configured_id: Option<Uuid>,
) -> Result<Option<Account>, CommandError> {
    if let Some(id) = configured_id
        && let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await?
        && acct.active
    {
        return Ok(Some(acct));
    }
    Ok(payments::find_default_ar_account(&mut cx.tx).await?)
}

/// Attempts to post the clearing GL entry for `payment` inside a Postgres
/// savepoint. If posting fails for any business reason (closed period, missing
/// AR account, missing ledger start date, etc.), the savepoint rolls back so
/// no orphan draft entry is left behind, and the failure is durably recorded on
/// the payment (`gl_status = 'failed'`, `gl_error = ...`) so it is surfaced by
/// `applied_payments_reached_the_ledger` and safely retryable via
/// `payment.post_gl`.
async fn post_clearing_gl_in_savepoint(
    cx: &mut Cx<'_>,
    payment_row: &Payment,
    customer_name: &str,
    applied_amount: Cents,
) -> Result<(Payment, Option<Uuid>, Option<String>), CommandError> {
    if payment_row.receipt_mode != ReceiptMode::Clearing
        || payment_row.journal_entry_id.is_some()
        || applied_amount <= Cents::ZERO
    {
        return Ok((
            payment_row.clone(),
            payment_row.journal_entry_id,
            payment_row.gl_error.clone(),
        ));
    }

    let payment_id = payment_row.id;
    let receipt_mode = payment_row.receipt_mode;
    let contact_id = payment_row.contact_id;
    let received_on = payment_row.received_at.date_naive();
    let fee_cents = payment_row.fee_cents;
    let fee_account_id = payment_row.fee_account_id;
    let fee_description = payment_row.fee_description.clone();
    let customer_owned = customer_name.to_owned();

    let attempt = cx
        .in_savepoint("payment_post_gl", |cx| {
            Box::pin(async move {
                let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
                if company_settings.ledger_start_date.is_none() {
                    return Err(CommandError::refused(
                        "ledger_start_date_missing",
                        "opening balances must be saved before posting payment entries",
                    ));
                }

                let ar_account = resolve_ar_account(cx, company_settings.ar_account_id).await?;
                let ar_account_id = ar_account.map(|a| a.id);

                // Check AR before resolving the clearing account so the more
                // fundamental setup gap is reported first.
                if ar_account_id.is_none() {
                    return Err(CommandError::refused(
                        "ar_account_missing",
                        "No accounts receivable account",
                    ));
                }

                let clearing = resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;

                let built = payment::build_payment_gl_entry(&PaymentGlInput {
                    payment_id,
                    receipt_mode,
                    contact_id,
                    customer_name: &customer_owned,
                    received_on,
                    applied_amount,
                    fee_cents,
                    fee_account_id,
                    fee_description: fee_description.as_deref(),
                    clearing_account_id: Some(clearing.id),
                    ar_account_id,
                })
                .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

                let Some(built) = built else {
                    return Ok(None);
                };

                let period = period_cmd::find_or_create_open_period_for_date(cx, built.entry_date).await?;

                let je_lines: Vec<journal_cmd::LineInput> = built
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(idx, l)| journal_cmd::LineInput {
                        account_id: l.account_id,
                        side: l.side,
                        amount: l.amount,
                        memo: Some(l.memo.clone()),
                        contact_id: None,
                        position: Some((idx as i32) + 1),
                        segments: Vec::new(),
                    })
                    .collect();

                let entry_source = if matches!(cx.actor, Actor::System) {
                    EntrySource::Import
                } else {
                    EntrySource::Manual
                };

                let (posted_je, _totals) = journal_cmd::create_and_post_entry_in_tx(
                    cx,
                    journal_cmd::PostEntryParams {
                        period,
                        entry_date: built.entry_date,
                        memo: Some(built.memo),
                        entry_type: EntryType::Standard,
                        source: entry_source,
                        contact_id: Some(built.contact_id),
                        lines: je_lines,
                    },
                )
                .await?;

                Ok(Some(posted_je.id))
            })
        })
        .await;

    match attempt {
        Ok(Some(je_id)) => {
            let updated = payments::record_gl_posted(&mut cx.tx, payment_id, je_id, cx.now)
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("payment"))?;
            cx.emit(
                "payment.gl_posted",
                Some(payment_id),
                json!({
                    "payment_id": payment_id,
                    "journal_entry_id": je_id,
                    "applied_cents": applied_amount,
                }),
            )
            .await?;
            Ok((updated, Some(je_id), None))
        }
        Ok(None) => Ok((payment_row.clone(), payment_row.journal_entry_id, None)),
        Err(CommandError::Internal(err)) => Err(CommandError::Internal(err)),
        Err(err) => {
            let msg = payment::truncate_gl_error(&err.to_string());
            let updated = payments::record_gl_failure(&mut cx.tx, payment_id, &msg, cx.now)
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("payment"))?;
            cx.emit(
                "payment.gl_failed",
                Some(payment_id),
                json!({
                    "payment_id": payment_id,
                    "code": err.code(),
                    "gl_error": msg,
                }),
            )
            .await?;
            Ok((updated, None, Some(msg)))
        }
    }
}

// ── Commands ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    contact_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    status: Option<PaymentStatus>,
    receipt_mode: Option<ReceiptMode>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if let (Some(from), Some(to)) = (input.from, input.to)
        && from > to
    {
        return Err(CommandError::Invalid("from must be on or before to".into()));
    }
    let limit = match input.limit {
        Some(n) if (1..=MAX_LIST_LIMIT).contains(&n) => n,
        Some(_) => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {MAX_LIST_LIMIT}"
            )));
        }
        None => DEFAULT_LIST_LIMIT,
    };

    let rows = payments::list(
        &mut cx.tx,
        PaymentFilter {
            contact_id: input.contact_id,
            from: input.from,
            to: input.to,
            status: input.status,
            receipt_mode: input.receipt_mode,
            limit,
        },
    )
    .await?;

    let ids: Vec<Uuid> = rows.iter().map(|r| r.payment.id).collect();
    let apps = payments::list_active_applications_for_payments(&mut cx.tx, &ids).await?;
    let mut apps_by_payment: HashMap<Uuid, Vec<PaymentApplicationWithInvoice>> = HashMap::new();
    for app in apps {
        apps_by_payment.entry(app.application.payment_id).or_default().push(app);
    }

    let serialized: Vec<SerializedPaymentSummary> = rows
        .into_iter()
        .map(|row| {
            let pid = row.payment.id;
            let active = apps_by_payment.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
            serialize_payment_summary(row.payment, row.contact_name, active)
        })
        .collect();

    Ok(json!({
        "count": serialized.len(),
        "payments": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let detail = load_payment_detail(cx, input.id).await?;
    Ok(json!({ "payment": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    contact_id: Uuid,
    received_at: String,
    amount_cents: Cents,
    currency: Option<String>,
    method: Option<PaymentMethod>,
    status: Option<PaymentStatus>,
    receipt_mode: Option<ReceiptMode>,
    payment_reference: Option<String>,
    notes: Option<String>,
    gross_amount_cents: Option<Cents>,
    #[serde(default)]
    fee_cents: Cents,
    fee_account_id: Option<Uuid>,
    fee_description: Option<String>,
    processor: Option<String>,
    processor_id: Option<String>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
}

async fn record(cx: &mut Cx<'_>, input: RecordInput) -> Result<Value, CommandError> {
    let received_at = parse_received_at(&input.received_at)?;
    let amount_cents = payment::validate_amount(input.amount_cents).map_err(validation_err)?;
    let gross_amount_cents = payment::validate_gross_amount(input.gross_amount_cents).map_err(validation_err)?;
    let currency = payment::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let method = input.method.unwrap_or_default();
    let status = input.status.unwrap_or(PaymentStatus::Confirmed);
    if !matches!(status, PaymentStatus::Pending | PaymentStatus::Confirmed) {
        return Err(CommandError::Invalid(
            "cannot record a payment with status void or refunded; record as pending or confirmed".into(),
        ));
    }
    let receipt_mode = input.receipt_mode.unwrap_or_default();
    let fee_cents = payment::validate_fee(amount_cents, input.fee_cents, input.fee_account_id, receipt_mode)
        .map_err(validation_err)?;

    let payment_reference = payment::normalize_optional_text(
        input.payment_reference.as_deref(),
        "payment_reference",
        MAX_REFERENCE_CHARS,
    )
    .map_err(validation_err)?;
    let notes =
        payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?;
    let fee_description = payment::normalize_optional_text(
        input.fee_description.as_deref(),
        "fee_description",
        MAX_FEE_DESCRIPTION_CHARS,
    )
    .map_err(validation_err)?;
    let processor = payment::normalize_optional_text(input.processor.as_deref(), "processor", MAX_PROCESSOR_CHARS)
        .map_err(validation_err)?;
    let processor_id =
        payment::normalize_optional_text(input.processor_id.as_deref(), "processor_id", MAX_PROCESSOR_ID_CHARS)
            .map_err(validation_err)?;
    let originated_from = payment::normalize_optional_text(
        input.originated_from.as_deref(),
        "originated_from",
        MAX_ORIGINATED_FROM_CHARS,
    )
    .map_err(validation_err)?;
    let external_source =
        payment::normalize_optional_text(input.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?;
    let external_id = payment::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    let _contact_name = ensure_contact(cx, input.contact_id, false).await?;
    if let Some(fee_acct_id) = input.fee_account_id {
        ensure_fee_account(cx, fee_acct_id, false).await?;
    }

    let created = payments::create(
        &mut cx.tx,
        cx.company_id,
        NewPayment {
            contact_id: input.contact_id,
            received_at,
            amount_cents,
            currency: &currency,
            method,
            status,
            receipt_mode,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            gross_amount_cents,
            fee_cents,
            fee_account_id: input.fee_account_id,
            fee_description: fee_description.as_deref(),
            processor: processor.as_deref(),
            processor_id: processor_id.as_deref(),
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    // Outbound `books.payment.created` webhooks are dispatched post-commit from
    // this committed `payment.recorded` event row (`webhook_worker`).
    cx.emit(
        "payment.recorded",
        Some(created.id),
        json!({
            "payment_id": created.id,
            "contact_id": created.contact_id,
            "amount_cents": created.amount_cents,
            "currency": created.currency,
            "method": created.method,
            "status": created.status,
            "receipt_mode": created.receipt_mode,
            "received_at": created.received_at,
            "external_source": created.external_source,
            "external_id": created.external_id,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, created.id).await?;
    Ok(json!({ "payment": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    received_at: Option<String>,
    amount_cents: Option<Cents>,
    currency: Option<String>,
    method: Option<PaymentMethod>,
    status: Option<PaymentStatus>,
    receipt_mode: Option<ReceiptMode>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    payment_reference: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    gross_amount_cents: Option<Option<Cents>>,
    fee_cents: Option<Cents>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    fee_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    fee_description: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    processor: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    processor_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    originated_from: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    if before.status == PaymentStatus::Void {
        return Err(CommandError::conflict_with(
            "payment_void",
            "void payments cannot be updated",
            Map::new(),
        ));
    }

    let active_applied = payments::active_applied_sum_for_payment(&mut cx.tx, before.id).await?;
    let has_apps = active_applied > Cents::ZERO;
    let has_gl = before.journal_entry_id.is_some();

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let received_at = match input.received_at {
        Some(ref raw) => parse_received_at(raw)?,
        None => before.received_at,
    };
    let amount_cents = match input.amount_cents {
        Some(a) => payment::validate_amount(a).map_err(validation_err)?,
        None => before.amount_cents,
    };
    let currency = match input.currency {
        Some(ref raw) => payment::normalize_currency(Some(raw)).map_err(validation_err)?,
        None => before.currency.clone(),
    };
    let method = input.method.unwrap_or(before.method);
    let status = input.status.unwrap_or(before.status);
    if status == PaymentStatus::Void {
        return Err(CommandError::refused(
            "use_payment_void",
            "use payment.void to void a payment",
        ));
    }
    if status.has_refunds() && status != before.status {
        return Err(CommandError::refused(
            "use_payment_refund",
            "use payment.refund to refund a payment",
        ));
    }
    let receipt_mode = input.receipt_mode.unwrap_or(before.receipt_mode);
    let gross_amount_cents = match input.gross_amount_cents {
        Some(g) => payment::validate_gross_amount(g).map_err(validation_err)?,
        None => before.gross_amount_cents,
    };
    let fee_account_id = input.fee_account_id.unwrap_or(before.fee_account_id);
    let fee_cents = payment::validate_fee(
        amount_cents,
        input.fee_cents.unwrap_or(before.fee_cents),
        fee_account_id,
        receipt_mode,
    )
    .map_err(validation_err)?;

    let payment_reference = match input.payment_reference {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "payment_reference", MAX_REFERENCE_CHARS)
            .map_err(validation_err)?,
        None => before.payment_reference.clone(),
    };
    let notes = match input.notes {
        Some(raw) => {
            payment::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?
        }
        None => before.notes.clone(),
    };
    let fee_description = match input.fee_description {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "fee_description", MAX_FEE_DESCRIPTION_CHARS)
            .map_err(validation_err)?,
        None => before.fee_description.clone(),
    };
    let processor = match input.processor {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "processor", MAX_PROCESSOR_CHARS)
            .map_err(validation_err)?,
        None => before.processor.clone(),
    };
    let processor_id = match input.processor_id {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "processor_id", MAX_PROCESSOR_ID_CHARS)
            .map_err(validation_err)?,
        None => before.processor_id.clone(),
    };
    let originated_from = match input.originated_from {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "originated_from", MAX_ORIGINATED_FROM_CHARS)
            .map_err(validation_err)?,
        None => before.originated_from.clone(),
    };
    let external_source = match input.external_source {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => payment::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    let financial_changed = contact_id != before.contact_id
        || received_at != before.received_at
        || amount_cents != before.amount_cents
        || currency != before.currency
        || receipt_mode != before.receipt_mode
        || fee_cents != before.fee_cents
        || fee_account_id != before.fee_account_id
        || status != before.status;

    if (before.status.has_refunds() || before.refunded_cents > Cents::ZERO) && financial_changed {
        return Err(CommandError::refused(
            "payment_refunded",
            "cannot modify financial fields after the payment has been refunded",
        ));
    }

    if has_gl && financial_changed {
        return Err(CommandError::refused(
            "payment_gl_posted",
            "cannot modify financial fields after the payment's journal entry has posted; void the payment instead",
        ));
    }

    if has_apps {
        if contact_id != before.contact_id {
            return Err(CommandError::refused(
                "payment_has_applications",
                "cannot change contact_id while active applications exist",
            ));
        }
        if receipt_mode != before.receipt_mode {
            return Err(CommandError::refused(
                "payment_has_applications",
                "cannot change receipt_mode while active applications exist",
            ));
        }
        if status == PaymentStatus::Pending {
            return Err(CommandError::refused(
                "payment_has_applications",
                "cannot revert a payment with active applications to pending",
            ));
        }
        if amount_cents < active_applied {
            return Err(CommandError::refused(
                "amount_below_applied",
                format!(
                    "payment amount ({amount_cents}) cannot be less than already applied amount ({active_applied})"
                ),
            ));
        }
    }

    if contact_id != before.contact_id {
        ensure_contact(cx, contact_id, false).await?;
    }
    if let Some(acct_id) = fee_account_id
        && fee_account_id != before.fee_account_id
    {
        ensure_fee_account(cx, acct_id, false).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "contact_id", &before.contact_id, &contact_id);
    record_change(&mut changes, "received_at", &before.received_at, &received_at);
    record_change(&mut changes, "amount_cents", &before.amount_cents, &amount_cents);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(&mut changes, "method", &before.method, &method);
    record_change(&mut changes, "status", &before.status, &status);
    record_change(&mut changes, "receipt_mode", &before.receipt_mode, &receipt_mode);
    record_change(
        &mut changes,
        "payment_reference",
        &before.payment_reference,
        &payment_reference,
    );
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(
        &mut changes,
        "gross_amount_cents",
        &before.gross_amount_cents,
        &gross_amount_cents,
    );
    record_change(&mut changes, "fee_cents", &before.fee_cents, &fee_cents);
    record_change(&mut changes, "fee_account_id", &before.fee_account_id, &fee_account_id);
    record_change(
        &mut changes,
        "fee_description",
        &before.fee_description,
        &fee_description,
    );
    record_change(&mut changes, "processor", &before.processor, &processor);
    record_change(&mut changes, "processor_id", &before.processor_id, &processor_id);
    record_change(
        &mut changes,
        "originated_from",
        &before.originated_from,
        &originated_from,
    );
    record_change(
        &mut changes,
        "external_source",
        &before.external_source,
        &external_source,
    );
    record_change(&mut changes, "external_id", &before.external_id, &external_id);

    if changes.is_empty() {
        return Err(CommandError::NoChange("payment.update"));
    }

    let updated = payments::update(
        &mut cx.tx,
        before.id,
        UpdatePayment {
            contact_id,
            received_at,
            amount_cents,
            currency: &currency,
            method,
            status,
            receipt_mode,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            gross_amount_cents,
            fee_cents,
            fee_account_id,
            fee_description: fee_description.as_deref(),
            processor: processor.as_deref(),
            processor_id: processor_id.as_deref(),
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("payment_void", "payment is void", Map::new()))?;

    cx.emit(
        "payment.updated",
        Some(updated.id),
        json!({ "payment_id": updated.id, "changes": changes }),
    )
    .await?;

    let detail = load_payment_detail(cx, updated.id).await?;
    Ok(json!({ "payment": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyItemInput {
    invoice_id: Uuid,
    amount_cents: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInput {
    payment_id: Option<Uuid>,
    applications: Vec<ApplyItemInput>,
    applied_on: Option<NaiveDate>,
    // Fields permitted ONLY when recording a new payment atomically (`payment_id: None`).
    contact_id: Option<Uuid>,
    received_at: Option<String>,
    amount_cents: Option<Cents>,
    currency: Option<String>,
    method: Option<PaymentMethod>,
    receipt_mode: Option<ReceiptMode>,
    payment_reference: Option<String>,
    notes: Option<String>,
    gross_amount_cents: Option<Cents>,
    fee_cents: Option<Cents>,
    fee_account_id: Option<Uuid>,
    fee_description: Option<String>,
    processor: Option<String>,
    processor_id: Option<String>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    // Optional lineage/evidence fields.
    imported_transaction_id: Option<Uuid>,
    evidence: Option<Value>,
}

impl ApplyInput {
    fn has_record_only_fields(&self) -> bool {
        self.contact_id.is_some()
            || self.received_at.is_some()
            || self.amount_cents.is_some()
            || self.currency.is_some()
            || self.method.is_some()
            || self.receipt_mode.is_some()
            || self.payment_reference.is_some()
            || self.notes.is_some()
            || self.gross_amount_cents.is_some()
            || self.fee_cents.is_some()
            || self.fee_account_id.is_some()
            || self.fee_description.is_some()
            || self.processor.is_some()
            || self.processor_id.is_some()
            || self.originated_from.is_some()
            || self.external_source.is_some()
            || self.external_id.is_some()
    }
}

async fn apply(cx: &mut Cx<'_>, input: ApplyInput) -> Result<Value, CommandError> {
    if input.applications.is_empty() {
        return Err(app_err(ApplicationError::NoApplications));
    }

    if input.payment_id.is_some() && input.has_record_only_fields() {
        return Err(CommandError::Invalid(
            "cannot combine payment_id with new-payment fields (receipt_mode and payment attributes belong to the payment record)".into(),
        ));
    }

    // Check for duplicate invoice IDs in the request up front.
    let mut unique_ids = Vec::with_capacity(input.applications.len());
    let mut seen_req = HashSet::with_capacity(input.applications.len());
    for item in &input.applications {
        if !seen_req.insert(item.invoice_id) {
            return Err(app_err(ApplicationError::DuplicateInvoice {
                invoice_id: item.invoice_id,
            }));
        }
        if item.amount_cents <= Cents::ZERO {
            return Err(app_err(ApplicationError::NonPositiveAmount));
        }
        unique_ids.push(item.invoice_id);
    }
    unique_ids.sort();

    // Build evidence object once (merged with imported_transaction_id if provided).
    let mut evidence_map = match input.evidence {
        Some(Value::Object(m)) => m,
        Some(_) => return Err(CommandError::Invalid("evidence must be a JSON object".into())),
        None => Map::new(),
    };
    if let Some(txn_id) = input.imported_transaction_id {
        evidence_map.insert("imported_transaction_id".to_owned(), json!(txn_id));
    }
    if matches!(cx.actor, Actor::Agent { .. }) && !evidence_map.contains_key("source") {
        evidence_map.insert("source".to_owned(), json!("agent.apply_customer_payment"));
    }
    let evidence = Value::Object(evidence_map);

    // Lock payment FIRST (when applying an existing payment), then invoices in
    // deterministic UUID ascending order to prevent deadlocks.
    let (payment_row, locked_invoices, already_applied, existing_active_invoice_ids, created_new_payment) =
        if let Some(payment_id) = input.payment_id {
            let payment_row = payments::get_for_update(&mut cx.tx, payment_id)
                .await?
                .ok_or(CommandError::NotFound("payment"))?;

            let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &unique_ids).await?;
            let existing_apps = payments::list_active_applications_for_payment(&mut cx.tx, payment_row.id).await?;
            let already_applied = Cents(existing_apps.iter().map(|a| a.amount_cents.0).sum());
            let existing_ids: HashSet<Uuid> = existing_apps.into_iter().map(|a| a.invoice_id).collect();

            (payment_row, locked_invoices, already_applied, existing_ids, false)
        } else {
            // Atomic record-and-apply: lock & validate invoices BEFORE inserting
            // the payment so no half-made payment ever exists.
            let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &unique_ids).await?;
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

            // Validate posted status and single customer before deriving contact_id.
            let mut customers: HashSet<Uuid> = HashSet::new();
            for item in &input.applications {
                let inv = by_id[&item.invoice_id];
                if inv.status != visibooks_domain::invoice::InvoiceStatus::Posted {
                    return Err(app_err(ApplicationError::InvoiceNotPosted {
                        invoice_id: inv.id,
                        status: inv.status,
                    }));
                }
                customers.insert(inv.contact_id);
            }
            if customers.len() > 1 {
                return Err(app_err(ApplicationError::MixedCustomers));
            }
            let inferred_contact_id = *customers.iter().next().expect("non-empty applications");
            let contact_id = match input.contact_id {
                Some(cid) if cid != inferred_contact_id => return Err(app_err(ApplicationError::MixedCustomers)),
                Some(cid) => cid,
                None => inferred_contact_id,
            };

            let mut requested_sum = Cents::ZERO;
            for item in &input.applications {
                requested_sum = requested_sum
                    .checked_add(item.amount_cents)
                    .ok_or_else(|| app_err(ApplicationError::Overflow))?;
            }
            let amount_cents = match input.amount_cents {
                Some(a) => payment::validate_amount(a).map_err(validation_err)?,
                None => requested_sum,
            };

            // Validate the application batch up front before creating the payment.
            let targets: Vec<ApplicationTarget> = input
                .applications
                .iter()
                .map(|item| {
                    let inv = by_id[&item.invoice_id];
                    ApplicationTarget {
                        invoice_id: inv.id,
                        amount: item.amount_cents,
                        invoice_status: inv.status,
                        invoice_contact_id: inv.contact_id,
                        invoice_balance_due: inv.balance_due_cents,
                    }
                })
                .collect();
            let empty_set = HashSet::new();
            payment::validate_application_batch(
                PaymentStatus::Confirmed,
                contact_id,
                amount_cents,
                Cents::ZERO,
                &empty_set,
                &targets,
            )
            .map_err(app_err)?;

            let received_at = match input.received_at {
                Some(ref raw) => parse_received_at(raw)?,
                None => cx.now,
            };
            let currency = payment::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
            let method = input.method.unwrap_or_default();
            let receipt_mode = input.receipt_mode.unwrap_or_default();
            let gross_amount_cents =
                payment::validate_gross_amount(input.gross_amount_cents).map_err(validation_err)?;
            let fee_cents = payment::validate_fee(
                amount_cents,
                input.fee_cents.unwrap_or(Cents::ZERO),
                input.fee_account_id,
                receipt_mode,
            )
            .map_err(validation_err)?;
            let payment_reference = payment::normalize_optional_text(
                input.payment_reference.as_deref(),
                "payment_reference",
                MAX_REFERENCE_CHARS,
            )
            .map_err(validation_err)?;
            let notes = payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
                .map_err(validation_err)?;
            let fee_description = payment::normalize_optional_text(
                input.fee_description.as_deref(),
                "fee_description",
                MAX_FEE_DESCRIPTION_CHARS,
            )
            .map_err(validation_err)?;
            let processor =
                payment::normalize_optional_text(input.processor.as_deref(), "processor", MAX_PROCESSOR_CHARS)
                    .map_err(validation_err)?;
            let processor_id =
                payment::normalize_optional_text(input.processor_id.as_deref(), "processor_id", MAX_PROCESSOR_ID_CHARS)
                    .map_err(validation_err)?;
            let originated_from = payment::normalize_optional_text(
                input.originated_from.as_deref(),
                "originated_from",
                MAX_ORIGINATED_FROM_CHARS,
            )
            .map_err(validation_err)?;
            let external_source = payment::normalize_optional_text(
                input.external_source.as_deref(),
                "external_source",
                MAX_EXTERNAL_CHARS,
            )
            .map_err(validation_err)?;
            let external_id =
                payment::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
                    .map_err(validation_err)?;

            if let Some(fee_acct_id) = input.fee_account_id {
                ensure_fee_account(cx, fee_acct_id, false).await?;
            }

            let created = payments::create(
                &mut cx.tx,
                cx.company_id,
                NewPayment {
                    contact_id,
                    received_at,
                    amount_cents,
                    currency: &currency,
                    method,
                    status: PaymentStatus::Confirmed,
                    receipt_mode,
                    payment_reference: payment_reference.as_deref(),
                    notes: notes.as_deref(),
                    gross_amount_cents,
                    fee_cents,
                    fee_account_id: input.fee_account_id,
                    fee_description: fee_description.as_deref(),
                    processor: processor.as_deref(),
                    processor_id: processor_id.as_deref(),
                    originated_from: originated_from.as_deref(),
                    external_source: external_source.as_deref(),
                    external_id: external_id.as_deref(),
                },
                cx.now,
            )
            .await
            .map_err(write_err)?;

            (created, locked_invoices, Cents::ZERO, empty_set, true)
        };

    // Index locked invoices and ensure every requested invoice was found.
    let invoice_by_id: HashMap<Uuid, &Invoice> = locked_invoices.iter().map(|i| (i.id, i)).collect();
    let mut missing = Vec::new();
    for item in &input.applications {
        if !invoice_by_id.contains_key(&item.invoice_id) {
            missing.push(item.invoice_id.to_string());
        }
    }
    if !missing.is_empty() {
        return Err(CommandError::refused(
            "INVOICE_NOT_FOUND",
            format!("invoice(s) not found: {}", missing.join(", ")),
        ));
    }

    let targets: Vec<ApplicationTarget> = input
        .applications
        .iter()
        .map(|item| {
            let inv = invoice_by_id[&item.invoice_id];
            ApplicationTarget {
                invoice_id: inv.id,
                amount: item.amount_cents,
                invoice_status: inv.status,
                invoice_contact_id: inv.contact_id,
                invoice_balance_due: inv.balance_due_cents,
            }
        })
        .collect();

    // A clearing payment posts ONE entry for what was applied at the time.
    // Applying more afterwards would relieve the invoices without moving A/R
    // in the ledger, so refuse it (as `unapply` already does); void and
    // re-record the payment instead.
    if payment_row.receipt_mode == ReceiptMode::Clearing && payment_row.journal_entry_id.is_some() {
        return Err(CommandError::refused(
            "payment_already_posted",
            "this clearing payment has already posted its ledger entry; void the payment and record it again to change its applications",
        ));
    }

    let batch_applied = payment::validate_application_batch(
        payment_row.status,
        payment_row.contact_id,
        payment_row.amount_cents,
        already_applied,
        &existing_active_invoice_ids,
        &targets,
    )
    .map_err(app_err)?;

    let applied_on = input.applied_on.unwrap_or_else(|| payment_row.received_at.date_naive());
    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let mut applied_rows = Vec::with_capacity(input.applications.len());
    let mut invoices_without_ledger_entry = 0usize;
    let mut event_apps = Vec::with_capacity(input.applications.len());
    let mut paid_invoices = Vec::new();

    for item in &input.applications {
        let inv = invoice_by_id[&item.invoice_id];
        let balance_before = inv.balance_due_cents;
        let gl_recorded = inv.journal_entry_id.is_some();
        if !gl_recorded {
            invoices_without_ledger_entry += 1;
        }

        let created_app = payments::create_application(
            &mut cx.tx,
            cx.company_id,
            NewPaymentApplication {
                payment_id: payment_row.id,
                invoice_id: inv.id,
                amount_cents: item.amount_cents,
                applied_on,
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
                evidence: &evidence,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        let updated_inv = recompute_and_save_invoice_balances(cx, inv).await?;
        let balance_after = updated_inv.balance_due_cents;

        if balance_before > Cents::ZERO && balance_after == Cents::ZERO {
            paid_invoices.push((
                updated_inv.id,
                updated_inv.external_id.clone(),
                updated_inv.invoice_number.clone(),
                updated_inv.total_cents,
                updated_inv.currency.clone(),
            ));
        }

        // Mobile push ("invoice_paid") is enqueued below for each invoice whose
        // balance just reached zero; outbound `books.invoice.paid` webhooks are
        // dispatched post-commit from the `invoice.paid` event-log row.

        let warning = if !gl_recorded {
            Some("applying closes it but the control account will not move")
        } else {
            None
        };

        applied_rows.push(json!({
            "id": created_app.id,
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "issue_date": inv.issue_date,
            "applied_on": applied_on,
            "total_cents": inv.total_cents,
            "total_minor": inv.total_cents,
            "balance_before_cents": balance_before,
            "balance_before_minor": balance_before,
            "applying_cents": item.amount_cents,
            "applying_minor": item.amount_cents,
            "balance_after_cents": balance_after,
            "balance_after_minor": balance_after,
            "over_applies": false,
            "gl_recorded": gl_recorded,
            "warning": warning,
        }));

        event_apps.push(json!({
            "application_id": created_app.id,
            "invoice_id": inv.id,
            "amount_cents": item.amount_cents,
            "applied_on": applied_on,
        }));
    }

    if created_new_payment {
        cx.emit(
            "payment.recorded",
            Some(payment_row.id),
            json!({
                "payment_id": payment_row.id,
                "contact_id": payment_row.contact_id,
                "amount_cents": payment_row.amount_cents,
                "currency": payment_row.currency,
                "method": payment_row.method,
                "status": payment_row.status,
                "receipt_mode": payment_row.receipt_mode,
                "received_at": payment_row.received_at,
            }),
        )
        .await?;
    }

    let active_applications =
        visibooks_store::webhooks::list_active_payment_applications_for_webhook(&mut cx.tx, payment_row.id).await?;

    cx.emit(
        "payment_applied",
        Some(payment_row.id),
        json!({
            "payment_id": payment_row.id,
            "contact_id": payment_row.contact_id,
            "amount_cents": payment_row.amount_cents,
            "applied_cents": batch_applied,
            "receipt_mode": payment_row.receipt_mode,
            "imported_transaction_id": input.imported_transaction_id,
            "applications": event_apps,
            "active_applications": active_applications,
        }),
    )
    .await?;

    // GL posting is strictly a property of the payment (`receipt_mode`),
    // never of which caller invoked apply.
    let contact_name = contacts::get_by_id(&mut cx.tx, payment_row.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();

    for (inv_id, inv_ext_id, inv_number, inv_total_cents, inv_currency) in paid_invoices {
        cx.emit(
            "invoice.paid",
            Some(inv_id),
            json!({
                "invoice_id": inv_id,
                "external_id": inv_ext_id,
                "invoice_number": inv_number,
                "payment_id": payment_row.id,
                "originated_from": payment_row.originated_from.as_deref().or(payment_row.external_source.as_deref()),
            }),
        )
        .await?;

        crate::notifications::enqueue_invoice_paid_push_in_tx(
            cx,
            inv_id,
            Some(contact_name.as_str()),
            inv_total_cents,
            &inv_currency,
        )
        .await?;
    }

    let total_active_applied = already_applied
        .checked_add(batch_applied)
        .ok_or_else(|| app_err(ApplicationError::Overflow))?;
    let (final_payment, journal_entry_id, gl_error) =
        post_clearing_gl_in_savepoint(cx, &payment_row, &contact_name, total_active_applied).await?;

    // Outbound `books.payment.applied` and `books.invoice.paid` webhooks are
    // dispatched post-commit from the committed event log (`webhook_worker`).

    let detail = load_payment_detail(cx, final_payment.id).await?;
    let unapplied_after = payment::unapplied_cents(final_payment.amount_cents, total_active_applied);

    Ok(json!({
        "dry_run": cx.preview,
        "payment_id": final_payment.id,
        "payment": detail,
        "contact_id": final_payment.contact_id,
        "received_at": final_payment.received_at,
        "amount_cents": final_payment.amount_cents,
        "amount_minor": final_payment.amount_cents,
        "applied_cents": batch_applied,
        "applied_minor": batch_applied,
        "unapplied_cents": unapplied_after,
        "unapplied_minor": unapplied_after,
        "receipt_mode": final_payment.receipt_mode,
        "posts_to_ledger": final_payment.receipt_mode.posts_to_ledger(),
        "invoices_without_ledger_entry": invoices_without_ledger_entry,
        "applications": applied_rows,
        "journal_entry_id": journal_entry_id,
        "gl_status": final_payment.gl_status,
        "gl_error": gl_error,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnapplyInput {
    application_id: Uuid,
    reason: Option<String>,
}

async fn unapply(cx: &mut Cx<'_>, input: UnapplyInput) -> Result<Value, CommandError> {
    let reason = payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| END_REASON_UNAPPLIED.to_owned());

    let app = payments::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("payment_application"))?;

    // Canonical lock order: payment first, then invoice.
    let payment_row = payments::get_for_update(&mut cx.tx, app.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    let invoice_row = invoices::get_for_update(&mut cx.tx, app.invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if payment_row.status == PaymentStatus::Void {
        return Err(CommandError::conflict_with(
            "payment_void",
            "cannot unapply from a void payment",
            Map::new(),
        ));
    }

    if payment_row.status.has_refunds() || payment_row.refunded_cents > Cents::ZERO {
        return Err(CommandError::refused(
            "payment_refunded",
            "cannot manually unapply from a refunded payment",
        ));
    }

    // Re-read after locking payment so concurrent unapply cannot double-void.
    let fresh_app = payments::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("payment_application"))?;
    if fresh_app.status != ApplicationStatus::Active {
        return Err(CommandError::conflict_with(
            "application_already_voided",
            "payment application is already voided",
            Map::new(),
        ));
    }

    if payment_row.journal_entry_id.is_some() {
        return Err(CommandError::refused(
            "payment_gl_posted",
            "cannot unapply from a payment with a posted journal entry; void the payment to reverse its ledger entry",
        ));
    }

    let voided_on = cx.now.date_naive().max(fresh_app.applied_on);
    period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;

    let (voided_app, updated_invoice) =
        void_application_and_recompute_invoice(cx, fresh_app.id, &invoice_row, &reason, voided_on).await?;

    // If a clearing payment's GL had failed and no active applications remain,
    // clear the failure marker so the invariant check stops flagging it.
    let remaining_applied = payments::active_applied_sum_for_payment(&mut cx.tx, payment_row.id).await?;
    if remaining_applied == Cents::ZERO && payment_row.gl_status == Some(GlStatus::Failed) {
        payments::clear_gl_failure(&mut cx.tx, payment_row.id, cx.now)
            .await
            .map_err(write_err)?;
    }

    cx.emit(
        "payment.unapplied",
        Some(payment_row.id),
        json!({
            "payment_id": payment_row.id,
            "application_id": voided_app.id,
            "invoice_id": updated_invoice.id,
            "amount_cents": voided_app.amount_cents,
            "reason": reason,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, payment_row.id).await?;
    Ok(json!({
        "payment": detail,
        "voided_application": serialize_application(voided_app, updated_invoice.invoice_number.clone()),
        "invoice": {
            "id": updated_invoice.id,
            "invoice_number": updated_invoice.invoice_number,
            "total_cents": updated_invoice.total_cents,
            "amount_paid_cents": updated_invoice.amount_paid_cents,
            "balance_due_cents": updated_invoice.balance_due_cents,
        },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidInput {
    id: Uuid,
    reason: Option<String>,
    reversal_date: Option<NaiveDate>,
}

async fn void(cx: &mut Cx<'_>, input: VoidInput) -> Result<Value, CommandError> {
    let audit_reason = payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| "voided".to_owned());

    let before = payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    if before.status.has_refunds()
        || before.refunded_cents > Cents::ZERO
        || payments::has_active_refunds(&mut cx.tx, before.id).await?
    {
        return Err(CommandError::refused(
            "payment_refunded",
            "cannot void a payment that has refunds; void its refunds first",
        ));
    }

    if !before.status.can_void() {
        return Err(CommandError::conflict_with(
            "payment_already_void",
            "payment is already void",
            Map::new(),
        ));
    }

    // A payment already settled against a bank deposit cannot be voided on its
    // own: reversing its entry would leave the deposit's clearing credit with
    // nothing to offset. Unlink the bank row first (that releases the
    // settlement), then void.
    if visibooks_store::clearing::find_by_customer_payment(&mut cx.tx, before.id)
        .await?
        .is_some()
    {
        return Err(CommandError::refused(
            "payment_settled",
            "payment is settled against a bank deposit; unlink that bank transaction first",
        ));
    }

    let active_apps = payments::list_active_applications_for_payment(&mut cx.tx, before.id).await?;
    let mut invoice_ids: Vec<Uuid> = active_apps.iter().map(|a| a.invoice_id).collect();
    invoice_ids.sort();
    invoice_ids.dedup();
    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &invoice_ids).await?;
    let invoices_by_id: BTreeMap<Uuid, Invoice> = locked_invoices.into_iter().map(|i| (i.id, i)).collect();

    // Reverse any posted clearing journal entry through the canonical journal
    // reversal code and the single period rule.
    let mut reversal_entry_id = before.reversal_entry_id;
    let mut reversal_date_used: Option<NaiveDate> = None;
    if let Some(je_id) = before.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
    {
        match je.status {
            EntryStatus::Posted if je.reversed_by_id.is_none() => {
                let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or(CommandError::NotFound("period"))?;
                if orig_period.status.accepts_edits() && input.reversal_date.is_none() {
                    let (_updated_orig, rev) = journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
                    reversal_entry_id = Some(rev.id);
                    reversal_date_used = Some(rev.entry_date);
                } else {
                    let rev_date = input.reversal_date.unwrap_or_else(|| cx.now.date_naive());
                    let rev_period = period_cmd::find_or_create_open_period_for_date(cx, rev_date).await?;
                    let (_updated_orig, rev) =
                        journal_cmd::reverse_entry_in_tx(cx, je, &rev_period, Some(rev_date)).await?;
                    reversal_entry_id = Some(rev.id);
                    reversal_date_used = Some(rev.entry_date);
                }
            }
            EntryStatus::Reversed => {
                reversal_entry_id = je.reversed_by_id;
                if let Some(rev_id) = je.reversed_by_id
                    && let Some(rev) = journal::get(&mut cx.tx, rev_id).await?
                {
                    reversal_date_used = Some(rev.entry_date);
                }
            }
            _ => {}
        }
    }

    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let mut voided_count = 0usize;
    for app in &active_apps {
        let raw_void_date = reversal_date_used
            .or(input.reversal_date)
            .unwrap_or_else(|| cx.now.date_naive());
        let voided_on = raw_void_date.max(app.applied_on);
        if reversal_date_used.is_none() {
            period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;
        }
        if payments::void_application(
            &mut cx.tx,
            app.id,
            voided_by_kind,
            voided_by_id,
            END_REASON_PAYMENT_VOIDED,
            voided_on,
            cx.now,
        )
        .await
        .map_err(write_err)?
        .is_some()
        {
            voided_count += 1;
        }
    }

    // Recompute affected invoices from their remaining active applications.
    for inv in invoices_by_id.values() {
        recompute_and_save_invoice_balances(cx, inv).await?;
    }

    let next_gl_status = if reversal_entry_id.is_some() {
        Some(GlStatus::Reversed)
    } else {
        None
    };

    let voided = payments::mark_void(&mut cx.tx, before.id, reversal_entry_id, next_gl_status, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("payment_already_void", "payment is already void", Map::new()))?;

    cx.emit(
        "payment_voided",
        Some(voided.id),
        json!({
            "payment_id": voided.id,
            "contact_id": voided.contact_id,
            "reason": audit_reason,
            "voided_application_count": voided_count,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "external_source": voided.external_source,
            "external_id": voided.external_id,
        }),
    )
    .await?;

    // Outbound `books.payment.voided` webhooks are dispatched post-commit from
    // the committed `payment_voided` event-log row (`webhook_worker`).

    let detail = load_payment_detail(cx, voided.id).await?;
    Ok(json!({
        "payment": detail,
        "voided_application_count": voided_count,
        "reversal_entry_id": reversal_entry_id,
    }))
}

async fn post_gl(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let payment_row = payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    match payment_row.status {
        PaymentStatus::Void => {
            return Err(CommandError::conflict_with(
                "payment_void",
                "void payments cannot post to the ledger",
                Map::new(),
            ));
        }
        PaymentStatus::Pending => {
            return Err(CommandError::refused(
                "payment_pending",
                "pending payments must be confirmed and applied before posting to the ledger",
            ));
        }
        PaymentStatus::PartiallyRefunded | PaymentStatus::Refunded => {
            return Err(CommandError::refused(
                "payment_refunded",
                "refunded payments cannot post a new clearing journal entry",
            ));
        }
        PaymentStatus::Confirmed => {}
    }

    if payment_row.receipt_mode != ReceiptMode::Clearing {
        return Err(CommandError::refused(
            "payment_not_clearing",
            "only payments with receipt_mode=clearing post a clearing journal entry",
        ));
    }

    if payment_row.journal_entry_id.is_some() {
        return Err(CommandError::refused(
            "payment_gl_already_posted",
            "payment has already posted its clearing journal entry",
        ));
    }

    let applied = payments::active_applied_sum_for_payment(&mut cx.tx, payment_row.id).await?;
    if applied <= Cents::ZERO {
        return Err(CommandError::refused(
            "payment_not_applied",
            "payment has no active invoice applications to post",
        ));
    }

    let contact_name = contacts::get_by_id(&mut cx.tx, payment_row.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();

    let (final_payment, journal_entry_id, gl_error) =
        post_clearing_gl_in_savepoint(cx, &payment_row, &contact_name, applied).await?;

    let detail = load_payment_detail(cx, final_payment.id).await?;
    Ok(json!({
        "payment": detail,
        "posted": journal_entry_id.is_some(),
        "journal_entry_id": journal_entry_id,
        "gl_status": final_payment.gl_status,
        "gl_error": gl_error,
    }))
}

// ── Customer payment refunds (issue #75) ──────────────────────────────────────

fn refund_err(e: RefundError) -> CommandError {
    match e {
        RefundError::NonPositiveAmount => CommandError::Invalid(e.to_string()),
        _ => CommandError::refused(e.code(), e.to_string()),
    }
}

/// Shared application-removal path used by both `payment.unapply` and
/// `payment.refund`: voids an active payment application (append-only) and
/// recomputes the affected invoice's paid and balance due amounts.
async fn void_application_and_recompute_invoice(
    cx: &mut Cx<'_>,
    application_id: Uuid,
    invoice_row: &Invoice,
    reason: &str,
    voided_on: NaiveDate,
) -> Result<(PaymentApplication, Invoice), CommandError> {
    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let voided_app = payments::void_application(
        &mut cx.tx,
        application_id,
        voided_by_kind,
        voided_by_id,
        reason,
        voided_on,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with(
            "application_already_voided",
            "payment application is already voided",
            Map::new(),
        )
    })?;
    let updated_invoice = recompute_and_save_invoice_balances(cx, invoice_row).await?;
    Ok((voided_app, updated_invoice))
}

/// Resolves the cash/bank/clearing account credited when refunding `payment`:
/// 1. Explicit `cash_account_id` override (must be an active asset account != A/R).
/// 2. `ReceiptMode::Clearing`: the same clearing-account resolver the payment used
///    (`resolve_clearing_account`).
/// 3. `ReceiptMode::BankDeposit`: the bank GL account from a linked imported
///    transaction (if recorded in application evidence), otherwise the company's
///    default active bank/cash asset account.
async fn resolve_refund_cash_account(
    cx: &mut Cx<'_>,
    payment_row: &Payment,
    company_settings: &settings::CompanySettings,
    ar_account_id: Uuid,
    cash_account_override: Option<Uuid>,
) -> Result<Account, CommandError> {
    if let Some(id) = cash_account_override {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
            return Err(CommandError::refused(
                "cash_account_not_found",
                "specified cash_account_id not found",
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "cash_account_inactive",
                format!("cash account '{}' is inactive", acct.name),
            ));
        }
        if acct.account_type != AccountType::Asset {
            return Err(CommandError::refused(
                "invalid_cash_account",
                format!("cash account '{}' must be an asset account", acct.name),
            ));
        }
        if acct.id == ar_account_id {
            return Err(CommandError::refused(
                "invalid_cash_account",
                "cash_account_id cannot be the same as the accounts receivable account",
            ));
        }
        return Ok(acct);
    }

    match payment_row.receipt_mode {
        ReceiptMode::Clearing => {
            let clearing = resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;
            if clearing.id == ar_account_id {
                return Err(CommandError::refused(
                    "invalid_cash_account",
                    "payment clearing account cannot be the same as the accounts receivable account",
                ));
            }
            Ok(clearing)
        }
        ReceiptMode::BankDeposit => {
            // If an application captured the imported bank transaction id, use
            // that feed account's mapped bank GL account.
            let apps = payments::list_applications_for_payment(&mut cx.tx, payment_row.id).await?;
            for item in apps.iter().rev() {
                if let Some(txn_str) = item
                    .application
                    .evidence
                    .get("imported_transaction_id")
                    .and_then(Value::as_str)
                    && let Ok(txn_id) = txn_str.parse::<Uuid>()
                    && let Some(txn) = bank_transactions::get(&mut cx.tx, txn_id).await?
                    && let Some(bank_gl_id) = txn.feed_account_gl_account_id
                    && let Some(acct) = accounts::get_by_id(&mut cx.tx, bank_gl_id).await?
                    && acct.active
                    && acct.account_type == AccountType::Asset
                    && acct.id != ar_account_id
                {
                    return Ok(acct);
                }
            }

            if let Some(bank_acct) =
                payments::find_default_bank_cash_account(&mut cx.tx, company_settings.payment_clearing_account_id)
                    .await?
                && bank_acct.id != ar_account_id
            {
                return Ok(bank_acct);
            }

            Err(CommandError::refused(
                "cash_account_missing",
                "no active bank or cash asset account found for refund; pass cash_account_id or add an active bank/cash account",
            ))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefundInput {
    payment_id: Uuid,
    amount_cents: Cents,
    date: NaiveDate,
    reason: Option<String>,
    #[serde(default)]
    concession: bool,
    cash_account_id: Option<Uuid>,
}

async fn refund(cx: &mut Cx<'_>, input: RefundInput) -> Result<Value, CommandError> {
    let reason = payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?;

    let payment_row = payments::get_for_update(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    let state_after = payment::validate_refund_amount(
        payment_row.status,
        payment_row.amount_cents,
        payment_row.refunded_cents,
        input.amount_cents,
    )
    .map_err(refund_err)?;

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if company_settings.ledger_start_date.is_none() {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before refunding payments",
        ));
    }

    let ar_account = resolve_ar_account(cx, company_settings.ar_account_id)
        .await?
        .ok_or_else(|| CommandError::refused("ar_account_missing", "No accounts receivable account"))?;

    let cash_account = resolve_refund_cash_account(
        cx,
        &payment_row,
        &company_settings,
        ar_account.id,
        input.cash_account_id,
    )
    .await?;

    let period = period_cmd::find_or_create_open_period_for_date(cx, input.date).await?;

    let contact_name = contacts::get_by_id(&mut cx.tx, payment_row.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();

    // Plan newest-first application removals before mutating anything.
    let active_apps = payments::list_active_applications_for_payment(&mut cx.tx, payment_row.id).await?;
    let evidence_by_app_id: HashMap<Uuid, Value> = active_apps.iter().map(|a| (a.id, a.evidence.clone())).collect();
    let refundable_apps: Vec<RefundableApplication> = active_apps
        .iter()
        .map(|a| RefundableApplication {
            id: a.id,
            invoice_id: a.invoice_id,
            amount_cents: a.amount_cents,
            applied_on: a.applied_on,
            created_at: a.created_at,
        })
        .collect();
    // Money the payment still holds unapplied (an overpayment, or a payment
    // never fully applied) is refunded first: returning it reopens no invoice.
    // Only the shortfall is taken back from applications, newest first.
    let active_applied = active_apps
        .iter()
        .try_fold(Cents::ZERO, |acc, a| acc.checked_add(a.amount_cents))
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("payment applications overflow")))?;
    let unapplied_available =
        payment::net_unapplied_cents(payment_row.amount_cents, payment_row.refunded_cents, active_applied);
    let from_applications = Cents(input.amount_cents.0.saturating_sub(unapplied_available.0));
    let plan = if from_applications > Cents::ZERO {
        payment::plan_refund_unapplications(&refundable_apps, from_applications).map_err(refund_err)?
    } else {
        Vec::new()
    };
    let reopened_cents = plan
        .iter()
        .try_fold(Cents::ZERO, |acc, p| acc.checked_add(p.unapply_cents))
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("refund plan overflow")))?;
    // What the refund entry moves. A bank-deposit payment relieved A/R for its
    // whole deposit, so every refunded cent goes back through A/R. A clearing
    // payment books only what was applied (`build_payment_gl_entry`): its
    // unapplied money never reached the ledger, so only the part taken back
    // off invoices is posted.
    let gl_amount = match payment_row.receipt_mode {
        ReceiptMode::BankDeposit => input.amount_cents,
        ReceiptMode::Clearing => reopened_cents,
    };
    if gl_amount <= Cents::ZERO {
        return Err(CommandError::refused(
            "unapplied_clearing_money_not_booked",
            "this refund only returns unapplied money from a clearing payment, which was never posted to the books; apply it to an invoice first or record the refund outside VisiBooks",
        ));
    }
    if input.concession && reopened_cents <= Cents::ZERO {
        return Err(CommandError::refused(
            "nothing_to_concede",
            "this refund only returns unapplied money, so there is no invoice to keep settled with a credit note; refund it with concession false",
        ));
    }

    // Lock all affected invoices in deterministic UUID ascending order.
    let mut invoice_ids: Vec<Uuid> = plan.iter().map(|p| p.invoice_id).collect();
    invoice_ids.sort();
    invoice_ids.dedup();
    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &invoice_ids).await?;
    let invoices_by_id: HashMap<Uuid, Invoice> = locked_invoices.into_iter().map(|i| (i.id, i)).collect();

    // Money always leaves: post Dr A/R, Cr bank/clearing (or cash_account_id override).
    let built = payment::build_refund_gl_entry(&RefundGlInput {
        payment_id: payment_row.id,
        contact_id: payment_row.contact_id,
        customer_name: &contact_name,
        refund_date: input.date,
        amount_cents: gl_amount,
        reason: reason.as_deref(),
        ar_account_id: ar_account.id,
        cash_account_id: cash_account.id,
    })
    .map_err(refund_err)?;

    let je_lines: Vec<journal_cmd::LineInput> = built
        .lines
        .iter()
        .enumerate()
        .map(|(idx, l)| journal_cmd::LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: Some(l.memo.clone()),
            contact_id: None,
            position: Some((idx as i32) + 1),
            segments: Vec::new(),
        })
        .collect();

    let (refund_je, _totals) = journal_cmd::create_and_post_entry_in_tx(
        cx,
        journal_cmd::PostEntryParams {
            period,
            entry_date: built.entry_date,
            memo: Some(built.memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            contact_id: Some(built.contact_id),
            lines: je_lines,
        },
    )
    .await?;

    // Unapply applications newest first through the shared removal path.
    let (actor_kind, actor_id) = actor_identity(cx.actor);
    let mut unapplied_records: Vec<UnappliedApplicationRecord> = Vec::with_capacity(plan.len());
    for item in &plan {
        let inv = invoices_by_id
            .get(&item.invoice_id)
            .ok_or(CommandError::NotFound("invoice"))?;

        let voided_on = input.date.max(item.applied_on);
        let (_voided_app, _updated_after_void) = void_application_and_recompute_invoice(
            cx,
            item.application_id,
            inv,
            END_REASON_PAYMENT_REFUNDED,
            voided_on,
        )
        .await?;

        let replacement_application_id = if let Some(rem) = item.remainder_cents {
            let orig_evidence = evidence_by_app_id
                .get(&item.application_id)
                .cloned()
                .unwrap_or_else(|| json!({}));
            let replacement = payments::create_application(
                &mut cx.tx,
                cx.company_id,
                NewPaymentApplication {
                    payment_id: payment_row.id,
                    invoice_id: inv.id,
                    amount_cents: rem,
                    applied_on: voided_on,
                    created_by_kind: actor_kind,
                    created_by_id: actor_id,
                    mutation_decision_id: cx.mutation_decision_id,
                    evidence: &orig_evidence,
                },
                cx.now,
            )
            .await
            .map_err(write_err)?;
            recompute_and_save_invoice_balances(cx, inv).await?;
            Some(replacement.id)
        } else {
            None
        };

        unapplied_records.push(UnappliedApplicationRecord {
            original_application_id: item.application_id,
            invoice_id: item.invoice_id,
            unapplied_cents: item.unapply_cents,
            original_amount_cents: item.original_amount_cents,
            applied_on: item.applied_on,
            replacement_application_id,
        });
    }

    // When `concession: true`, issue, post, and apply a credit note for the
    // same amount to the unapplied invoices through the existing credit_note
    // functions so those invoices stay settled (net effect: Dr revenue, Cr cash).
    let (credit_note_id, credit_note_json) = if input.concession {
        let cn_apps: Vec<(Uuid, Cents)> = unapplied_records
            .iter()
            .map(|r| (r.invoice_id, r.unapplied_cents))
            .collect();
        let (cn_id, cn_val) = credit_note_cmd::issue_and_apply_for_refund(
            cx,
            credit_note_cmd::RefundCreditNoteParams {
                contact_id: payment_row.contact_id,
                payment_id: payment_row.id,
                payment_reference: payment_row.payment_reference.as_deref(),
                issue_date: input.date,
                currency: &payment_row.currency,
                // Only the part taken back from invoices is conceded; any
                // unapplied money refunded alongside it was never revenue.
                amount_cents: reopened_cents,
                reason: reason.as_deref(),
                applications: cn_apps,
            },
        )
        .await?;
        (Some(cn_id), Some(cn_val))
    } else {
        (None, None)
    };

    let created_refund = payments::create_refund(
        &mut cx.tx,
        cx.company_id,
        NewPaymentRefund {
            payment_id: payment_row.id,
            amount_cents: input.amount_cents,
            refund_date: input.date,
            reason: reason.as_deref(),
            concession: input.concession,
            cash_account_id: cash_account.id,
            journal_entry_id: refund_je.id,
            credit_note_id,
            unapplied_applications: &unapplied_records,
            created_by_kind: actor_kind,
            created_by_id: actor_id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let updated_payment = payments::update_refund_totals(
        &mut cx.tx,
        payment_row.id,
        state_after.new_refunded_cents,
        state_after.new_status,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("payment_void", "payment is void", Map::new()))?;

    let full_refund = updated_payment.status == PaymentStatus::Refunded;
    cx.emit(
        "payment_refunded",
        Some(updated_payment.id),
        json!({
            "refund_id": created_refund.id,
            "payment_id": updated_payment.id,
            "contact_id": updated_payment.contact_id,
            "amount_cents": created_refund.amount_cents,
            "refund_date": created_refund.refund_date,
            "reason": created_refund.reason,
            "concession": created_refund.concession,
            "cash_account_id": created_refund.cash_account_id,
            "journal_entry_id": created_refund.journal_entry_id,
            "credit_note_id": created_refund.credit_note_id,
            "refunded_cents": updated_payment.refunded_cents,
            "status": updated_payment.status,
            "full_refund": full_refund,
            "unapplied_applications": &created_refund.unapplied_applications,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, updated_payment.id).await?;
    Ok(json!({
        "refund": serialize_refund(created_refund),
        "payment": detail,
        "journal_entry_id": refund_je.id,
        "credit_note_id": credit_note_id,
        "credit_note": credit_note_json,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefundVoidInput {
    refund_id: Uuid,
    reason: Option<String>,
}

async fn refund_void(cx: &mut Cx<'_>, input: RefundVoidInput) -> Result<Value, CommandError> {
    let void_reason = payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| END_REASON_REFUND_VOIDED.to_owned());

    let refund_row = payments::get_refund_for_update(&mut cx.tx, input.refund_id)
        .await?
        .ok_or(CommandError::NotFound("payment_refund"))?;

    if refund_row.status == RefundStatus::Voided {
        return Err(CommandError::conflict_with(
            "refund_already_voided",
            "payment refund is already voided",
            Map::new(),
        ));
    }

    let payment_row = payments::get_for_update(&mut cx.tx, refund_row.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;

    if payment_row.status == PaymentStatus::Void {
        return Err(CommandError::conflict_with(
            "payment_void",
            "cannot void a refund on a void payment",
            Map::new(),
        ));
    }

    let (new_refunded_cents, new_payment_status) = payment::status_after_refund_void(
        payment_row.amount_cents,
        payment_row.refunded_cents,
        refund_row.amount_cents,
    )
    .map_err(refund_err)?;

    // Check the refund's journal entry period is open (refuse in a closed period).
    let refund_je = journal::get_for_update(&mut cx.tx, refund_row.journal_entry_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    let orig_period = periods::get_for_update(&mut cx.tx, refund_je.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;
    if !orig_period.status.accepts_edits() {
        return Err(CommandError::refused(
            "period_closed",
            "cannot void a refund in a closed accounting period",
        ));
    }

    // If this was a concession refund, unapply and void the credit note FIRST
    // (also refusing if its period is closed) so invoice headroom is freed
    // before we restore the payment applications.
    let credit_note_reversal_entry_id = if let Some(cn_id) = refund_row.credit_note_id {
        credit_note_cmd::unapply_and_void_for_refund(cx, cn_id, &void_reason).await?
    } else {
        None
    };

    // Reverse the refund journal entry in place in its open period.
    let reversal_entry_id = match refund_je.status {
        EntryStatus::Posted if refund_je.reversed_by_id.is_none() => {
            let (_updated_orig, rev) = journal_cmd::reverse_entry_in_tx(cx, refund_je, &orig_period, None).await?;
            rev.id
        }
        EntryStatus::Reversed => refund_je
            .reversed_by_id
            .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("reversed refund entry missing reversed_by_id")))?,
        other => {
            return Err(CommandError::conflict_with(
                "journal_entry_not_posted",
                format!("refund journal entry is not posted (status: {})", other.as_str()),
                Map::new(),
            ));
        }
    };

    // Restore the unapplied payment applications.
    let mut invoice_ids: Vec<Uuid> = refund_row.unapplied_applications.iter().map(|r| r.invoice_id).collect();
    invoice_ids.sort();
    invoice_ids.dedup();
    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &invoice_ids).await?;
    let invoices_by_id: HashMap<Uuid, Invoice> = locked_invoices.into_iter().map(|i| (i.id, i)).collect();

    let current_active = payments::list_active_applications_for_payment(&mut cx.tx, payment_row.id).await?;
    let mut active_by_invoice: HashMap<Uuid, PaymentApplication> =
        current_active.into_iter().map(|a| (a.invoice_id, a)).collect();

    let (actor_kind, actor_id) = actor_identity(cx.actor);
    let mut restored_count = 0usize;

    for rec in &refund_row.unapplied_applications {
        let inv = invoices_by_id
            .get(&rec.invoice_id)
            .ok_or(CommandError::NotFound("invoice"))?;

        if inv.status != InvoiceStatus::Posted {
            return Err(CommandError::refused(
                "INVOICE_NOT_POSTED",
                format!(
                    "cannot restore application on invoice {} because its status is {}",
                    inv.id, inv.status
                ),
            ));
        }

        if inv.balance_due_cents < rec.unapplied_cents {
            return Err(CommandError::refused(
                "EXCEEDS_INVOICE_BALANCE",
                format!(
                    "cannot restore {} to invoice {} (remaining balance due is {})",
                    rec.unapplied_cents, inv.id, inv.balance_due_cents
                ),
            ));
        }

        let (new_amount, evidence) = if let Some(cur_app) = active_by_invoice.remove(&inv.id) {
            let cur_voided_on = refund_row.refund_date.max(cur_app.applied_on);
            payments::void_application(
                &mut cx.tx,
                cur_app.id,
                actor_kind,
                actor_id,
                &void_reason,
                cur_voided_on,
                cx.now,
            )
            .await
            .map_err(write_err)?;
            let combined = cur_app
                .amount_cents
                .checked_add(rec.unapplied_cents)
                .ok_or_else(|| refund_err(RefundError::Overflow))?;
            let mut ev_map = match cur_app.evidence {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            ev_map.insert("restored_from_refund_id".to_owned(), json!(refund_row.id));
            (combined, Value::Object(ev_map))
        } else {
            (rec.unapplied_cents, json!({ "restored_from_refund_id": refund_row.id }))
        };

        let restored_applied_on = refund_row.refund_date.max(rec.applied_on);
        let restored = payments::create_application(
            &mut cx.tx,
            cx.company_id,
            NewPaymentApplication {
                payment_id: payment_row.id,
                invoice_id: inv.id,
                amount_cents: new_amount,
                applied_on: restored_applied_on,
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
                evidence: &evidence,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;
        active_by_invoice.insert(inv.id, restored);
        recompute_and_save_invoice_balances(cx, inv).await?;
        restored_count += 1;
    }

    let voided_refund = payments::mark_refund_void(
        &mut cx.tx,
        refund_row.id,
        reversal_entry_id,
        actor_kind,
        actor_id,
        &void_reason,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("refund_already_voided", "payment refund is already voided", Map::new())
    })?;

    let updated_payment = payments::update_refund_totals(
        &mut cx.tx,
        payment_row.id,
        new_refunded_cents,
        new_payment_status,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("payment_void", "payment is void", Map::new()))?;

    cx.emit(
        "payment.refund_voided",
        Some(updated_payment.id),
        json!({
            "refund_id": voided_refund.id,
            "payment_id": updated_payment.id,
            "reversal_entry_id": reversal_entry_id,
            "credit_note_id": voided_refund.credit_note_id,
            "credit_note_reversal_entry_id": credit_note_reversal_entry_id,
            "restored_application_count": restored_count,
            "refunded_cents": updated_payment.refunded_cents,
            "status": updated_payment.status,
            "reason": void_reason,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, updated_payment.id).await?;
    Ok(json!({
        "refund": serialize_refund(voided_refund),
        "payment": detail,
        "reversal_entry_id": reversal_entry_id,
        "credit_note_reversal_entry_id": credit_note_reversal_entry_id,
        "restored_application_count": restored_count,
    }))
}

/// System-internal entrypoint to the existing `payment.void` logic inside an
/// active company-scoped [`Cx`], used by inbound Stripe Connect
/// `checkout.session.async_payment_failed` webhooks (#78) to void a pending
/// ACH payment without weakening `person_only: true` on `payment.void`.
pub(crate) async fn void_in_tx(
    cx: &mut Cx<'_>,
    id: Uuid,
    reason: Option<String>,
    reversal_date: Option<NaiveDate>,
) -> Result<Value, CommandError> {
    void(
        cx,
        VoidInput {
            id,
            reason,
            reversal_date,
        },
    )
    .await
}

// ── Public v1 API pagination, external lookup & split recording (#84) ─────────

fn format_v1_payment_header(
    p: &Payment,
    contact_name: &str,
    contact_external_id: Option<&str>,
    active_applied: Cents,
) -> Map<String, Value> {
    let unapplied = payment::net_unapplied_cents(p.amount_cents, p.refunded_cents, active_applied);
    let mut map = Map::new();
    map.insert("id".into(), json!(p.id));
    map.insert("external_id".into(), json!(p.external_id));
    map.insert("external_source".into(), json!(p.external_source));
    map.insert("contact_id".into(), json!(p.contact_id));
    map.insert("contact_external_id".into(), json!(contact_external_id));
    map.insert("contact_name".into(), json!(contact_name));
    map.insert("payment_reference".into(), json!(p.payment_reference));
    map.insert("method".into(), json!(p.method));
    map.insert("received_at".into(), json!(p.received_at));
    map.insert("currency".into(), json!(p.currency));
    map.insert("amount_cents".into(), json!(p.amount_cents));
    map.insert("gross_amount_cents".into(), json!(p.gross_amount_cents));
    map.insert("fee_cents".into(), json!(p.fee_cents));
    map.insert("fee_description".into(), json!(p.fee_description));
    map.insert("unapplied_cents".into(), json!(unapplied));
    map.insert("status".into(), json!(p.status));
    map.insert("notes".into(), json!(p.notes));
    map.insert("journal_entry_id".into(), json!(p.journal_entry_id));
    map.insert("created_at".into(), json!(p.created_at));
    map.insert("updated_at".into(), json!(p.updated_at));
    map
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPageInput {
    contact_id: Option<Uuid>,
    status: Option<PaymentStatus>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    q: Option<String>,
    limit: Option<i64>,
    after: Option<Uuid>,
}

async fn list_page(cx: &mut Cx<'_>, input: ListPageInput) -> Result<Value, CommandError> {
    let limit = match input.limit {
        None => 25,
        Some(n) if (1..=100).contains(&n) => n,
        Some(_) => return Err(CommandError::Invalid("limit must be between 1 and 100".into())),
    };
    if let (Some(from), Some(to)) = (input.from, input.to)
        && from > to
    {
        return Err(CommandError::Invalid("from must be on or before to".into()));
    }

    let mut rows = payments::list_page_by_id(
        &mut cx.tx,
        payments::PaymentPageFilter {
            contact_id: input.contact_id,
            status: input.status,
            from: input.from,
            to: input.to,
            query: input.q.as_deref(),
        },
        input.after,
        limit,
    )
    .await?;

    let cap = limit as usize;
    let has_more = rows.len() > cap;
    rows.truncate(cap);
    let next_cursor = if has_more {
        rows.last().map(|r| r.payment.id.to_string())
    } else {
        None
    };

    let ids: Vec<Uuid> = rows.iter().map(|r| r.payment.id).collect();
    let apps = payments::list_active_applications_for_payments(&mut cx.tx, &ids).await?;
    let mut applied_by_payment: HashMap<Uuid, Cents> = HashMap::new();
    for app in apps {
        let entry = applied_by_payment
            .entry(app.application.payment_id)
            .or_insert(Cents::ZERO);
        *entry = Cents(entry.0 + app.application.amount_cents.0);
    }

    let data: Vec<Value> = rows
        .iter()
        .map(|row| {
            let applied = applied_by_payment.get(&row.payment.id).copied().unwrap_or(Cents::ZERO);
            Value::Object(format_v1_payment_header(
                &row.payment,
                &row.contact_name,
                row.contact_external_id.as_deref(),
                applied,
            ))
        })
        .collect();

    Ok(json!({
        "data": data,
        "page": {
            "limit": limit,
            "has_more": has_more,
            "next_cursor": next_cursor,
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetByExternalIdInput {
    external_id: String,
}

async fn get_by_external_id(cx: &mut Cx<'_>, input: GetByExternalIdInput) -> Result<Value, CommandError> {
    let ext = payment::normalize_optional_text(Some(&input.external_id), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?
        .ok_or_else(|| CommandError::Invalid("external_id must not be blank".into()))?;
    let found = payments::get_by_external_id_with_contact_ext(&mut cx.tx, &ext)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    let active_apps =
        payments::list_active_applications_with_invoice_external_for_payment(&mut cx.tx, found.payment.id).await?;
    let active_applied = Cents(active_apps.iter().map(|a| a.application.amount_cents.0).sum());

    let mut obj = format_v1_payment_header(
        &found.payment,
        &found.contact_name,
        found.contact_external_id.as_deref(),
        active_applied,
    );
    obj.insert(
        "applications".into(),
        Value::Array(
            active_apps
                .iter()
                .map(|a| {
                    json!({
                        "id": a.application.id,
                        "invoice_id": a.application.invoice_id,
                        "invoice_external_id": a.invoice_external_id,
                        "invoice_number": a.invoice_number,
                        "amount_cents": a.application.amount_cents,
                    })
                })
                .collect(),
        ),
    );
    Ok(json!({ "payment": Value::Object(obj) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWithSplitInput {
    contact_id: Uuid,
    received_at: String,
    amount_cents: Cents,
    gross_amount_cents: Cents,
    #[serde(default)]
    fee_cents: Cents,
    fee_account_id: Option<Uuid>,
    fee_description: Option<String>,
    currency: Option<String>,
    method: Option<PaymentMethod>,
    status: Option<PaymentStatus>,
    payment_reference: Option<String>,
    notes: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    #[serde(default)]
    applications: Vec<ApplyItemInput>,
}

async fn record_with_split(cx: &mut Cx<'_>, input: RecordWithSplitInput) -> Result<Value, CommandError> {
    let received_at = parse_received_at(&input.received_at)?;
    payment::validate_split_payment(
        input.amount_cents,
        input.gross_amount_cents,
        input.fee_cents,
        input.fee_account_id,
    )
    .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let gross = input.gross_amount_cents;
    let fee_cents = input.fee_cents;
    let currency = payment::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let method = input.method.unwrap_or_default();
    let status = input.status.unwrap_or(PaymentStatus::Confirmed);
    // A split payment posts its clearing journal entry immediately, and a
    // pending payment must never reach the ledger (`payment.post_gl` refuses
    // `payment_pending`), so only confirmed split payments are accepted.
    if status != PaymentStatus::Confirmed {
        return Err(CommandError::Invalid(
            "a payment with gross_amount_cents posts to the ledger immediately and must be recorded as confirmed"
                .into(),
        ));
    }

    let payment_reference = payment::normalize_optional_text(
        input.payment_reference.as_deref(),
        "payment_reference",
        MAX_REFERENCE_CHARS,
    )
    .map_err(validation_err)?;
    let notes =
        payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?;
    let fee_description = payment::normalize_optional_text(
        input.fee_description.as_deref(),
        "fee_description",
        MAX_FEE_DESCRIPTION_CHARS,
    )
    .map_err(validation_err)?;
    let external_source =
        payment::normalize_optional_text(input.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?;
    let external_id = payment::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    let contact_name = ensure_contact(cx, input.contact_id, false).await?;
    if let Some(fee_acct_id) = input.fee_account_id {
        ensure_fee_account(cx, fee_acct_id, false).await?;
    }

    // Store payment with receipt_mode = clearing and amount_cents = gross so
    // clearing receives (gross - fee) = net, fee account receives fee, and A/R
    // is credited gross (matching stripe_connect_checkout and build_payment_gl_entry).
    let created = payments::create(
        &mut cx.tx,
        cx.company_id,
        NewPayment {
            contact_id: input.contact_id,
            received_at,
            amount_cents: gross,
            currency: &currency,
            method,
            status,
            receipt_mode: ReceiptMode::Clearing,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            gross_amount_cents: Some(gross),
            fee_cents,
            fee_account_id: input.fee_account_id,
            fee_description: fee_description.as_deref(),
            processor: None,
            processor_id: None,
            originated_from: None,
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    // Post Dr Clearing (net) / Dr Fee (fee) / Cr A/R (gross) immediately
    // through the single clearing-account resolver (never straight to bank).
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if company_settings.ledger_start_date.is_none() {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting payment entries",
        ));
    }
    let ar_account = resolve_ar_account(cx, company_settings.ar_account_id).await?;
    let ar_account_id = ar_account.map(|a| a.id);
    if ar_account_id.is_none() {
        return Err(CommandError::refused(
            "ar_account_missing",
            "No accounts receivable account",
        ));
    }
    let clearing = resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;

    let built = payment::build_payment_gl_entry(&PaymentGlInput {
        payment_id: created.id,
        receipt_mode: ReceiptMode::Clearing,
        contact_id: created.contact_id,
        customer_name: &contact_name,
        received_on: created.received_at.date_naive(),
        applied_amount: gross,
        fee_cents,
        fee_account_id: input.fee_account_id,
        fee_description: fee_description.as_deref(),
        clearing_account_id: Some(clearing.id),
        ar_account_id,
    })
    .map_err(|e| CommandError::refused(e.code(), e.to_string()))?
    .ok_or_else(|| CommandError::Invalid("split payment produced no journal lines".into()))?;

    let period = period_cmd::find_or_create_open_period_for_date(cx, built.entry_date).await?;
    let je_lines: Vec<journal_cmd::LineInput> = built
        .lines
        .iter()
        .enumerate()
        .map(|(idx, l)| journal_cmd::LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: Some(l.memo.clone()),
            contact_id: None,
            position: Some((idx as i32) + 1),
            segments: Vec::new(),
        })
        .collect();

    let entry_source = if external_id.is_some() {
        EntrySource::Import
    } else {
        EntrySource::Manual
    };

    let (posted_je, _totals) = journal_cmd::create_and_post_entry_in_tx(
        cx,
        journal_cmd::PostEntryParams {
            period,
            entry_date: built.entry_date,
            memo: Some(built.memo),
            entry_type: EntryType::Standard,
            source: entry_source,
            contact_id: Some(built.contact_id),
            lines: je_lines,
        },
    )
    .await?;

    payments::record_gl_posted(&mut cx.tx, created.id, posted_je.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("payment"))?;

    // Outbound `books.payment.created` webhooks are dispatched post-commit from
    // this committed `payment.recorded` event row (`webhook_worker`).
    cx.emit(
        "payment.recorded",
        Some(created.id),
        json!({
            "payment_id": created.id,
            "contact_id": created.contact_id,
            "amount_cents": created.amount_cents,
            "gross_amount_cents": created.gross_amount_cents,
            "fee_cents": created.fee_cents,
            "currency": created.currency,
            "method": created.method,
            "status": created.status,
            "receipt_mode": created.receipt_mode,
            "received_at": created.received_at,
            "external_source": created.external_source,
            "external_id": created.external_id,
        }),
    )
    .await?;

    cx.emit(
        "payment.gl_posted",
        Some(created.id),
        json!({
            "payment_id": created.id,
            "journal_entry_id": posted_je.id,
            "applied_cents": gross,
        }),
    )
    .await?;

    // Apply any provided invoice applications atomically in the same transaction.
    if !input.applications.is_empty() {
        let mut unique_ids = Vec::with_capacity(input.applications.len());
        let mut seen = HashSet::with_capacity(input.applications.len());
        for item in &input.applications {
            if !seen.insert(item.invoice_id) {
                return Err(app_err(ApplicationError::DuplicateInvoice {
                    invoice_id: item.invoice_id,
                }));
            }
            if item.amount_cents <= Cents::ZERO {
                return Err(app_err(ApplicationError::NonPositiveAmount));
            }
            unique_ids.push(item.invoice_id);
        }
        unique_ids.sort();

        let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &unique_ids).await?;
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

        let targets: Vec<ApplicationTarget> = input
            .applications
            .iter()
            .map(|item| {
                let inv = by_id[&item.invoice_id];
                ApplicationTarget {
                    invoice_id: inv.id,
                    amount: item.amount_cents,
                    invoice_status: inv.status,
                    invoice_contact_id: inv.contact_id,
                    invoice_balance_due: inv.balance_due_cents,
                }
            })
            .collect();

        let empty_set = HashSet::new();
        let batch_applied =
            payment::validate_application_batch(status, created.contact_id, gross, Cents::ZERO, &empty_set, &targets)
                .map_err(app_err)?;

        let applied_on = created.received_at.date_naive();
        let (actor_kind, actor_id) = actor_identity(cx.actor);
        let evidence = json!({});
        let mut event_apps = Vec::with_capacity(input.applications.len());
        let mut paid_invoices = Vec::new();

        for item in &input.applications {
            let inv = by_id[&item.invoice_id];
            let balance_before = inv.balance_due_cents;
            let created_app = payments::create_application(
                &mut cx.tx,
                cx.company_id,
                NewPaymentApplication {
                    payment_id: created.id,
                    invoice_id: inv.id,
                    amount_cents: item.amount_cents,
                    applied_on,
                    created_by_kind: actor_kind,
                    created_by_id: actor_id,
                    mutation_decision_id: cx.mutation_decision_id,
                    evidence: &evidence,
                },
                cx.now,
            )
            .await
            .map_err(write_err)?;

            let updated_inv = recompute_and_save_invoice_balances(cx, inv).await?;
            if balance_before > Cents::ZERO && updated_inv.balance_due_cents == Cents::ZERO {
                paid_invoices.push((
                    updated_inv.id,
                    updated_inv.external_id.clone(),
                    updated_inv.invoice_number.clone(),
                    updated_inv.total_cents,
                    updated_inv.currency.clone(),
                ));
            }
            event_apps.push(json!({
                "application_id": created_app.id,
                "invoice_id": inv.id,
                "amount_cents": item.amount_cents,
                "applied_on": applied_on,
            }));
        }

        let active_applications =
            visibooks_store::webhooks::list_active_payment_applications_for_webhook(&mut cx.tx, created.id).await?;

        cx.emit(
            "payment_applied",
            Some(created.id),
            json!({
                "payment_id": created.id,
                "contact_id": created.contact_id,
                "amount_cents": created.amount_cents,
                "applied_cents": batch_applied,
                "receipt_mode": created.receipt_mode,
                "applications": event_apps,
                "active_applications": active_applications,
            }),
        )
        .await?;

        let paid_contact_name = if paid_invoices.is_empty() {
            None
        } else {
            contacts::get_by_id(&mut cx.tx, created.contact_id)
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
                    "payment_id": created.id,
                    "originated_from": created.originated_from.as_deref().or(created.external_source.as_deref()),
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
    }

    let detail = load_payment_detail(cx, created.id).await?;
    Ok(json!({
        "payment": detail,
        "journal_entry_id": posted_je.id,
    }))
}
