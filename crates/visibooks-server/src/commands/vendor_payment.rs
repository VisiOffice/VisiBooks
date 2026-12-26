use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::ap_ownership::{GuardAction, RecordingContext};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::payment::{ApplicationStatus, GlStatus};
use visibooks_domain::vendor_payment::{
    self, BillApplicationError, BillApplicationTarget, BillPaymentStatus, END_REASON_UNAPPLIED,
    END_REASON_VENDOR_PAYMENT_VOIDED, MAX_EXTERNAL_CHARS, MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS, MAX_REASON_CHARS,
    MAX_REFERENCE_CHARS, RecomputedBillPaymentState, VendorPaymentGlInput, VendorPaymentMethod, VendorPaymentStatus,
    VendorPaymentValidationError,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::bills::{self, Bill};
use visibooks_store::events::ActorKind;
use visibooks_store::vendor_payments::{
    self, BillApplication, BillApplicationWithBill, NewBillApplication, NewVendorPayment, UpdateVendorPayment,
    VendorPayment, VendorPaymentFilter, WriteError,
};
use visibooks_store::{contacts, debit_notes, journal, periods, settings};

use super::ap_ownership::{self, GuardTarget};
use super::journal as journal_cmd;
use super::payment as payment_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "vendor_payment.list" => list(cx, parse(input)?).await,
        "vendor_payment.get" => get(cx, parse(input)?).await,
        "vendor_payment.record" => record(cx, parse(input)?).await,
        "vendor_payment.update" => update(cx, parse(input)?).await,
        "vendor_payment.confirm" => confirm(cx, parse(input)?).await,
        "vendor_payment.apply" => apply(cx, parse(input)?).await,
        "vendor_payment.unapply" => unapply(cx, parse(input)?).await,
        "vendor_payment.void" => void(cx, parse(input)?).await,
        "vendor_payment.post_gl" => post_gl(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: VendorPaymentValidationError) -> CommandError {
    match e {
        VendorPaymentValidationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
        _ => CommandError::Invalid(e.to_string()),
    }
}

fn app_err(e: BillApplicationError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a vendor payment with this external_source and external_id already exists in this company",
        ),
        WriteError::DuplicateActiveApplication => CommandError::refused(
            "application_already_exists",
            "vendor payment already has an active application to this bill",
        ),
        WriteError::ImmutableApplication => {
            CommandError::conflict_with("application_immutable", e.to_string(), Map::new())
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn bill_write_err(e: bills::WriteError) -> CommandError {
    match e {
        bills::WriteError::ImmutableBill => CommandError::conflict_with(
            "bill_not_payable",
            "bill cannot receive payment balance updates in its current status",
            Map::new(),
        ),
        other => CommandError::Internal(anyhow::anyhow!(other)),
    }
}

fn map_period_closed(err: CommandError) -> CommandError {
    match err {
        CommandError::Refused {
            code: "period_locked",
            detail,
        } => CommandError::refused("period_closed", detail),
        other => other,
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
fn parse_paid_at(raw: &str) -> Result<DateTime<Utc>, CommandError> {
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
        "paid_at must be an RFC3339 timestamp or YYYY-MM-DD date, got {raw:?}"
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
struct SerializedBillApplication {
    id: Uuid,
    vendor_payment_id: Uuid,
    bill_id: Uuid,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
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
struct SerializedVendorPaymentSummary {
    id: Uuid,
    contact_id: Uuid,
    contact_name: String,
    paid_at: DateTime<Utc>,
    paid_on: NaiveDate,
    amount_cents: Cents,
    applied_cents: Cents,
    unapplied_cents: Cents,
    applied_bill_numbers: Vec<String>,
    currency: String,
    method: VendorPaymentMethod,
    status: VendorPaymentStatus,
    payment_reference: Option<String>,
    notes: Option<String>,
    duplicate_of_vendor_payment_id: Option<Uuid>,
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
struct SerializedVendorPaymentDetail {
    #[serde(flatten)]
    summary: SerializedVendorPaymentSummary,
    applications: Vec<SerializedBillApplication>,
    application_history: Vec<SerializedBillApplication>,
}

#[derive(Serialize)]
struct SerializedAffectedBill {
    id: Uuid,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
    status: visibooks_domain::bill::BillStatus,
    payment_status: Option<BillPaymentStatus>,
    payment_queued: bool,
    total_cents: Cents,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
}

fn serialize_application(
    app: BillApplication,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
) -> SerializedBillApplication {
    SerializedBillApplication {
        id: app.id,
        vendor_payment_id: app.vendor_payment_id,
        bill_id: app.bill_id,
        bill_number,
        vendor_invoice_number,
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
    p: VendorPayment,
    contact_name: String,
    active_apps: &[BillApplicationWithBill],
) -> SerializedVendorPaymentSummary {
    let applied_cents = Cents(active_apps.iter().map(|a| a.application.amount_cents.0).sum());
    let unapplied_cents = vendor_payment::unapplied_cents(p.amount_cents, applied_cents);
    let applied_bill_numbers: Vec<String> = active_apps
        .iter()
        .filter_map(|a| a.bill_number.clone().or_else(|| a.vendor_invoice_number.clone()))
        .collect();
    let paid_on = p.paid_at.date_naive();

    SerializedVendorPaymentSummary {
        id: p.id,
        contact_id: p.contact_id,
        contact_name,
        paid_at: p.paid_at,
        paid_on,
        amount_cents: p.amount_cents,
        applied_cents,
        unapplied_cents,
        applied_bill_numbers,
        currency: p.currency,
        method: p.method,
        status: p.status,
        payment_reference: p.payment_reference,
        notes: p.notes,
        duplicate_of_vendor_payment_id: p.duplicate_of_vendor_payment_id,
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

fn serialize_affected_bill(bill: &Bill, state: RecomputedBillPaymentState) -> SerializedAffectedBill {
    SerializedAffectedBill {
        id: bill.id,
        bill_number: bill.bill_number.clone(),
        vendor_invoice_number: bill.vendor_invoice_number.clone(),
        status: bill.status,
        payment_status: state.payment_status,
        payment_queued: state.payment_queued,
        total_cents: bill.total_cents,
        amount_paid_cents: bill.amount_paid_cents,
        balance_due_cents: bill.balance_due_cents,
    }
}

async fn load_payment_detail(
    cx: &mut Cx<'_>,
    vendor_payment_id: Uuid,
) -> Result<SerializedVendorPaymentDetail, CommandError> {
    let found = vendor_payments::get_by_id(&mut cx.tx, vendor_payment_id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;
    let all_apps = vendor_payments::list_applications_for_payment(&mut cx.tx, found.payment.id).await?;
    let active_refs: Vec<BillApplicationWithBill> = all_apps
        .iter()
        .filter(|a| a.application.status == ApplicationStatus::Active)
        .cloned()
        .collect();
    let summary = serialize_payment_summary(found.payment, found.contact_name, &active_refs);
    let mut active = Vec::new();
    let mut history = Vec::new();
    for item in all_apps {
        let ser = serialize_application(item.application, item.bill_number, item.vendor_invoice_number);
        match ser.status {
            ApplicationStatus::Active => active.push(ser),
            ApplicationStatus::Voided => history.push(ser),
        }
    }
    Ok(SerializedVendorPaymentDetail {
        summary,
        applications: active,
        application_history: history,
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

async fn ensure_duplicate_target(
    cx: &mut Cx<'_>,
    self_id: Option<Uuid>,
    contact_id: Uuid,
    duplicate_of_id: Uuid,
) -> Result<VendorPayment, CommandError> {
    if self_id == Some(duplicate_of_id) {
        return Err(CommandError::Invalid(
            "duplicate_of_vendor_payment_id cannot reference the same vendor payment".into(),
        ));
    }
    let Some(target) = vendor_payments::get_by_id(&mut cx.tx, duplicate_of_id).await? else {
        return Err(CommandError::refused(
            "duplicate_of_not_found",
            "duplicate_of_vendor_payment_id does not exist in this company",
        ));
    };
    if target.payment.status == VendorPaymentStatus::Void {
        return Err(CommandError::refused(
            "duplicate_of_void",
            "duplicate_of_vendor_payment_id cannot reference a void vendor payment",
        ));
    }
    if target.payment.contact_id != contact_id {
        return Err(CommandError::refused(
            "different_vendor",
            "duplicate_of_vendor_payment_id belongs to a different vendor",
        ));
    }
    Ok(target.payment)
}

/// Recomputes and persists `amount_paid_cents` and `balance_due_cents` on a
/// locked posted bill strictly from its active applications (vendor payments +
/// debit notes, never touching document totals), returning the updated bill
/// alongside its derived `payment_queued` / `payment_status`.
pub async fn recompute_and_save_bill_balances(
    cx: &mut Cx<'_>,
    bill: &Bill,
) -> Result<(Bill, RecomputedBillPaymentState), CommandError> {
    let active_payments = vendor_payments::active_applied_sum_for_bill(&mut cx.tx, bill.id).await?;
    let active_debits = debit_notes::active_applied_sum_for_bill(&mut cx.tx, bill.id).await?;
    let has_pending_payment = vendor_payments::bill_has_pending_payment(&mut cx.tx, bill.id).await?;

    let state = vendor_payment::recompute_bill_payment_state(
        bill.total_cents,
        bill.status,
        active_payments,
        active_debits,
        has_pending_payment,
    )
    .map_err(validation_err)?;

    let updated = bills::update_payment_balances(
        &mut cx.tx,
        bill.id,
        state.amount_paid_cents,
        state.balance_due_cents,
        cx.now,
    )
    .await
    .map_err(bill_write_err)?
    .ok_or_else(|| CommandError::conflict_with("bill_not_payable", "bill is no longer posted", Map::new()))?;

    Ok((updated, state))
}

/// Shared single payable-bill loader for both `vendor_payment.apply` and
/// `debit_note.apply`:
/// - Ensures every requested bill exists in `bill_by_id`.
/// - Loads both active vendor-payment applications (`bill_applications`) and
///   active debit-note applications (`debit_note_applications`) for each bill.
/// - Returns [`BillApplicationTarget`]s checked against the single
///   [`check_bill_payable_for_application`] /
///   [`vendor_payment::ensure_bill_payable_for_application`] rule.
pub async fn load_payable_bill_targets(
    cx: &mut Cx<'_>,
    bill_by_id: &HashMap<Uuid, &Bill>,
    items: &[(Uuid, Cents)],
) -> Result<Vec<BillApplicationTarget>, CommandError> {
    let mut missing = Vec::new();
    for &(bill_id, _) in items {
        if !bill_by_id.contains_key(&bill_id) {
            missing.push(bill_id.to_string());
        }
    }
    if !missing.is_empty() {
        return Err(CommandError::refused(
            "bill_not_found",
            format!("bill(s) not found: {}", missing.join(", ")),
        ));
    }

    let mut targets = Vec::with_capacity(items.len());
    for &(bill_id, amount) in items {
        let bill = bill_by_id[&bill_id];
        let active_bill_payments = vendor_payments::active_applied_sum_for_bill(&mut cx.tx, bill.id).await?;
        let active_bill_debits = debit_notes::active_applied_sum_for_bill(&mut cx.tx, bill.id).await?;
        targets.push(BillApplicationTarget {
            bill_id: bill.id,
            amount,
            bill_status: bill.status,
            bill_contact_id: bill.contact_id,
            bill_total_cents: bill.total_cents,
            active_payment_applied_cents: active_bill_payments,
            active_debit_applied_cents: active_bill_debits,
        });
    }

    let bill_ids: Vec<Uuid> = items.iter().map(|&(bill_id, _)| bill_id).collect();
    ap_ownership::guard(
        cx,
        GuardTarget::Bills(&bill_ids),
        GuardAction::BillSettle,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    Ok(targets)
}

/// Shared single payable-bill rule exposed from `commands/vendor_payment.rs`
/// so vendor payments and vendor debit notes enforce identical eligibility.
pub fn check_bill_payable_for_application(
    target: &BillApplicationTarget,
    expected_contact_id: Uuid,
) -> Result<(), CommandError> {
    vendor_payment::ensure_bill_payable_for_application(target, expected_contact_id).map_err(app_err)
}

/// Locks every bill referenced by active applications of `vendor_payment_id`
/// in ascending ID order and recomputes their payment balances and statuses.
async fn recompute_bills_for_payment(
    cx: &mut Cx<'_>,
    vendor_payment_id: Uuid,
) -> Result<Vec<(Bill, RecomputedBillPaymentState)>, CommandError> {
    let active_apps = vendor_payments::list_active_applications_for_payment(&mut cx.tx, vendor_payment_id).await?;
    let mut bill_ids: Vec<Uuid> = active_apps.iter().map(|a| a.bill_id).collect();
    bill_ids.sort();
    bill_ids.dedup();
    if bill_ids.is_empty() {
        return Ok(Vec::new());
    }
    let locked_bills = bills::get_many_for_update(&mut cx.tx, &bill_ids).await?;
    let mut out = Vec::with_capacity(locked_bills.len());
    for b in &locked_bills {
        if b.status == visibooks_domain::bill::BillStatus::Posted {
            out.push(recompute_and_save_bill_balances(cx, b).await?);
        }
    }
    Ok(out)
}

// ── A/P & Clearing GL posting (#89) ───────────────────────────────────────────

/// Resolves the Accounts Payable control account:
/// 1. `company_settings.ap_account_id` (must exist, be active, liability, `accounts_payable`)
/// 2. First active liability account with `sub_type = 'accounts_payable'`
/// 3. Never auto-creates an account.
async fn resolve_ap_account(cx: &mut Cx<'_>, configured_id: Option<Uuid>) -> Result<Option<Account>, CommandError> {
    if let Some(id) = configured_id {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
            return Err(CommandError::refused(
                "ap_account_missing",
                "No accounts payable account",
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "ap_account_inactive",
                format!("configured accounts payable account '{}' is inactive", acct.name),
            ));
        }
        if acct.account_type != AccountType::Liability || acct.sub_type != Some(AccountSubType::AccountsPayable) {
            return Err(CommandError::refused(
                "invalid_ap_account",
                "accounts payable account must be a liability account with sub_type accounts_payable",
            ));
        }
        return Ok(Some(acct));
    }
    Ok(vendor_payments::find_default_ap_account(&mut cx.tx).await?)
}

/// Posts the clearing GL entry (`Dr A/P / Cr payment clearing`) for a vendor
/// payment inside the caller's transaction, failing atomically on any rule or
/// journal posting refusal. Shared by [`post_clearing_gl_in_savepoint`] and
/// Payvy vendor-payment recording (`payvy.post_vendor_payment`).
pub(crate) async fn post_clearing_gl_entry_in_tx(
    cx: &mut Cx<'_>,
    vendor_payment_id: Uuid,
    contact_id: Uuid,
    vendor_name: &str,
    paid_on: NaiveDate,
    applied_amount: Cents,
) -> Result<Option<Uuid>, CommandError> {
    if applied_amount <= Cents::ZERO {
        return Ok(None);
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting vendor payment entries",
        ));
    };

    if paid_on < ledger_start_date {
        return Err(CommandError::refused(
            "period_closed",
            format!("payment date {paid_on} precedes the ledger start date {ledger_start_date}"),
        ));
    }

    let ap_account = resolve_ap_account(cx, company_settings.ap_account_id).await?;
    let ap_account_id = ap_account.map(|a| a.id);
    if ap_account_id.is_none() {
        return Err(CommandError::refused(
            "ap_account_missing",
            "No accounts payable account",
        ));
    }

    // Reuse the single payment clearing resolver so customer and
    // vendor payments always share the exact same clearing account.
    let clearing = payment_cmd::resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;

    let built = vendor_payment::build_vendor_payment_gl_entry(&VendorPaymentGlInput {
        vendor_payment_id,
        contact_id,
        vendor_name,
        paid_on,
        applied_amount,
        ap_account_id,
        clearing_account_id: Some(clearing.id),
        clearing_account_sub_type: clearing.sub_type,
    })
    .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let Some(built) = built else {
        return Ok(None);
    };

    let period = period_cmd::find_or_create_open_period_for_date(cx, built.entry_date)
        .await
        .map_err(map_period_closed)?;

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
}

/// Attempts to post the clearing GL entry (`Dr A/P / Cr payment clearing`) for
/// `payment_row` inside a Postgres savepoint. On business failure (closed
/// period, missing AP account, missing/bank clearing account, missing ledger
/// start date), the savepoint rolls back so no orphan draft entry is left
/// behind, and `gl_status = 'failed'` + truncated `gl_error` are recorded on
/// the vendor payment so `applied_payments_reached_the_ledger` flags it and
/// `vendor_payment.post_gl` can retry cleanly.
async fn post_clearing_gl_in_savepoint(
    cx: &mut Cx<'_>,
    payment_row: &VendorPayment,
    vendor_name: &str,
    applied_amount: Cents,
) -> Result<(VendorPayment, Option<Uuid>, Option<String>), CommandError> {
    if payment_row.journal_entry_id.is_some() || applied_amount <= Cents::ZERO {
        return Ok((
            payment_row.clone(),
            payment_row.journal_entry_id,
            payment_row.gl_error.clone(),
        ));
    }

    let vendor_payment_id = payment_row.id;
    let contact_id = payment_row.contact_id;
    let paid_on = payment_row.paid_at.date_naive();
    let vendor_owned = vendor_name.to_owned();

    let attempt = cx
        .in_savepoint("vendor_payment_post_gl", |cx| {
            Box::pin(async move {
                post_clearing_gl_entry_in_tx(
                    cx,
                    vendor_payment_id,
                    contact_id,
                    &vendor_owned,
                    paid_on,
                    applied_amount,
                )
                .await
            })
        })
        .await;

    match attempt {
        Ok(Some(je_id)) => {
            let updated = vendor_payments::record_gl_posted(&mut cx.tx, vendor_payment_id, je_id, cx.now)
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("vendor_payment"))?;
            cx.emit(
                "vendor_payment.gl_posted",
                Some(vendor_payment_id),
                json!({
                    "payment_id": vendor_payment_id,
                    "vendor_payment_id": vendor_payment_id,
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
            let msg = vendor_payment::truncate_gl_error(&err.to_string());
            let updated = vendor_payments::record_gl_failure(&mut cx.tx, vendor_payment_id, &msg, cx.now)
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("vendor_payment"))?;
            cx.emit(
                "vendor_payment.gl_failed",
                Some(vendor_payment_id),
                json!({
                    "payment_id": vendor_payment_id,
                    "vendor_payment_id": vendor_payment_id,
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
    status: Option<VendorPaymentStatus>,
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

    let rows = vendor_payments::list(
        &mut cx.tx,
        VendorPaymentFilter {
            contact_id: input.contact_id,
            from: input.from,
            to: input.to,
            status: input.status,
            limit,
        },
    )
    .await?;

    let ids: Vec<Uuid> = rows.iter().map(|r| r.payment.id).collect();
    let apps = vendor_payments::list_active_applications_for_payments(&mut cx.tx, &ids).await?;
    let mut apps_by_payment: HashMap<Uuid, Vec<BillApplicationWithBill>> = HashMap::new();
    for app in apps {
        apps_by_payment
            .entry(app.application.vendor_payment_id)
            .or_default()
            .push(app);
    }

    let serialized: Vec<SerializedVendorPaymentSummary> = rows
        .into_iter()
        .map(|row| {
            let pid = row.payment.id;
            let active = apps_by_payment.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
            serialize_payment_summary(row.payment, row.contact_name, active)
        })
        .collect();

    Ok(json!({
        "count": serialized.len(),
        "vendor_payments": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let detail = load_payment_detail(cx, input.id).await?;
    Ok(json!({ "vendor_payment": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    contact_id: Uuid,
    paid_at: String,
    amount_cents: Cents,
    currency: Option<String>,
    method: Option<VendorPaymentMethod>,
    status: Option<VendorPaymentStatus>,
    payment_reference: Option<String>,
    notes: Option<String>,
    duplicate_of_vendor_payment_id: Option<Uuid>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
}

async fn record(cx: &mut Cx<'_>, input: RecordInput) -> Result<Value, CommandError> {
    let paid_at = parse_paid_at(&input.paid_at)?;
    let amount_cents = vendor_payment::validate_amount(input.amount_cents).map_err(validation_err)?;
    let currency = vendor_payment::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let method = input.method.unwrap_or_default();
    let status = input.status.unwrap_or(VendorPaymentStatus::Confirmed);
    if status == VendorPaymentStatus::Void {
        return Err(CommandError::Invalid(
            "cannot record a vendor payment with status void; record as pending or confirmed".into(),
        ));
    }

    let payment_reference = vendor_payment::normalize_optional_text(
        input.payment_reference.as_deref(),
        "payment_reference",
        MAX_REFERENCE_CHARS,
    )
    .map_err(validation_err)?;
    let notes = vendor_payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
        .map_err(validation_err)?;
    let originated_from = vendor_payment::normalize_optional_text(
        input.originated_from.as_deref(),
        "originated_from",
        MAX_ORIGINATED_FROM_CHARS,
    )
    .map_err(validation_err)?;
    let external_source = vendor_payment::normalize_optional_text(
        input.external_source.as_deref(),
        "external_source",
        MAX_EXTERNAL_CHARS,
    )
    .map_err(validation_err)?;
    let external_id =
        vendor_payment::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?;

    let _contact_name = ensure_contact(cx, input.contact_id, false).await?;
    if let Some(dup_id) = input.duplicate_of_vendor_payment_id {
        ensure_duplicate_target(cx, None, input.contact_id, dup_id).await?;
    }

    let created = vendor_payments::create(
        &mut cx.tx,
        cx.company_id,
        NewVendorPayment {
            contact_id: input.contact_id,
            paid_at,
            amount_cents,
            currency: &currency,
            method,
            status,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            duplicate_of_vendor_payment_id: input.duplicate_of_vendor_payment_id,
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit(
        "vendor_payment.recorded",
        Some(created.id),
        json!({
            "payment_id": created.id,
            "vendor_payment_id": created.id,
            "contact_id": created.contact_id,
            "amount_cents": created.amount_cents,
            "currency": created.currency,
            "method": created.method,
            "status": created.status,
            "paid_on": created.paid_at.date_naive().to_string(),
            "paid_at": created.paid_at.to_rfc3339(),
        }),
    )
    .await?;

    // Outbound `books.vendor_payment.created` webhooks are dispatched
    // post-commit from the committed `vendor_payment.recorded` event row.

    let detail = load_payment_detail(cx, created.id).await?;
    Ok(json!({ "vendor_payment": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    paid_at: Option<String>,
    amount_cents: Option<Cents>,
    currency: Option<String>,
    method: Option<VendorPaymentMethod>,
    status: Option<VendorPaymentStatus>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    payment_reference: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    duplicate_of_vendor_payment_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    originated_from: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = vendor_payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    if before.status == VendorPaymentStatus::Void {
        return Err(CommandError::conflict_with(
            "vendor_payment_void",
            "void vendor payments cannot be updated",
            Map::new(),
        ));
    }

    let active_applied = vendor_payments::active_applied_sum_for_payment(&mut cx.tx, before.id).await?;
    let has_apps = active_applied > Cents::ZERO;
    let has_gl = before.journal_entry_id.is_some();

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let paid_at = match input.paid_at {
        Some(ref raw) => parse_paid_at(raw)?,
        None => before.paid_at,
    };
    let amount_cents = match input.amount_cents {
        Some(a) => vendor_payment::validate_amount(a).map_err(validation_err)?,
        None => before.amount_cents,
    };
    let currency = match input.currency {
        Some(ref raw) => vendor_payment::normalize_currency(Some(raw)).map_err(validation_err)?,
        None => before.currency.clone(),
    };
    let method = input.method.unwrap_or(before.method);
    let status = input.status.unwrap_or(before.status);
    if status == VendorPaymentStatus::Void {
        return Err(CommandError::refused(
            "use_vendor_payment_void",
            "use vendor_payment.void to void a vendor payment",
        ));
    }
    let duplicate_of_vendor_payment_id = input
        .duplicate_of_vendor_payment_id
        .unwrap_or(before.duplicate_of_vendor_payment_id);

    let payment_reference = match input.payment_reference {
        Some(raw) => vendor_payment::normalize_optional_text(raw.as_deref(), "payment_reference", MAX_REFERENCE_CHARS)
            .map_err(validation_err)?,
        None => before.payment_reference.clone(),
    };
    let notes = match input.notes {
        Some(raw) => {
            vendor_payment::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?
        }
        None => before.notes.clone(),
    };
    let originated_from = match input.originated_from {
        Some(raw) => {
            vendor_payment::normalize_optional_text(raw.as_deref(), "originated_from", MAX_ORIGINATED_FROM_CHARS)
                .map_err(validation_err)?
        }
        None => before.originated_from.clone(),
    };
    let external_source = match input.external_source {
        Some(raw) => vendor_payment::normalize_optional_text(raw.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => vendor_payment::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    if has_gl
        && (contact_id != before.contact_id
            || paid_at != before.paid_at
            || amount_cents != before.amount_cents
            || currency != before.currency
            || status != before.status)
    {
        return Err(CommandError::refused(
            "vendor_payment_gl_posted",
            "cannot modify financial fields after the vendor payment's journal entry has posted; void the payment instead",
        ));
    }

    if has_apps {
        if contact_id != before.contact_id {
            return Err(CommandError::refused(
                "vendor_payment_has_applications",
                "cannot change contact_id while active bill applications exist",
            ));
        }
        if currency != before.currency {
            return Err(CommandError::refused(
                "vendor_payment_has_applications",
                "cannot change currency while active bill applications exist",
            ));
        }
        if before.status == VendorPaymentStatus::Confirmed && status == VendorPaymentStatus::Pending {
            return Err(CommandError::refused(
                "vendor_payment_has_applications",
                "cannot revert a confirmed vendor payment with active bill applications to pending",
            ));
        }
        if amount_cents < active_applied {
            return Err(CommandError::refused(
                "amount_below_applied",
                format!(
                    "vendor payment amount ({amount_cents}) cannot be less than already applied amount ({active_applied})"
                ),
            ));
        }
    }

    if contact_id != before.contact_id {
        ensure_contact(cx, contact_id, false).await?;
    }
    if let Some(dup_id) = duplicate_of_vendor_payment_id
        && (duplicate_of_vendor_payment_id != before.duplicate_of_vendor_payment_id || contact_id != before.contact_id)
    {
        ensure_duplicate_target(cx, Some(before.id), contact_id, dup_id).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "contact_id", &before.contact_id, &contact_id);
    record_change(&mut changes, "paid_at", &before.paid_at, &paid_at);
    record_change(&mut changes, "amount_cents", &before.amount_cents, &amount_cents);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(&mut changes, "method", &before.method, &method);
    record_change(&mut changes, "status", &before.status, &status);
    record_change(
        &mut changes,
        "payment_reference",
        &before.payment_reference,
        &payment_reference,
    );
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(
        &mut changes,
        "duplicate_of_vendor_payment_id",
        &before.duplicate_of_vendor_payment_id,
        &duplicate_of_vendor_payment_id,
    );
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
        return Err(CommandError::NoChange("vendor_payment.update"));
    }

    let updated = vendor_payments::update(
        &mut cx.tx,
        before.id,
        UpdateVendorPayment {
            contact_id,
            paid_at,
            amount_cents,
            currency: &currency,
            method,
            status,
            payment_reference: payment_reference.as_deref(),
            notes: notes.as_deref(),
            duplicate_of_vendor_payment_id,
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("vendor_payment_void", "vendor payment is void", Map::new()))?;

    // If the payment transitioned pending -> confirmed, recompute every bill it
    // pays so any bills waiting on confirmation close now.
    let recomputed_bills =
        if before.status == VendorPaymentStatus::Pending && updated.status == VendorPaymentStatus::Confirmed {
            recompute_bills_for_payment(cx, updated.id).await?
        } else {
            Vec::new()
        };

    cx.emit(
        "vendor_payment.updated",
        Some(updated.id),
        json!({
            "payment_id": updated.id,
            "vendor_payment_id": updated.id,
            "changes": changes,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, updated.id).await?;
    let bills_out: Vec<SerializedAffectedBill> = recomputed_bills
        .iter()
        .map(|(b, s)| serialize_affected_bill(b, *s))
        .collect();
    Ok(json!({
        "vendor_payment": detail,
        "bills": bills_out,
    }))
}

async fn confirm(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = vendor_payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    match before.status {
        VendorPaymentStatus::Void => {
            return Err(CommandError::conflict_with(
                "vendor_payment_void",
                "void vendor payments cannot be confirmed",
                Map::new(),
            ));
        }
        VendorPaymentStatus::Confirmed => {
            return Err(CommandError::conflict_with(
                "vendor_payment_already_confirmed",
                "vendor payment is already confirmed",
                Map::new(),
            ));
        }
        VendorPaymentStatus::Pending => {}
    }

    let confirmed = vendor_payments::mark_confirmed(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| {
            CommandError::conflict_with(
                "vendor_payment_already_confirmed",
                "vendor payment is no longer pending",
                Map::new(),
            )
        })?;

    let recomputed_bills = recompute_bills_for_payment(cx, confirmed.id).await?;

    let mut paid_bills_payloads = Vec::new();
    let mut bills_out = Vec::with_capacity(recomputed_bills.len());
    for (b, state) in &recomputed_bills {
        bills_out.push(serialize_affected_bill(b, *state));
        if state.payment_status == Some(BillPaymentStatus::Closed) {
            paid_bills_payloads.push(vendor_payment::build_bill_paid_payload(
                b.id,
                b.bill_number.as_deref(),
                b.vendor_invoice_number.as_deref(),
                b.external_id.as_deref(),
                b.external_source.as_deref(),
                b.total_cents,
                b.contact_id,
                confirmed.paid_at,
            ));
        }
    }

    cx.emit(
        "vendor_payment.confirmed",
        Some(confirmed.id),
        json!({
            "payment_id": confirmed.id,
            "vendor_payment_id": confirmed.id,
            "contact_id": confirmed.contact_id,
            "paid_on": confirmed.paid_at.date_naive().to_string(),
            "paid_at": confirmed.paid_at.to_rfc3339(),
            "paid_bills": paid_bills_payloads,
        }),
    )
    .await?;

    let origin = confirmed
        .originated_from
        .as_deref()
        .or(confirmed.external_source.as_deref());
    for paid_bill in &paid_bills_payloads {
        let bill_id = paid_bill["bill_id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        cx.emit(
            "bill.paid",
            bill_id,
            json!({
                "bill_paid": paid_bill,
                "originated_from": origin,
            }),
        )
        .await?;
    }

    // Outbound `books.bill.paid` webhooks are dispatched post-commit from the
    // committed `bill.paid` event-log rows (`webhook_worker`).

    let detail = load_payment_detail(cx, confirmed.id).await?;
    Ok(json!({
        "vendor_payment": detail,
        "bills": bills_out,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyItemInput {
    bill_id: Uuid,
    amount_cents: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInput {
    vendor_payment_id: Option<Uuid>,
    duplicate_of_vendor_payment_id: Option<Uuid>,
    #[serde(default)]
    applications: Vec<ApplyItemInput>,
    contact_id: Option<Uuid>,
    paid_at: Option<String>,
    amount_cents: Option<Cents>,
    currency: Option<String>,
    method: Option<VendorPaymentMethod>,
    payment_reference: Option<String>,
    notes: Option<String>,
    applied_on: Option<NaiveDate>,
    #[serde(default)]
    post_gl: bool,
    notify_vendor: Option<bool>,
    imported_transaction_id: Option<Uuid>,
    evidence: Option<Value>,
}

impl ApplyInput {
    fn has_new_payment_fields(&self) -> bool {
        self.contact_id.is_some()
            || self.paid_at.is_some()
            || self.amount_cents.is_some()
            || self.currency.is_some()
            || self.method.is_some()
            || self.payment_reference.is_some()
            || self.notes.is_some()
    }
}

fn build_new_payment_notes(
    caller_notes: Option<String>,
    twin_id: Option<Uuid>,
    imported_transaction_id: Option<Uuid>,
) -> Result<Option<String>, CommandError> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(n) = caller_notes {
        parts.push(n);
    }
    if let Some(id) = twin_id {
        parts.push(format!("Duplicate of vendor payment {id}"));
    }
    if let Some(txn_id) = imported_transaction_id {
        parts.push(format!("imported transaction {txn_id}"));
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let joined = parts.join(" — ");
    vendor_payment::normalize_optional_text(Some(&joined), "notes", MAX_NOTES_CHARS).map_err(validation_err)
}

/// Validates a batch of bill applications across all three `vendor_payment.apply`
/// shapes: missing bills, single vendor, matching currency, bill payability,
/// payment headroom (`exceeds_payment_amount`), and per-bill remaining balance
/// (`exceeds_bill_balance` with `details.applications` listing every offending
/// row).
#[allow(clippy::too_many_arguments)]
async fn validate_apply_batch(
    cx: &mut Cx<'_>,
    payment_status: VendorPaymentStatus,
    payment_contact_id: Uuid,
    payment_currency: &str,
    payment_amount: Cents,
    already_applied: Cents,
    existing_bill_ids: &HashSet<Uuid>,
    draws_down_existing: bool,
    locked_bills: &[Bill],
    items: &[ApplyItemInput],
) -> Result<(), CommandError> {
    let bill_by_id: HashMap<Uuid, &Bill> = locked_bills.iter().map(|b| (b.id, b)).collect();
    let requested_pairs: Vec<(Uuid, Cents)> = items.iter().map(|i| (i.bill_id, i.amount_cents)).collect();

    // Missing bills first (mirrors Rails `BILL_NOT_FOUND`).
    let mut missing = Vec::new();
    for &(bill_id, _) in &requested_pairs {
        if !bill_by_id.contains_key(&bill_id) {
            missing.push(bill_id.to_string());
        }
    }
    if !missing.is_empty() {
        return Err(CommandError::refused(
            "bill_not_found",
            format!("bill(s) not found: {}", missing.join(", ")),
        ));
    }

    // One payment settles one vendor (`MIXED_VENDORS` -> `mixed_vendors`,
    // `WRONG_VENDOR` -> `different_vendor`).
    let vendors: HashSet<Uuid> = locked_bills.iter().map(|b| b.contact_id).collect();
    if vendors.len() > 1 {
        return Err(CommandError::refused(
            "mixed_vendors",
            format!(
                "bills belong to {} different vendors; one payment settles one vendor",
                vendors.len()
            ),
        ));
    }
    if let Some(&bill_vendor_id) = vendors.iter().next()
        && bill_vendor_id != payment_contact_id
    {
        return Err(CommandError::refused(
            "different_vendor",
            format!("the bills belong to contact {bill_vendor_id}, not {payment_contact_id}"),
        ));
    }

    // Currency check across every apply path: amounts are cents of one
    // currency and never cross-apply across currencies.
    for item in items {
        let bill = bill_by_id[&item.bill_id];
        vendor_payment::ensure_bill_currency_matches(payment_currency, bill.id, &bill.currency).map_err(app_err)?;
    }

    let targets = load_payable_bill_targets(cx, &bill_by_id, &requested_pairs).await?;

    let requested_sum = Cents(items.iter().map(|i| i.amount_cents.0).sum());
    let validation = vendor_payment::validate_bill_application_batch(
        payment_status,
        payment_contact_id,
        payment_amount,
        already_applied,
        existing_bill_ids,
        &targets,
    );

    match validation {
        Ok(_) => Ok(()),
        Err(BillApplicationError::ExceedsPaymentAmount { .. }) => {
            let msg = if draws_down_existing {
                let avail = vendor_payment::unapplied_cents(payment_amount, already_applied);
                format!(
                    "applications total {} exceeds the payment's unapplied balance of {}",
                    requested_sum.0, avail.0
                )
            } else {
                format!(
                    "applications total {} exceeds the payment of {}",
                    requested_sum.0, payment_amount.0
                )
            };
            Err(CommandError::refused("exceeds_payment_amount", msg))
        }
        Err(BillApplicationError::ExceedsBillBalance { .. }) => {
            // Collect EVERY over-applying row (not just the first) so callers
            // receive the full offending list in `details.applications`.
            let mut over = Vec::new();
            for target in &targets {
                let already_settled = target
                    .active_payment_applied_cents
                    .0
                    .saturating_add(target.active_debit_applied_cents.0);
                let balance_before = Cents(target.bill_total_cents.0.saturating_sub(already_settled));
                if target.amount > balance_before {
                    let bill = bill_by_id[&target.bill_id];
                    let balance_after = Cents(balance_before.0.saturating_sub(target.amount.0));
                    over.push(json!({
                        "bill_id": bill.id,
                        "bill_number": bill.bill_number,
                        "vendor_invoice_number": bill.vendor_invoice_number,
                        "issue_date": bill.issue_date,
                        "total_cents": bill.total_cents,
                        "balance_before_cents": balance_before,
                        "applying_cents": target.amount,
                        "balance_after_cents": balance_after,
                        "over_applies": true,
                        "gl_recorded": bill.journal_entry_id.is_some(),
                    }));
                }
            }
            let mut extra = Map::new();
            extra.insert("details".to_owned(), json!({ "applications": over }));
            Err(CommandError::refused_with(
                "exceeds_bill_balance",
                format!("{} application(s) exceed the bill's remaining balance", over.len()),
                extra,
            ))
        }
        Err(other) => Err(app_err(other)),
    }
}

async fn apply(cx: &mut Cx<'_>, input: ApplyInput) -> Result<Value, CommandError> {
    if input.vendor_payment_id.is_some() && input.duplicate_of_vendor_payment_id.is_some() {
        return Err(CommandError::refused(
            "duplicate_of_conflict",
            "duplicate_of_vendor_payment_id describes a new payment; it cannot be combined with vendor_payment_id",
        ));
    }

    if input.vendor_payment_id.is_some() && input.has_new_payment_fields() {
        return Err(CommandError::Invalid(
            "cannot combine vendor_payment_id with new-payment fields".into(),
        ));
    }

    // Vendor remittance confirmation emails belong to Payvy; refuse
    // `notify_vendor: true` clearly rather than silently ignoring it.
    if input.notify_vendor == Some(true) {
        return Err(CommandError::refused(
            "notify_vendor_unsupported",
            "notify_vendor=true is not supported; vendor remittance emails belong to Payvy",
        ));
    }

    if input.applications.is_empty() && input.duplicate_of_vendor_payment_id.is_none() {
        return Err(CommandError::refused(
            "no_applications",
            "applications is required, unless recording a duplicate payment as credit (duplicate_of_vendor_payment_id)",
        ));
    }

    let mut unique_bill_ids = Vec::with_capacity(input.applications.len());
    let mut seen_req = HashSet::with_capacity(input.applications.len());
    let mut requested_sum = Cents::ZERO;
    for item in &input.applications {
        if !seen_req.insert(item.bill_id) {
            return Err(app_err(BillApplicationError::DuplicateBill { bill_id: item.bill_id }));
        }
        if item.amount_cents <= Cents::ZERO {
            return Err(app_err(BillApplicationError::NonPositiveAmount));
        }
        requested_sum = requested_sum
            .checked_add(item.amount_cents)
            .ok_or_else(|| app_err(BillApplicationError::Overflow))?;
        unique_bill_ids.push(item.bill_id);
    }
    unique_bill_ids.sort();

    let mut evidence_map = match input.evidence {
        Some(Value::Object(m)) => m,
        Some(_) => return Err(CommandError::Invalid("evidence must be a JSON object".into())),
        None => Map::new(),
    };
    if let Some(txn_id) = input.imported_transaction_id {
        evidence_map.insert("imported_transaction_id".to_owned(), json!(txn_id));
    }
    if matches!(cx.actor, Actor::Agent { .. }) {
        evidence_map
            .entry("source".to_owned())
            .or_insert_with(|| json!("agent.apply_vendor_payment"));
        evidence_map
            .entry("request_id".to_owned())
            .or_insert_with(|| json!(visibooks_store::new_id().to_string()));
    }
    let evidence = Value::Object(evidence_map);

    let (payment_row, locked_bills, already_applied, draws_down_existing, unapplied_before) = if let Some(vp_id) =
        input.vendor_payment_id
    {
        // Shape 1: draw down an existing vendor payment's unapplied remainder.
        // Canonical lock order: lock vendor_payment FIRST, then bills in ascending ID order.
        let payment_row = vendor_payments::get_for_update(&mut cx.tx, vp_id)
            .await?
            .ok_or(CommandError::NotFound("vendor_payment"))?;

        if payment_row.status == VendorPaymentStatus::Void {
            return Err(app_err(BillApplicationError::PaymentVoid));
        }
        if input.post_gl && payment_row.status == VendorPaymentStatus::Pending {
            return Err(CommandError::refused(
                "vendor_payment_pending",
                "pending vendor payments cannot post a clearing GL entry until confirmed",
            ));
        }
        if payment_row.journal_entry_id.is_some() {
            return Err(CommandError::refused(
                "vendor_payment_already_posted",
                "this vendor payment has already posted its clearing ledger entry; void and record it again to change its applications",
            ));
        }

        let locked_bills = bills::get_many_for_update(&mut cx.tx, &unique_bill_ids).await?;
        let existing_apps = vendor_payments::list_active_applications_for_payment(&mut cx.tx, payment_row.id).await?;
        let already_applied = Cents(existing_apps.iter().map(|a| a.amount_cents.0).sum());
        let unapplied_before = vendor_payment::unapplied_cents(payment_row.amount_cents, already_applied);
        if unapplied_before <= Cents::ZERO {
            return Err(CommandError::refused(
                "no_credit",
                format!("vendor payment {} has no unapplied balance", payment_row.id),
            ));
        }
        let existing_bill_ids: HashSet<Uuid> = existing_apps.into_iter().map(|a| a.bill_id).collect();

        validate_apply_batch(
            cx,
            payment_row.status,
            payment_row.contact_id,
            &payment_row.currency,
            payment_row.amount_cents,
            already_applied,
            &existing_bill_ids,
            true,
            &locked_bills,
            &input.applications,
        )
        .await?;

        (payment_row, locked_bills, already_applied, true, Some(unapplied_before))
    } else if let Some(twin_id) = input.duplicate_of_vendor_payment_id {
        // Shape 2: typed duplicate payment recorded as credit on account
        // (and optionally applied to bills in the same transaction — never a compensating delete).
        let Some(twin_found) = vendor_payments::get_by_id(&mut cx.tx, twin_id).await? else {
            return Err(CommandError::refused(
                "duplicate_of_not_found",
                "duplicate_of_vendor_payment_id does not exist in this company",
            ));
        };
        let twin = twin_found.payment;
        if twin.status == VendorPaymentStatus::Void {
            return Err(CommandError::refused(
                "duplicate_of_void",
                "duplicate_of_vendor_payment_id cannot reference a void vendor payment",
            ));
        }
        if let Some(cid) = input.contact_id
            && cid != twin.contact_id
        {
            return Err(CommandError::refused(
                "different_vendor",
                format!(
                    "vendor payment {} belongs to contact {}, not {}",
                    twin.id, twin.contact_id, cid
                ),
            ));
        }
        let contact_id = twin.contact_id;
        let _contact_name = ensure_contact(cx, contact_id, false).await?;

        let amount_cents = match input.amount_cents {
            Some(a) if a <= Cents::ZERO => {
                return Err(CommandError::refused(
                    "invalid_amount",
                    "amount_cents must be greater than zero",
                ));
            }
            Some(a) => a,
            None if requested_sum > Cents::ZERO => requested_sum,
            None => {
                return Err(CommandError::refused(
                    "invalid_amount",
                    "amount_cents must be greater than zero",
                ));
            }
        };
        let paid_at = match input.paid_at {
            Some(ref raw) => parse_paid_at(raw)?,
            None => cx.now,
        };
        // A duplicate repeats the twin's money: it defaults to the twin's currency
        // (never silently to USD), and an explicit different currency is refused.
        let currency =
            vendor_payment::normalize_currency(Some(input.currency.as_deref().unwrap_or(twin.currency.as_str())))
                .map_err(validation_err)?;
        if !currency.eq_ignore_ascii_case(&twin.currency) {
            return Err(CommandError::refused(
                "currency_mismatch",
                format!(
                    "a duplicate of vendor payment {} must be in its currency {}, not {}",
                    twin.id, twin.currency, currency
                ),
            ));
        }
        let method = input.method.unwrap_or_default();
        let payment_reference = vendor_payment::normalize_optional_text(
            input.payment_reference.as_deref(),
            "payment_reference",
            MAX_REFERENCE_CHARS,
        )
        .map_err(validation_err)?;
        let caller_notes = vendor_payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
            .map_err(validation_err)?;
        let notes = build_new_payment_notes(caller_notes, Some(twin.id), input.imported_transaction_id)?;

        // Lock and validate any bills BEFORE inserting the new duplicate payment.
        let locked_bills = if unique_bill_ids.is_empty() {
            Vec::new()
        } else {
            let locked = bills::get_many_for_update(&mut cx.tx, &unique_bill_ids).await?;
            validate_apply_batch(
                cx,
                VendorPaymentStatus::Confirmed,
                contact_id,
                &currency,
                amount_cents,
                Cents::ZERO,
                &HashSet::new(),
                false,
                &locked,
                &input.applications,
            )
            .await?;
            locked
        };

        let created = vendor_payments::create(
            &mut cx.tx,
            cx.company_id,
            NewVendorPayment {
                contact_id,
                paid_at,
                amount_cents,
                currency: &currency,
                method,
                status: VendorPaymentStatus::Confirmed,
                payment_reference: payment_reference.as_deref(),
                notes: notes.as_deref(),
                duplicate_of_vendor_payment_id: Some(twin.id),
                originated_from: None,
                external_source: None,
                external_id: None,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        cx.emit(
            "vendor_payment.recorded",
            Some(created.id),
            json!({
                "payment_id": created.id,
                "vendor_payment_id": created.id,
                "contact_id": created.contact_id,
                "amount_cents": created.amount_cents,
                "currency": created.currency,
                "method": created.method,
                "status": created.status,
                "duplicate_of_vendor_payment_id": created.duplicate_of_vendor_payment_id,
                "paid_on": created.paid_at.date_naive().to_string(),
                "paid_at": created.paid_at.to_rfc3339(),
            }),
        )
        .await?;

        (created, locked_bills, Cents::ZERO, false, None)
    } else {
        // Shape 3 (issue #99): record a brand-new non-duplicate confirmed
        // vendor payment and apply it to bills in ONE transaction (no
        // create-then-delete compensation).
        let locked_bills = bills::get_many_for_update(&mut cx.tx, &unique_bill_ids).await?;
        let bill_by_id: HashMap<Uuid, &Bill> = locked_bills.iter().map(|b| (b.id, b)).collect();

        let mut missing = Vec::new();
        for item in &input.applications {
            if !bill_by_id.contains_key(&item.bill_id) {
                missing.push(item.bill_id.to_string());
            }
        }
        if !missing.is_empty() {
            return Err(CommandError::refused(
                "bill_not_found",
                format!("bill(s) not found: {}", missing.join(", ")),
            ));
        }

        let vendors: HashSet<Uuid> = locked_bills.iter().map(|b| b.contact_id).collect();
        if vendors.len() > 1 {
            return Err(CommandError::refused(
                "mixed_vendors",
                format!(
                    "bills belong to {} different vendors; one payment settles one vendor",
                    vendors.len()
                ),
            ));
        }
        let bill_vendor_id = *vendors.iter().next().expect("non-empty locked bills");
        if let Some(cid) = input.contact_id
            && cid != bill_vendor_id
        {
            return Err(CommandError::refused(
                "different_vendor",
                format!("the bills belong to contact {bill_vendor_id}, not {cid}"),
            ));
        }
        let contact_id = bill_vendor_id;
        let _contact_name = ensure_contact(cx, contact_id, true).await?;

        let amount_cents = match input.amount_cents {
            Some(a) if a <= Cents::ZERO => {
                return Err(CommandError::refused(
                    "invalid_amount",
                    "amount_cents must be greater than zero",
                ));
            }
            Some(a) => a,
            None => requested_sum,
        };
        let paid_at = match input.paid_at {
            Some(ref raw) => parse_paid_at(raw)?,
            None => cx.now,
        };
        let currency = vendor_payment::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
        let method = input.method.unwrap_or_default();
        let payment_reference = vendor_payment::normalize_optional_text(
            input.payment_reference.as_deref(),
            "payment_reference",
            MAX_REFERENCE_CHARS,
        )
        .map_err(validation_err)?;
        let caller_notes = vendor_payment::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
            .map_err(validation_err)?;
        let notes = build_new_payment_notes(caller_notes, None, input.imported_transaction_id)?;

        // Validate everything BEFORE inserting the payment so no half-made
        // payment row is ever written on refusal.
        validate_apply_batch(
            cx,
            VendorPaymentStatus::Confirmed,
            contact_id,
            &currency,
            amount_cents,
            Cents::ZERO,
            &HashSet::new(),
            false,
            &locked_bills,
            &input.applications,
        )
        .await?;

        let created = vendor_payments::create(
            &mut cx.tx,
            cx.company_id,
            NewVendorPayment {
                contact_id,
                paid_at,
                amount_cents,
                currency: &currency,
                method,
                status: VendorPaymentStatus::Confirmed,
                payment_reference: payment_reference.as_deref(),
                notes: notes.as_deref(),
                duplicate_of_vendor_payment_id: None,
                originated_from: None,
                external_source: None,
                external_id: None,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        cx.emit(
            "vendor_payment.recorded",
            Some(created.id),
            json!({
                "payment_id": created.id,
                "vendor_payment_id": created.id,
                "contact_id": created.contact_id,
                "amount_cents": created.amount_cents,
                "currency": created.currency,
                "method": created.method,
                "status": created.status,
                "paid_on": created.paid_at.date_naive().to_string(),
                "paid_at": created.paid_at.to_rfc3339(),
            }),
        )
        .await?;

        (created, locked_bills, Cents::ZERO, false, None)
    };

    let bill_by_id: HashMap<Uuid, &Bill> = locked_bills.iter().map(|b| (b.id, b)).collect();
    let batch_applied = requested_sum;

    let applied_on = input.applied_on.unwrap_or_else(|| payment_row.paid_at.date_naive());
    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let mut applied_rows = Vec::with_capacity(input.applications.len());
    let mut bills_out = Vec::with_capacity(input.applications.len());
    let mut event_apps = Vec::with_capacity(input.applications.len());
    let mut paid_bills_payloads = Vec::new();
    let mut bills_without_ledger_entry = 0usize;

    for item in &input.applications {
        let bill = bill_by_id[&item.bill_id];
        let balance_before = bill.balance_due_cents;
        let gl_recorded = bill.journal_entry_id.is_some();
        if !gl_recorded {
            bills_without_ledger_entry += 1;
        }

        let created_app = vendor_payments::create_application(
            &mut cx.tx,
            cx.company_id,
            NewBillApplication {
                vendor_payment_id: payment_row.id,
                bill_id: bill.id,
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

        let (updated_bill, state) = recompute_and_save_bill_balances(cx, bill).await?;
        let balance_after = updated_bill.balance_due_cents;

        if balance_after <= Cents::ZERO {
            let bill_paid = vendor_payment::build_bill_paid_payload(
                updated_bill.id,
                updated_bill.bill_number.as_deref(),
                updated_bill.vendor_invoice_number.as_deref(),
                updated_bill.external_id.as_deref(),
                updated_bill.external_source.as_deref(),
                updated_bill.total_cents,
                updated_bill.contact_id,
                payment_row.paid_at,
            );
            paid_bills_payloads.push(bill_paid);
        }

        // PaymentAuthorizations and vendor remittance emails do not exist in
        // the VisiBooks rebuild (they live in Payvy).

        applied_rows.push(json!({
            "id": created_app.id,
            "bill_id": updated_bill.id,
            "bill_number": updated_bill.bill_number,
            "vendor_invoice_number": updated_bill.vendor_invoice_number,
            "issue_date": updated_bill.issue_date,
            "applied_on": applied_on,
            "total_cents": updated_bill.total_cents,
            "balance_before_cents": balance_before,
            "applying_cents": item.amount_cents,
            "balance_after_cents": balance_after,
            "over_applies": false,
            "gl_recorded": gl_recorded,
            "payment_status": state.payment_status,
            "payment_queued": state.payment_queued,
        }));

        bills_out.push(serialize_affected_bill(&updated_bill, state));

        event_apps.push(json!({
            "application_id": created_app.id,
            "bill_id": updated_bill.id,
            "amount_cents": item.amount_cents,
            "applied_on": applied_on,
        }));
    }

    if !event_apps.is_empty() {
        cx.emit(
            "vendor_payment_applied",
            Some(payment_row.id),
            json!({
                "payment_id": payment_row.id,
                "vendor_payment_id": payment_row.id,
                "contact_id": payment_row.contact_id,
                "paid_on": payment_row.paid_at.date_naive().to_string(),
                "paid_at": payment_row.paid_at.to_rfc3339(),
                "amount_cents": payment_row.amount_cents,
                "applied_cents": batch_applied,
                "drew_down_existing": draws_down_existing,
                "duplicate_of_vendor_payment_id": payment_row.duplicate_of_vendor_payment_id,
                "imported_transaction_id": input.imported_transaction_id,
                "applications": event_apps,
                "paid_bills": paid_bills_payloads,
            }),
        )
        .await?;
    }

    let origin = payment_row
        .originated_from
        .as_deref()
        .or(payment_row.external_source.as_deref());
    for paid_bill in &paid_bills_payloads {
        let bill_id = paid_bill["bill_id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        cx.emit(
            "bill.paid",
            bill_id,
            json!({
                "bill_paid": paid_bill,
                "originated_from": origin,
            }),
        )
        .await?;
    }

    // Outbound `books.vendor_payment.applied` and `books.bill.paid` webhooks
    // are dispatched post-commit from the committed event log (`webhook_worker`).

    let total_active_applied = already_applied
        .checked_add(batch_applied)
        .ok_or_else(|| app_err(BillApplicationError::Overflow))?;

    let (final_payment, journal_entry_id, gl_error) = if input.post_gl && total_active_applied > Cents::ZERO {
        let vendor_name = contacts::get_by_id(&mut cx.tx, payment_row.contact_id)
            .await?
            .map(|c| c.name)
            .unwrap_or_default();
        post_clearing_gl_in_savepoint(cx, &payment_row, &vendor_name, total_active_applied).await?
    } else {
        (
            payment_row.clone(),
            payment_row.journal_entry_id,
            payment_row.gl_error.clone(),
        )
    };

    let detail = load_payment_detail(cx, final_payment.id).await?;
    let unapplied_after = vendor_payment::unapplied_cents(final_payment.amount_cents, total_active_applied);

    Ok(json!({
        "dry_run": cx.preview,
        "vendor_payment_id": final_payment.id,
        "draws_down_existing": draws_down_existing,
        "duplicate_of_vendor_payment_id": final_payment.duplicate_of_vendor_payment_id,
        "vendor_payment": detail,
        "contact_id": final_payment.contact_id,
        "paid_on": final_payment.paid_at.date_naive().to_string(),
        "paid_at": final_payment.paid_at.to_rfc3339(),
        "amount_cents": final_payment.amount_cents,
        "unapplied_before_cents": unapplied_before,
        "applied_cents": batch_applied,
        "unapplied_cents": unapplied_after,
        "notify_vendor": false,
        "posts_to_ledger": input.post_gl,
        "bills_without_ledger_entry": bills_without_ledger_entry,
        "applications": applied_rows,
        "bills": bills_out,
        "paid_bills": paid_bills_payloads,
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
    let reason = vendor_payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| END_REASON_UNAPPLIED.to_owned());

    let app = vendor_payments::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("bill_application"))?;

    // Canonical lock order: vendor_payment first, then bill.
    let payment_row = vendor_payments::get_for_update(&mut cx.tx, app.vendor_payment_id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;
    let bill_row = bills::get_for_update(&mut cx.tx, app.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if payment_row.status == VendorPaymentStatus::Void {
        return Err(CommandError::conflict_with(
            "vendor_payment_void",
            "cannot unapply from a void vendor payment",
            Map::new(),
        ));
    }

    let fresh_app = vendor_payments::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("bill_application"))?;
    if fresh_app.status != ApplicationStatus::Active {
        return Err(CommandError::conflict_with(
            "application_already_voided",
            "bill application is already voided",
            Map::new(),
        ));
    }

    if payment_row.journal_entry_id.is_some() {
        return Err(CommandError::refused(
            "vendor_payment_gl_posted",
            "cannot unapply from a vendor payment with a posted journal entry; void the payment to reverse its ledger entry",
        ));
    }

    let voided_on = cx.now.date_naive().max(fresh_app.applied_on);
    period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;

    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let voided_app = vendor_payments::void_application(
        &mut cx.tx,
        fresh_app.id,
        voided_by_kind,
        voided_by_id,
        &reason,
        voided_on,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with(
            "application_already_voided",
            "bill application is already voided",
            Map::new(),
        )
    })?;

    let (updated_bill, bill_state) = recompute_and_save_bill_balances(cx, &bill_row).await?;

    // If GL had previously failed and no active applications remain, clear the
    // failure marker so `applied_payments_reached_the_ledger` stops flagging it.
    let remaining_applied = vendor_payments::active_applied_sum_for_payment(&mut cx.tx, payment_row.id).await?;
    if remaining_applied == Cents::ZERO && payment_row.gl_status == Some(GlStatus::Failed) {
        vendor_payments::clear_gl_failure(&mut cx.tx, payment_row.id, cx.now)
            .await
            .map_err(write_err)?;
    }

    cx.emit(
        "vendor_payment.unapplied",
        Some(payment_row.id),
        json!({
            "payment_id": payment_row.id,
            "vendor_payment_id": payment_row.id,
            "application_id": voided_app.id,
            "bill_id": updated_bill.id,
            "amount_cents": voided_app.amount_cents,
            "reason": reason,
        }),
    )
    .await?;

    let detail = load_payment_detail(cx, payment_row.id).await?;
    Ok(json!({
        "vendor_payment": detail,
        "voided_application": serialize_application(
            voided_app,
            updated_bill.bill_number.clone(),
            updated_bill.vendor_invoice_number.clone(),
        ),
        "bill": serialize_affected_bill(&updated_bill, bill_state),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidInput {
    id: Uuid,
    reason: Option<String>,
    reversal_date: Option<NaiveDate>,
}

pub(crate) struct RecordApplyAndPostParams<'a> {
    pub contact_id: Uuid,
    pub vendor_name: &'a str,
    pub paid_on: NaiveDate,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: VendorPaymentMethod,
    pub payment_reference: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub applications: &'a [(Uuid, Cents)],
    pub locked_bills: &'a [Bill],
    pub evidence: &'a Value,
}

/// Records a confirmed vendor payment, applies it to the already-locked bills
/// (no vendor email), recomputes bill balances, and posts the clearing GL entry
/// (`Dr A/P / Cr payment clearing`) atomically inside the caller's transaction.
///
/// Any refusal (including clearing GL posting failures) returns `Err` so the
/// caller's outer transaction rolls back cleanly with no orphan rows.
pub(crate) async fn record_apply_and_post_in_tx(
    cx: &mut Cx<'_>,
    params: RecordApplyAndPostParams<'_>,
) -> Result<VendorPayment, CommandError> {
    let app_bill_ids: Vec<Uuid> = params.applications.iter().map(|&(id, _)| id).collect();
    ap_ownership::guard(
        cx,
        GuardTarget::Bills(&app_bill_ids),
        GuardAction::BillSettle,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    let paid_at = params
        .paid_on
        .and_hms_opt(0, 0, 0)
        .map(|ndt| Utc.from_utc_datetime(&ndt))
        .expect("valid midnight UTC");

    let created = vendor_payments::create(
        &mut cx.tx,
        cx.company_id,
        NewVendorPayment {
            contact_id: params.contact_id,
            paid_at,
            amount_cents: params.amount_cents,
            currency: params.currency,
            method: params.method,
            status: VendorPaymentStatus::Confirmed,
            payment_reference: params.payment_reference,
            notes: None,
            duplicate_of_vendor_payment_id: None,
            originated_from: None,
            external_source: params.external_source,
            external_id: params.external_id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit(
        "vendor_payment.recorded",
        Some(created.id),
        json!({
            "payment_id": created.id,
            "vendor_payment_id": created.id,
            "contact_id": created.contact_id,
            "amount_cents": created.amount_cents,
            "currency": created.currency,
            "method": created.method,
            "status": created.status,
            "paid_on": created.paid_at.date_naive().to_string(),
            "paid_at": created.paid_at.to_rfc3339(),
        }),
    )
    .await?;

    let bill_by_id: HashMap<Uuid, &Bill> = params.locked_bills.iter().map(|b| (b.id, b)).collect();
    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let mut event_apps = Vec::with_capacity(params.applications.len());
    let mut paid_bills_payloads = Vec::new();

    for &(bill_id, amount_cents) in params.applications {
        let bill = bill_by_id[&bill_id];
        let created_app = vendor_payments::create_application(
            &mut cx.tx,
            cx.company_id,
            NewBillApplication {
                vendor_payment_id: created.id,
                bill_id: bill.id,
                amount_cents,
                applied_on: params.paid_on,
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
                evidence: params.evidence,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        let (updated_bill, _state) = recompute_and_save_bill_balances(cx, bill).await?;
        if updated_bill.balance_due_cents <= Cents::ZERO {
            paid_bills_payloads.push(vendor_payment::build_bill_paid_payload(
                updated_bill.id,
                updated_bill.bill_number.as_deref(),
                updated_bill.vendor_invoice_number.as_deref(),
                updated_bill.external_id.as_deref(),
                updated_bill.external_source.as_deref(),
                updated_bill.total_cents,
                updated_bill.contact_id,
                created.paid_at,
            ));
        }

        event_apps.push(json!({
            "application_id": created_app.id,
            "bill_id": updated_bill.id,
            "amount_cents": amount_cents,
            "applied_on": params.paid_on,
        }));
    }

    if !event_apps.is_empty() {
        cx.emit(
            "vendor_payment_applied",
            Some(created.id),
            json!({
                "payment_id": created.id,
                "vendor_payment_id": created.id,
                "contact_id": created.contact_id,
                "paid_on": created.paid_at.date_naive().to_string(),
                "paid_at": created.paid_at.to_rfc3339(),
                "amount_cents": created.amount_cents,
                "applied_cents": params.amount_cents,
                "drew_down_existing": false,
                "duplicate_of_vendor_payment_id": Option::<Uuid>::None,
                "imported_transaction_id": Option::<Uuid>::None,
                "applications": event_apps,
                "paid_bills": paid_bills_payloads,
            }),
        )
        .await?;
    }

    let origin = created
        .originated_from
        .as_deref()
        .or(created.external_source.as_deref());
    for paid_bill in &paid_bills_payloads {
        let bill_id = paid_bill["bill_id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        cx.emit(
            "bill.paid",
            bill_id,
            json!({
                "bill_paid": paid_bill,
                "originated_from": origin,
            }),
        )
        .await?;
    }

    let je_id = post_clearing_gl_entry_in_tx(
        cx,
        created.id,
        created.contact_id,
        params.vendor_name,
        params.paid_on,
        params.amount_cents,
    )
    .await?
    .ok_or_else(|| CommandError::refused("gl_posting_failed", "Payment journal could not be posted"))?;

    let posted = vendor_payments::record_gl_posted(&mut cx.tx, created.id, je_id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    cx.emit(
        "vendor_payment.gl_posted",
        Some(posted.id),
        json!({
            "payment_id": posted.id,
            "vendor_payment_id": posted.id,
            "journal_entry_id": je_id,
            "applied_cents": params.amount_cents,
        }),
    )
    .await?;

    Ok(posted)
}

pub(crate) struct VoidedVendorPaymentOutcome {
    pub payment: VendorPayment,
    pub voided_count: usize,
    pub reversal_entry_id: Option<Uuid>,
    pub bills_out: Vec<Value>,
}

/// Voids a vendor payment inside the caller's transaction:
/// - refuses if a clearing settlement exists (`vendor_payment_settled`),
/// - locks affected bills in ascending ID order,
/// - reverses any posted clearing journal entry using the single period rule,
/// - voids each active bill application with `application_void_reason` (setting
///   `voided_on` and retaining full append-only history),
/// - marks the payment void, recomputes affected bills, and emits
///   `vendor_payment_voided`.
pub(crate) async fn void_vendor_payment_in_tx(
    cx: &mut Cx<'_>,
    payment_id: Uuid,
    audit_reason: &str,
    application_void_reason: &str,
    reversal_date: Option<NaiveDate>,
) -> Result<VoidedVendorPaymentOutcome, CommandError> {
    let before = vendor_payments::get_for_update(&mut cx.tx, payment_id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    if !before.status.can_void() {
        return Err(CommandError::conflict_with(
            "vendor_payment_already_void",
            "vendor payment is already void",
            Map::new(),
        ));
    }

    // A vendor payment already settled against a bank outflow cannot be voided
    // on its own: reversing its entry would leave the bank row's clearing debit
    // with nothing to offset. Unlink the bank row first (that releases the
    // settlement), then void.
    if visibooks_store::clearing::find_by_vendor_payment(&mut cx.tx, before.id)
        .await?
        .is_some()
    {
        return Err(CommandError::refused(
            "vendor_payment_settled",
            "vendor payment is settled against a bank transaction; unlink that bank transaction first",
        ));
    }

    let active_apps = vendor_payments::list_active_applications_for_payment(&mut cx.tx, before.id).await?;
    let mut bill_ids: Vec<Uuid> = active_apps.iter().map(|a| a.bill_id).collect();
    bill_ids.sort();
    bill_ids.dedup();
    let locked_bills = bills::get_many_for_update(&mut cx.tx, &bill_ids).await?;
    let bills_by_id: BTreeMap<Uuid, Bill> = locked_bills.into_iter().map(|b| (b.id, b)).collect();

    // Reverse any posted clearing journal entry using the canonical reversal
    // path and the single period rule.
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
                if orig_period.status.accepts_edits() && reversal_date.is_none() {
                    let (_updated_orig, rev) = journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
                    reversal_entry_id = Some(rev.id);
                    reversal_date_used = Some(rev.entry_date);
                } else {
                    let rev_date = reversal_date.unwrap_or_else(|| cx.now.date_naive());
                    if let Some(start) = journal::ledger_start_date(&mut cx.tx).await?
                        && rev_date < start
                    {
                        return Err(CommandError::refused(
                            "period_closed",
                            format!("reversal date {rev_date} precedes the ledger start date {start}"),
                        ));
                    }
                    let rev_period = period_cmd::find_or_create_open_period_for_date(cx, rev_date)
                        .await
                        .map_err(map_period_closed)?;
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
            .or(reversal_date)
            .unwrap_or_else(|| cx.now.date_naive());
        let voided_on = raw_void_date.max(app.applied_on);
        if reversal_date_used.is_none() {
            period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;
        }
        if vendor_payments::void_application(
            &mut cx.tx,
            app.id,
            voided_by_kind,
            voided_by_id,
            application_void_reason,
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

    let next_gl_status = if reversal_entry_id.is_some() {
        Some(GlStatus::Reversed)
    } else {
        None
    };

    let voided = vendor_payments::mark_void(&mut cx.tx, before.id, reversal_entry_id, next_gl_status, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| {
            CommandError::conflict_with(
                "vendor_payment_already_void",
                "vendor payment is already void",
                Map::new(),
            )
        })?;

    // Recompute affected bills from their remaining active applications.
    let mut bills_out = Vec::with_capacity(bills_by_id.len());
    for bill in bills_by_id.values() {
        let (updated_bill, state) = recompute_and_save_bill_balances(cx, bill).await?;
        bills_out.push(
            serde_json::to_value(serialize_affected_bill(&updated_bill, state))
                .map_err(|e| CommandError::Internal(e.into()))?,
        );
    }

    cx.emit(
        "vendor_payment_voided",
        Some(voided.id),
        json!({
            "payment_id": voided.id,
            "vendor_payment_id": voided.id,
            "contact_id": voided.contact_id,
            "paid_on": voided.paid_at.date_naive().to_string(),
            "paid_at": voided.paid_at.to_rfc3339(),
            "reason": audit_reason,
            "voided_application_count": voided_count,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
        }),
    )
    .await?;

    // Outbound `books.vendor_payment.voided` webhooks are dispatched
    // post-commit from the committed `vendor_payment_voided` event row.

    Ok(VoidedVendorPaymentOutcome {
        payment: voided,
        voided_count,
        reversal_entry_id,
        bills_out,
    })
}

async fn void(cx: &mut Cx<'_>, input: VoidInput) -> Result<Value, CommandError> {
    let audit_reason = vendor_payment::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| "voided".to_owned());

    let outcome = void_vendor_payment_in_tx(
        cx,
        input.id,
        &audit_reason,
        END_REASON_VENDOR_PAYMENT_VOIDED,
        input.reversal_date,
    )
    .await?;

    let detail = load_payment_detail(cx, outcome.payment.id).await?;
    Ok(json!({
        "vendor_payment": detail,
        "voided_application_count": outcome.voided_count,
        "reversal_entry_id": outcome.reversal_entry_id,
        "bills": outcome.bills_out,
    }))
}

async fn post_gl(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let payment_row = vendor_payments::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("vendor_payment"))?;

    match payment_row.status {
        VendorPaymentStatus::Void => {
            return Err(CommandError::conflict_with(
                "vendor_payment_void",
                "void vendor payments cannot post to the ledger",
                Map::new(),
            ));
        }
        VendorPaymentStatus::Pending => {
            return Err(CommandError::refused(
                "vendor_payment_pending",
                "pending vendor payments must be confirmed and applied before posting to the ledger",
            ));
        }
        VendorPaymentStatus::Confirmed => {}
    }

    if payment_row.journal_entry_id.is_some() {
        return Err(CommandError::refused(
            "vendor_payment_gl_already_posted",
            "vendor payment has already posted its clearing journal entry",
        ));
    }

    let applied = vendor_payments::active_applied_sum_for_payment(&mut cx.tx, payment_row.id).await?;
    if applied <= Cents::ZERO {
        return Err(CommandError::refused(
            "vendor_payment_not_applied",
            "vendor payment has no active bill applications to post",
        ));
    }

    let vendor_name = contacts::get_by_id(&mut cx.tx, payment_row.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();

    let (final_payment, journal_entry_id, gl_error) =
        post_clearing_gl_in_savepoint(cx, &payment_row, &vendor_name, applied).await?;

    let detail = load_payment_detail(cx, final_payment.id).await?;
    Ok(json!({
        "vendor_payment": detail,
        "posted": journal_entry_id.is_some(),
        "journal_entry_id": journal_entry_id,
        "gl_status": final_payment.gl_status,
        "gl_error": gl_error,
    }))
}
