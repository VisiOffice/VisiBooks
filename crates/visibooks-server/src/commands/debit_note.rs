use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::debit_note::{
    self, DebitApplicationError, DebitNoteCalculationError, DebitNoteItemShelf, DebitNoteLineCalcInput,
    DebitNotePostingAccounts, DebitNotePostingError, DebitNotePostingInput, DebitNotePostingLine, DebitNoteStatus,
    DebitNoteValidationError, END_REASON_UNAPPLIED, MAX_DESCRIPTION_CHARS, MAX_NOTES_CHARS, MAX_REASON_CHARS,
};
use visibooks_domain::inventory::{MovementSourceType, ShelfState};
use visibooks_domain::invoice::{self as domain_invoice, Quantity};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::settings::AccountingBasis;
use visibooks_domain::tax_rate::{self, TaxAccountDestination, TaxRateAccounts, TaxSide};
use visibooks_domain::vendor_payment::{BillPaymentStatus, RecomputedBillPaymentState};
use visibooks_store::bills::{self, Bill};
use visibooks_store::debit_notes::{
    self, DebitNote, DebitNoteApplication, DebitNoteFilter, DebitNoteLine, DebitNoteLinePostUpdate,
    NewDebitNoteApplication, NewDebitNoteLine, NewDraftDebitNote, PostDebitNoteUpdate, UpdateDraftDebitNote,
    WriteError,
};
use visibooks_store::events::ActorKind;
use visibooks_store::inventory::{self, InventoryItem, NewInventoryMovement};
use visibooks_store::{accounts, contacts, journal, periods, settings, tax_rates};

use super::inventory_item as inventory_cmd;
use super::journal as journal_cmd;
use super::period as period_cmd;
use super::vendor_payment as vendor_payment_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "debit_note.list" => list(cx, parse(input)?).await,
        "debit_note.get" => get(cx, parse(input)?).await,
        "debit_note.create" => create(cx, parse(input)?).await,
        "debit_note.update" => update(cx, parse(input)?).await,
        "debit_note.delete" => delete(cx, parse(input)?).await,
        "debit_note.post" => post(cx, parse(input)?).await,
        "debit_note.apply" => apply(cx, parse(input)?).await,
        "debit_note.unapply" => unapply(cx, parse(input)?).await,
        "debit_note.void" => void(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: DebitNoteValidationError) -> CommandError {
    match e {
        DebitNoteValidationError::MissingAccountOrItem => CommandError::refused(e.code(), e.to_string()),
        other => CommandError::Invalid(other.to_string()),
    }
}

fn calc_err(e: DebitNoteCalculationError) -> CommandError {
    match e {
        DebitNoteCalculationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
        DebitNoteCalculationError::AppliedExceedsTotal { .. } => {
            CommandError::refused("exceeds_debit_note", e.to_string())
        }
        other => CommandError::Invalid(other.to_string()),
    }
}

fn posting_err(e: DebitNotePostingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn app_err(e: DebitApplicationError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateDebitNoteNumber => CommandError::refused(
            "duplicate_debit_note_number",
            "a debit note with this debit_note_number already exists in this company",
        ),
        WriteError::DuplicateActiveApplication => CommandError::refused(
            "application_already_exists",
            "debit note already has an active application to this bill",
        ),
        WriteError::ExceedsDebitNoteTotal => CommandError::refused(
            "exceeds_debit_note",
            "active debit applications exceed debit note total",
        ),
        WriteError::ExceedsBillTotal => CommandError::refused(
            "exceeds_bill_balance",
            "active payment and debit applications exceed bill total",
        ),
        WriteError::ImmutableDebitNote => CommandError::conflict_with(
            "debit_note_not_draft",
            "only draft debit notes can be modified",
            Map::new(),
        ),
        WriteError::ImmutableApplication => {
            CommandError::conflict_with("application_immutable", e.to_string(), Map::new())
        }
        WriteError::Db(err) => CommandError::Internal(err),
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
struct SerializedDebitNote {
    id: Uuid,
    debit_note_number: Option<String>,
    status: DebitNoteStatus,
    contact_id: Uuid,
    contact_name: String,
    issue_date: NaiveDate,
    currency: String,
    reason: Option<String>,
    notes: Option<String>,
    subtotal_cents: Cents,
    tax_cents: Cents,
    total_cents: Cents,
    amount_applied_cents: Cents,
    balance_remaining_cents: Cents,
    journal_entry_id: Option<Uuid>,
    posted_at: Option<DateTime<Utc>>,
    voided_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedDebitNoteLine {
    id: Uuid,
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_rate_label: Option<String>,
    tax_amount_cents: Cents,
}

#[derive(Serialize)]
struct SerializedDebitNoteApplication {
    id: Uuid,
    debit_note_id: Uuid,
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
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedDebitNoteDetail {
    #[serde(flatten)]
    debit_note: SerializedDebitNote,
    lines: Vec<SerializedDebitNoteLine>,
    applications: Vec<SerializedDebitNoteApplication>,
    application_history: Vec<SerializedDebitNoteApplication>,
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

fn serialize_debit_note(dn: DebitNote, contact_name: String) -> SerializedDebitNote {
    SerializedDebitNote {
        id: dn.id,
        debit_note_number: dn.debit_note_number,
        status: dn.status,
        contact_id: dn.contact_id,
        contact_name,
        issue_date: dn.issue_date,
        currency: dn.currency,
        reason: dn.reason,
        notes: dn.notes,
        subtotal_cents: dn.subtotal_cents,
        tax_cents: dn.tax_cents,
        total_cents: dn.total_cents,
        amount_applied_cents: dn.amount_applied_cents,
        balance_remaining_cents: dn.balance_remaining_cents,
        journal_entry_id: dn.journal_entry_id,
        posted_at: dn.posted_at,
        voided_at: dn.voided_at,
        created_at: dn.created_at,
        updated_at: dn.updated_at,
    }
}

fn serialize_line(line: DebitNoteLine, rate_lookup: &HashMap<Uuid, i32>) -> SerializedDebitNoteLine {
    let label_rate = line
        .tax_rate_millipercent_snapshot
        .or_else(|| line.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()));
    SerializedDebitNoteLine {
        id: line.id,
        position: line.position,
        account_id: line.account_id,
        item_id: line.item_id,
        description: line.description,
        quantity: line.quantity,
        unit_price_cents: line.unit_price_cents,
        amount_cents: line.amount_cents,
        tax_rate_id: line.tax_rate_id,
        tax_rate_millipercent_snapshot: line.tax_rate_millipercent_snapshot,
        tax_rate_label: domain_invoice::format_tax_rate_label(label_rate),
        tax_amount_cents: line.tax_amount_cents,
    }
}

fn serialize_application(
    app: DebitNoteApplication,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
) -> SerializedDebitNoteApplication {
    SerializedDebitNoteApplication {
        id: app.id,
        debit_note_id: app.debit_note_id,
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
        created_at: app.created_at,
        updated_at: app.updated_at,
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

async fn load_tax_rates_for_lines(
    cx: &mut Cx<'_>,
    lines: &[DebitNoteLine],
) -> Result<HashMap<Uuid, i32>, CommandError> {
    let mut rates = HashMap::new();
    for line in lines {
        if let Some(tid) = line.tax_rate_id
            && !rates.contains_key(&tid)
            && let Some(rate) = tax_rates::get_by_id(&mut cx.tx, tid).await?
        {
            rates.insert(tid, rate.rate_millipercent);
        }
    }
    Ok(rates)
}

async fn load_debit_note_detail(
    cx: &mut Cx<'_>,
    debit_note_id: Uuid,
) -> Result<SerializedDebitNoteDetail, CommandError> {
    let found = debit_notes::get_by_id(&mut cx.tx, debit_note_id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;
    let lines = debit_notes::list_lines(&mut cx.tx, found.debit_note.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let all_apps = debit_notes::list_applications_for_debit_note(&mut cx.tx, found.debit_note.id).await?;

    let mut active = Vec::new();
    let mut history = Vec::new();
    for item in all_apps {
        let ser = serialize_application(item.application, item.bill_number, item.vendor_invoice_number);
        match ser.status {
            ApplicationStatus::Active => active.push(ser),
            ApplicationStatus::Voided => history.push(ser),
        }
    }

    Ok(SerializedDebitNoteDetail {
        debit_note: serialize_debit_note(found.debit_note, found.contact_name),
        lines: lines.into_iter().map(|l| serialize_line(l, &rate_lookup)).collect(),
        applications: active,
        application_history: history,
    })
}

async fn ensure_contact(cx: &mut Cx<'_>, contact_id: Uuid, allow_archived: bool) -> Result<String, CommandError> {
    let Some(contact) = contacts::get_by_id(&mut cx.tx, contact_id).await? else {
        return Err(CommandError::refused("contact_not_found", "vendor contact not found"));
    };
    if !allow_archived && contact.archived_at.is_some() {
        return Err(CommandError::refused(
            "contact_archived",
            format!("contact '{}' is archived", contact.name),
        ));
    }
    Ok(contact.name)
}

async fn ensure_purchase_tax_rate(
    cx: &mut Cx<'_>,
    tax_rate_id: Uuid,
    allow_archived: bool,
    cache: &mut HashMap<Uuid, i32>,
) -> Result<i32, CommandError> {
    if let Some(&rate) = cache.get(&tax_rate_id) {
        return Ok(rate);
    }
    let Some(rate) = tax_rates::get_by_id(&mut cx.tx, tax_rate_id).await? else {
        return Err(CommandError::refused("tax_rate_not_found", "tax rate not found"));
    };
    if !rate.kind.charged_on_purchases() {
        return Err(CommandError::refused(
            "tax_rate_not_for_purchases",
            format!(
                "tax rate '{}' is a sales rate and cannot be charged on a debit note",
                rate.name
            ),
        ));
    }
    if !allow_archived && rate.archived_at.is_some() {
        return Err(CommandError::refused(
            "tax_rate_archived",
            format!("tax rate '{}' is archived", rate.name),
        ));
    }
    cache.insert(tax_rate_id, rate.rate_millipercent);
    Ok(rate.rate_millipercent)
}

async fn resolve_tax_expense_account_id(cx: &mut Cx<'_>) -> Result<Option<Uuid>, CommandError> {
    let expense_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Expense)).await?;
    Ok(expense_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::Tax))
        .map(|a| a.id))
}

// ── List & Get ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<DebitNoteStatus>,
    contact_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    #[serde(default)]
    unapplied_only: bool,
    query: Option<String>,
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

    let rows = debit_notes::list(
        &mut cx.tx,
        DebitNoteFilter {
            status: input.status,
            contact_id: input.contact_id,
            from: input.from,
            to: input.to,
            unapplied_only: input.unapplied_only,
            query: input.query.as_deref(),
            limit,
        },
    )
    .await?;

    let mut total_cents = Cents::ZERO;
    let mut amount_applied_cents = Cents::ZERO;
    let mut balance_remaining_cents = Cents::ZERO;
    let mut serialized = Vec::with_capacity(rows.len());

    for row in rows {
        total_cents = total_cents
            .checked_add(row.debit_note.total_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "debit note totals overflowed"))?;
        amount_applied_cents = amount_applied_cents
            .checked_add(row.debit_note.amount_applied_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "debit note applied totals overflowed"))?;
        balance_remaining_cents = balance_remaining_cents
            .checked_add(row.debit_note.balance_remaining_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "debit note remaining totals overflowed"))?;
        serialized.push(serialize_debit_note(row.debit_note, row.contact_name));
    }

    Ok(json!({
        "count": serialized.len(),
        "totals": {
            "total_cents": total_cents,
            "amount_applied_cents": amount_applied_cents,
            "balance_remaining_cents": balance_remaining_cents,
        },
        "debit_notes": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let detail = load_debit_note_detail(cx, input.id).await?;
    Ok(json!({ "debit_note": detail }))
}

// ── Draft Create / Update / Delete ────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    quantity: Option<String>,
    unit_price_cents: Cents,
    tax_rate_id: Option<Uuid>,
    #[serde(default)]
    tax_amount_cents: Cents,
    position: Option<i32>,
}

struct PreparedLine {
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
}

#[derive(Default)]
struct ExistingRefs {
    accounts: HashSet<Uuid>,
    items: HashSet<Uuid>,
    tax_rates: HashSet<Uuid>,
}

impl ExistingRefs {
    fn from_lines(lines: &[DebitNoteLine]) -> Self {
        let mut refs = Self::default();
        for l in lines {
            if let Some(id) = l.account_id {
                refs.accounts.insert(id);
            }
            if let Some(id) = l.item_id {
                refs.items.insert(id);
            }
            if let Some(id) = l.tax_rate_id {
                refs.tax_rates.insert(id);
            }
        }
        refs
    }
}

async fn resolve_and_compute_lines(
    cx: &mut Cx<'_>,
    raw_lines: Vec<LineInput>,
    header_tax: Cents,
    existing_refs: &ExistingRefs,
    rate_cache: &mut HashMap<Uuid, i32>,
) -> Result<(Vec<PreparedLine>, debit_note::ComputedDebitNoteTotals), CommandError> {
    struct IntermediateLine {
        position: i32,
        account_id: Option<Uuid>,
        item_id: Option<Uuid>,
        description: Option<String>,
        quantity: Quantity,
        unit_price_cents: Cents,
        tax_rate_id: Option<Uuid>,
    }

    let mut intermediate = Vec::with_capacity(raw_lines.len());
    let mut calc_inputs = Vec::with_capacity(raw_lines.len());
    let mut validated_accounts: HashSet<Uuid> = HashSet::new();
    let mut validated_items: HashSet<Uuid> = HashSet::new();

    for (idx, line) in raw_lines.into_iter().enumerate() {
        let line_no = idx + 1;
        debit_note::validate_line_account_or_item(line.account_id, line.item_id).map_err(validation_err)?;

        let description =
            debit_note::normalize_optional_text(line.description.as_deref(), "description", MAX_DESCRIPTION_CHARS)
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;

        let quantity = match line.quantity {
            Some(ref raw) => raw
                .parse::<Quantity>()
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?,
            None => Quantity::ONE,
        };
        let unit_price_cents = debit_note::validate_unit_price(line.unit_price_cents)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let existing_tax_amount = debit_note::validate_non_negative_tax(line.tax_amount_cents)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let position = match line.position {
            Some(p) => {
                debit_note::validate_position(p).map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?
            }
            None => i32::try_from(idx).map_err(|_| CommandError::Invalid("too many debit note lines".into()))?,
        };

        if let Some(acct_id) = line.account_id
            && !validated_accounts.contains(&acct_id)
        {
            let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
                return Err(CommandError::refused(
                    "account_not_found",
                    format!("line {line_no}: account not found"),
                ));
            };
            if !acct.active && !existing_refs.accounts.contains(&acct_id) {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("line {line_no}: account '{}' is inactive", acct.name),
                ));
            }
            validated_accounts.insert(acct_id);
        }

        if let Some(item_id) = line.item_id
            && !validated_items.contains(&item_id)
        {
            let Some(item) = inventory::get_by_id(&mut cx.tx, item_id).await? else {
                return Err(CommandError::refused(
                    "inventory_item_not_found",
                    format!("line {line_no}: inventory item not found in this company"),
                ));
            };
            if !item.active && !existing_refs.items.contains(&item_id) {
                return Err(CommandError::refused(
                    "item_inactive",
                    format!("line {line_no}: inventory item '{}' is archived", item.name),
                ));
            }
            validated_items.insert(item_id);
        }

        let tax_rate_millipercent = match line.tax_rate_id {
            Some(tid) => {
                let allow_archived = existing_refs.tax_rates.contains(&tid);
                Some(ensure_purchase_tax_rate(cx, tid, allow_archived, rate_cache).await?)
            }
            None => None,
        };

        calc_inputs.push(DebitNoteLineCalcInput {
            quantity,
            unit_price: unit_price_cents,
            tax_rate_millipercent,
            existing_tax_amount,
        });

        intermediate.push(IntermediateLine {
            position,
            account_id: line.account_id,
            item_id: line.item_id,
            description,
            quantity,
            unit_price_cents,
            tax_rate_id: line.tax_rate_id,
        });
    }

    let totals = debit_note::calculate_debit_note_totals(&calc_inputs, header_tax, Cents::ZERO, DebitNoteStatus::Draft)
        .map_err(calc_err)?;

    let mut prepared = Vec::with_capacity(intermediate.len());
    for (item, comp) in intermediate.into_iter().zip(totals.lines.iter()) {
        prepared.push(PreparedLine {
            position: item.position,
            account_id: item.account_id,
            item_id: item.item_id,
            description: item.description,
            quantity: item.quantity,
            unit_price_cents: item.unit_price_cents,
            amount_cents: comp.amount,
            tax_rate_id: item.tax_rate_id,
            tax_rate_millipercent_snapshot: comp.tax_rate_millipercent_snapshot,
            tax_amount_cents: comp.tax_amount,
        });
    }

    Ok((prepared, totals))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    contact_id: Uuid,
    issue_date: NaiveDate,
    currency: Option<String>,
    #[serde(default)]
    tax_cents: Cents,
    reason: Option<String>,
    notes: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let currency = debit_note::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let header_tax = debit_note::validate_non_negative_tax(input.tax_cents).map_err(validation_err)?;
    let reason = debit_note::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?;
    let notes = debit_note::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
        .map_err(validation_err)?;

    let contact_name = ensure_contact(cx, input.contact_id, false).await?;

    let mut rate_cache = HashMap::new();
    let existing_refs = ExistingRefs::default();
    let (prepared_lines, totals) =
        resolve_and_compute_lines(cx, input.lines, header_tax, &existing_refs, &mut rate_cache).await?;

    let new_lines: Vec<NewDebitNoteLine<'_>> = prepared_lines
        .iter()
        .map(|l| NewDebitNoteLine {
            position: l.position,
            account_id: l.account_id,
            item_id: l.item_id,
            description: l.description.as_deref(),
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
            tax_rate_id: l.tax_rate_id,
            tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
            tax_amount_cents: l.tax_amount_cents,
        })
        .collect();

    let (created, stored_lines) = debit_notes::create_draft(
        &mut cx.tx,
        cx.company_id,
        NewDraftDebitNote {
            contact_id: input.contact_id,
            issue_date: input.issue_date,
            currency: &currency,
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_remaining_cents: totals.balance_remaining,
        },
        &new_lines,
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let detail = SerializedDebitNoteDetail {
        debit_note: serialize_debit_note(created.clone(), contact_name),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
        applications: Vec::new(),
        application_history: Vec::new(),
    };

    cx.emit(
        "debit_note.created",
        Some(created.id),
        json!({
            "debit_note_id": created.id,
            "contact_id": created.contact_id,
            "total_cents": created.total_cents,
            "line_count": detail.lines.len(),
        }),
    )
    .await?;

    Ok(json!({ "debit_note": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    issue_date: Option<NaiveDate>,
    currency: Option<String>,
    tax_cents: Option<Cents>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    reason: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    lines: Option<Vec<LineInput>>,
}

#[derive(PartialEq, Eq)]
struct LineComparable {
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_amount_cents: Cents,
}

fn comparable_from_stored(l: &DebitNoteLine) -> LineComparable {
    LineComparable {
        position: l.position,
        account_id: l.account_id,
        item_id: l.item_id,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_amount_cents: l.tax_amount_cents,
    }
}

fn comparable_from_prepared(l: &PreparedLine) -> LineComparable {
    LineComparable {
        position: l.position,
        account_id: l.account_id,
        item_id: l.item_id,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_amount_cents: l.tax_amount_cents,
    }
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = debit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "debit_note_not_draft",
            format!(
                "only draft debit notes can be modified (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    let existing_lines = debit_notes::list_lines(&mut cx.tx, before.id).await?;
    let existing_refs = ExistingRefs::from_lines(&existing_lines);

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let contact_name = ensure_contact(cx, contact_id, contact_id == before.contact_id).await?;

    let issue_date = input.issue_date.unwrap_or(before.issue_date);
    let currency = match input.currency {
        Some(ref raw) => debit_note::normalize_currency(Some(raw)).map_err(validation_err)?,
        None => before.currency.clone(),
    };
    let header_tax = match input.tax_cents {
        Some(t) => debit_note::validate_non_negative_tax(t).map_err(validation_err)?,
        None => before.tax_cents,
    };
    let reason = match input.reason {
        Some(raw) => {
            debit_note::normalize_optional_text(raw.as_deref(), "reason", MAX_REASON_CHARS).map_err(validation_err)?
        }
        None => before.reason.clone(),
    };
    let notes = match input.notes {
        Some(raw) => {
            debit_note::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?
        }
        None => before.notes.clone(),
    };

    let mut rate_cache = HashMap::new();
    let (prepared_lines, totals, lines_changed) = match input.lines {
        Some(raw_lines) => {
            let (mut prepared, totals) =
                resolve_and_compute_lines(cx, raw_lines, header_tax, &existing_refs, &mut rate_cache).await?;
            prepared.sort_by_key(|l| l.position);

            let before_comp: Vec<LineComparable> = existing_lines.iter().map(comparable_from_stored).collect();
            let after_comp: Vec<LineComparable> = prepared.iter().map(comparable_from_prepared).collect();
            let changed = before_comp != after_comp;
            (Some(prepared), totals, changed)
        }
        None => {
            let mut calc_inputs = Vec::with_capacity(existing_lines.len());
            for line in &existing_lines {
                let rate = match line.tax_rate_id {
                    Some(tid) => Some(ensure_purchase_tax_rate(cx, tid, true, &mut rate_cache).await?),
                    None => None,
                };
                calc_inputs.push(DebitNoteLineCalcInput {
                    quantity: line.quantity,
                    unit_price: line.unit_price_cents,
                    tax_rate_millipercent: rate,
                    existing_tax_amount: line.tax_amount_cents,
                });
            }
            let totals =
                debit_note::calculate_debit_note_totals(&calc_inputs, header_tax, Cents::ZERO, DebitNoteStatus::Draft)
                    .map_err(calc_err)?;

            let drifted = existing_lines
                .iter()
                .zip(totals.lines.iter())
                .any(|(l, c)| l.amount_cents != c.amount || l.tax_amount_cents != c.tax_amount);

            if drifted {
                let refreshed: Vec<PreparedLine> = existing_lines
                    .iter()
                    .zip(totals.lines.iter())
                    .map(|(l, c)| PreparedLine {
                        position: l.position,
                        account_id: l.account_id,
                        item_id: l.item_id,
                        description: l.description.clone(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: c.amount,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: c.tax_rate_millipercent_snapshot,
                        tax_amount_cents: c.tax_amount,
                    })
                    .collect();
                (Some(refreshed), totals, true)
            } else {
                (None, totals, false)
            }
        }
    };

    let mut changes = Map::new();
    record_change(&mut changes, "contact_id", &before.contact_id, &contact_id);
    record_change(&mut changes, "issue_date", &before.issue_date, &issue_date);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(&mut changes, "reason", &before.reason, &reason);
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(&mut changes, "subtotal_cents", &before.subtotal_cents, &totals.subtotal);
    record_change(&mut changes, "tax_cents", &before.tax_cents, &totals.tax);
    record_change(&mut changes, "total_cents", &before.total_cents, &totals.total);
    record_change(
        &mut changes,
        "balance_remaining_cents",
        &before.balance_remaining_cents,
        &totals.balance_remaining,
    );
    if lines_changed {
        let new_count = prepared_lines.as_ref().map_or(existing_lines.len(), Vec::len);
        changes.insert(
            "lines".to_owned(),
            json!({ "from_count": existing_lines.len(), "to_count": new_count }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("debit_note.update"));
    }

    let replacement_refs: Option<Vec<NewDebitNoteLine<'_>>> = prepared_lines.as_ref().map(|pl| {
        pl.iter()
            .map(|l| NewDebitNoteLine {
                position: l.position,
                account_id: l.account_id,
                item_id: l.item_id,
                description: l.description.as_deref(),
                quantity: l.quantity,
                unit_price_cents: l.unit_price_cents,
                amount_cents: l.amount_cents,
                tax_rate_id: l.tax_rate_id,
                tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                tax_amount_cents: l.tax_amount_cents,
            })
            .collect()
    });

    let (updated, stored_lines) = debit_notes::update_draft(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateDraftDebitNote {
            contact_id,
            issue_date,
            currency: &currency,
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_remaining_cents: totals.balance_remaining,
        },
        replacement_refs.as_deref(),
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("debit_note_not_draft", "debit note is no longer a draft", Map::new())
    })?;

    let detail = SerializedDebitNoteDetail {
        debit_note: serialize_debit_note(updated.clone(), contact_name),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
        applications: Vec::new(),
        application_history: Vec::new(),
    };

    cx.emit(
        "debit_note.updated",
        Some(updated.id),
        json!({ "debit_note_id": updated.id, "changes": changes }),
    )
    .await?;

    Ok(json!({ "debit_note": detail }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = debit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "debit_note_not_draft",
            format!(
                "only draft debit notes can be deleted (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    if !debit_notes::delete_draft(&mut cx.tx, before.id)
        .await
        .map_err(write_err)?
    {
        return Err(CommandError::conflict_with(
            "debit_note_not_draft",
            "debit note is no longer a draft",
            Map::new(),
        ));
    }

    cx.emit(
        "debit_note.deleted",
        Some(before.id),
        json!({
            "debit_note_id": before.id,
            "contact_id": before.contact_id,
            "total_cents": before.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "debit_note_id": before.id,
    }))
}

// ── Posting ───────────────────────────────────────────────────────────────────

async fn post(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = debit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "debit_note_not_draft",
            format!("debit note is not a draft (current status: {})", before.status),
            Map::new(),
        ));
    }

    let existing_lines = debit_notes::list_lines(&mut cx.tx, before.id).await?;
    if existing_lines.is_empty() {
        return Err(posting_err(DebitNotePostingError::EmptyDebitNote));
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting debit notes",
        ));
    };

    if before.issue_date < ledger_start_date {
        return Err(posting_err(DebitNotePostingError::BeforeLedgerStart {
            issue_date: before.issue_date,
            ledger_start_date,
        }));
    }

    let has_item_lines = existing_lines.iter().any(|l| l.item_id.is_some());
    if has_item_lines && company_settings.default_basis == AccountingBasis::Cash {
        return Err(posting_err(DebitNotePostingError::InventoryRequiresAccrual));
    }

    let contact = contacts::get_by_id(&mut cx.tx, before.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "vendor contact not found"))?;

    // Lock returned items in ascending UUID order BEFORE reading the shelf or
    // checking chronology so two concurrent returns cannot read the same shelf.
    let item_ids: Vec<Uuid> = existing_lines.iter().filter_map(|l| l.item_id).collect();
    let locked_items = inventory::lock_items(&mut cx.tx, &item_ids).await?;
    let items_by_id: HashMap<Uuid, InventoryItem> = locked_items.into_iter().map(|i| (i.id, i)).collect();

    // Refuse backdating a return behind stock that has already left the shelf.
    let mut item_shelves: HashMap<Uuid, DebitNoteItemShelf> = HashMap::new();
    for line in &existing_lines {
        let Some(item_id) = line.item_id else {
            continue;
        };
        if item_shelves.contains_key(&item_id) {
            continue;
        }
        let Some(item) = items_by_id.get(&item_id) else {
            return Err(CommandError::refused(
                "inventory_item_not_found",
                "inventory item not found in this company",
            ));
        };
        if let Some(latest_outbound_on) =
            inventory::latest_outbound_after(&mut cx.tx, item.id, before.issue_date).await?
        {
            return Err(CommandError::refused(
                "backdated_outbound",
                format!(
                    "{} has already left the shelf after {} (latest outbound movement on {}); date the return later, or what went out would need recosting",
                    item.name, before.issue_date, latest_outbound_on
                ),
            ));
        }

        let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, Some(before.issue_date)).await?;
        let stock_account = inventory_cmd::resolve_stock_account(cx, item).await?;
        let cogs_account = inventory_cmd::resolve_cogs_account(cx, item).await?;
        item_shelves.insert(
            item_id,
            DebitNoteItemShelf {
                item_id,
                item_name: item.name.clone(),
                stock_account_id: stock_account.id,
                cogs_account_id: cogs_account.id,
                shelf: ShelfState {
                    quantity: on_hand.quantity,
                    value: on_hand.value_cents,
                },
            },
        );
    }

    // Resolve purchase-side tax rates and validate reclaimable accounts.
    struct ResolvedTax {
        rate_millipercent: i32,
        destination: TaxAccountDestination,
    }
    let mut tax_cache: HashMap<Uuid, ResolvedTax> = HashMap::new();
    for line in &existing_lines {
        if let Some(tid) = line.tax_rate_id
            && !tax_cache.contains_key(&tid)
        {
            let Some(tr) = tax_rates::get_by_id(&mut cx.tx, tid).await? else {
                return Err(CommandError::refused("tax_rate_not_found", "tax rate not found"));
            };
            let destination = tax_rate::tax_account_for(
                TaxRateAccounts {
                    kind: tr.kind,
                    recoverable: tr.recoverable,
                    collected_account_id: tr.collected_account_id,
                    reclaimable_account_id: tr.reclaimable_account_id,
                },
                TaxSide::Purchase,
            )
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

            if let TaxAccountDestination::Account(reclaim_acct_id) = destination {
                let Some(acct) = accounts::get_by_id(&mut cx.tx, reclaim_acct_id).await? else {
                    return Err(CommandError::refused(
                        "account_not_found",
                        "reclaimable tax account not found in this company",
                    ));
                };
                if !acct.active {
                    return Err(CommandError::refused(
                        "account_inactive",
                        format!("reclaimable tax account '{}' is inactive", acct.name),
                    ));
                }
            }

            tax_cache.insert(
                tid,
                ResolvedTax {
                    rate_millipercent: tr.rate_millipercent,
                    destination,
                },
            );
        }
    }

    // Recalculate totals and snapshot per-line rates.
    let calc_inputs: Vec<DebitNoteLineCalcInput> = existing_lines
        .iter()
        .map(|line| DebitNoteLineCalcInput {
            quantity: line.quantity,
            unit_price: line.unit_price_cents,
            tax_rate_millipercent: line
                .tax_rate_id
                .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent)),
            existing_tax_amount: line.tax_amount_cents,
        })
        .collect();
    let computed = debit_note::calculate_debit_note_totals(
        &calc_inputs,
        before.tax_cents,
        before.amount_applied_cents,
        DebitNoteStatus::Posted,
    )
    .map_err(calc_err)?;

    // Validate non-item line accounts and prepare posting inputs.
    let mut posting_lines = Vec::with_capacity(existing_lines.len());
    let mut line_updates = Vec::with_capacity(existing_lines.len());
    let mut validated_accounts: HashSet<Uuid> = HashSet::new();

    for (line, comp) in existing_lines.iter().zip(computed.lines.iter()) {
        if line.item_id.is_none()
            && let Some(acct_id) = line.account_id
            && !validated_accounts.contains(&acct_id)
        {
            let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
                return Err(CommandError::refused("account_not_found", "line account not found"));
            };
            if !acct.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("line account '{}' is inactive", acct.name),
                ));
            }
            validated_accounts.insert(acct_id);
        }

        let rated_tax_destination = line
            .tax_rate_id
            .and_then(|tid| tax_cache.get(&tid).map(|t| t.destination));

        posting_lines.push(DebitNotePostingLine {
            debit_note_line_id: line.id,
            description: line.description.clone(),
            quantity: line.quantity,
            amount_cents: comp.amount,
            tax_amount_cents: comp.tax_amount,
            rated_tax_destination,
            account_id: line.account_id,
            item_id: line.item_id,
        });

        line_updates.push(DebitNoteLinePostUpdate {
            id: line.id,
            amount_cents: comp.amount,
            tax_rate_millipercent_snapshot: comp.tax_rate_millipercent_snapshot,
            tax_amount_cents: comp.tax_amount,
        });
    }

    // Validate configured AP account (never auto-created).
    let ap_account_id = match company_settings.ap_account_id {
        Some(id) => {
            let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
                return Err(CommandError::refused(
                    "ap_account_not_configured",
                    "configured accounts payable account was not found",
                ));
            };
            if !acct.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("accounts payable account '{}' is inactive", acct.name),
                ));
            }
            if acct.account_type != AccountType::Liability || acct.sub_type != Some(AccountSubType::AccountsPayable) {
                return Err(CommandError::refused(
                    "invalid_ap_account",
                    "accounts payable account must be a liability account with sub_type accounts_payable",
                ));
            }
            Some(acct.id)
        }
        None => None,
    };

    let tax_expense_account_id = resolve_tax_expense_account_id(cx).await?;

    // Assign gapless DN- number from the shared per-company `bill_sequences` row.
    let debit_note_number = match before.debit_note_number {
        Some(existing) => existing,
        None => debit_notes::next_debit_note_number(&mut cx.tx, cx.company_id, cx.now)
            .await
            .map_err(write_err)?,
    };

    let built = debit_note::build_posting_entry(&DebitNotePostingInput {
        debit_note_number: &debit_note_number,
        vendor_name: &contact.name,
        contact_id: before.contact_id,
        issue_date: before.issue_date,
        ledger_start_date,
        accounting_basis: company_settings.default_basis,
        tax_cents: computed.tax,
        total_cents: computed.total,
        lines: &posting_lines,
        items: &item_shelves,
        accounts: DebitNotePostingAccounts {
            ap_account_id,
            tax_expense_account_id,
        },
    })
    .map_err(posting_err)?;

    // Single period rule: find open period or create calendar-month open period;
    // closed covering periods refuse with `period_closed`.
    let period = period_cmd::find_or_create_open_period_for_date(cx, built.entry_date)
        .await
        .map_err(map_period_closed)?;

    let je_lines: Vec<journal_cmd::LineInput> = built
        .journal_lines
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

    let (posted_je, totals) = journal_cmd::create_and_post_entry_in_tx(
        cx,
        journal_cmd::PostEntryParams {
            period,
            entry_date: built.entry_date,
            memo: Some(built.memo.clone()),
            entry_type: EntryType::Standard,
            source: entry_source,
            contact_id: Some(built.contact_id),
            lines: je_lines,
        },
    )
    .await?;

    // Write outbound inventory movements for stock returned from the shelf
    // (returns of goods already on a job have no movement).
    let mut recorded_movements = Vec::with_capacity(built.inventory_returns.len());
    for ret in &built.inventory_returns {
        let mv = inventory::insert_movement(
            &mut cx.tx,
            cx.company_id,
            NewInventoryMovement {
                item_id: ret.item_id,
                occurred_on: posted_je.entry_date,
                quantity: ret.quantity,
                value_cents: ret.value_cents,
                unit_cost_snapshot: ret.unit_cost_snapshot,
                source_type: MovementSourceType::DebitNoteLine,
                source_id: Some(ret.debit_note_line_id),
                journal_entry_id: Some(posted_je.id),
                segment_id: None,
                provisional: false,
                reversal_of_id: None,
            },
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to record inventory movement: {e:?}")))?;
        recorded_movements.push(serde_json::to_value(&mv).map_err(|e| CommandError::Internal(e.into()))?);
    }

    // Persist recalculated line amounts & rate snapshots while note is still draft.
    debit_notes::update_lines_for_posting(&mut cx.tx, &line_updates, cx.now)
        .await
        .map_err(write_err)?;

    let posted = debit_notes::mark_posted(
        &mut cx.tx,
        before.id,
        PostDebitNoteUpdate {
            debit_note_number: &debit_note_number,
            subtotal_cents: computed.subtotal,
            tax_cents: computed.tax,
            total_cents: computed.total,
            balance_remaining_cents: computed.balance_remaining,
            journal_entry_id: posted_je.id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("debit_note_not_draft", "debit note is no longer a draft", Map::new())
    })?;

    let je_summary = json!({
        "id": posted_je.id,
        "period_id": posted_je.period_id,
        "entry_date": posted_je.entry_date,
        "memo": posted_je.memo,
        "status": posted_je.status,
        "entry_type": posted_je.entry_type,
        "source": posted_je.source,
        "contact_id": posted_je.contact_id,
        "total_debits": totals.debits,
        "total_credits": totals.credits,
        "lines": built.journal_lines.iter().enumerate().map(|(idx, l)| json!({
            "position": idx + 1,
            "account_id": l.account_id,
            "side": l.side,
            "amount": l.amount,
            "memo": l.memo,
        })).collect::<Vec<_>>(),
    });

    cx.emit(
        "debit_note_posted",
        Some(posted.id),
        json!({
            "debit_note_id": posted.id,
            "debit_note_number": posted.debit_note_number,
            "contact_id": posted.contact_id,
            "journal_entry_id": posted_je.id,
            "entry_date": posted_je.entry_date,
            "total_cents": posted.total_cents,
            "balance_remaining_cents": posted.balance_remaining_cents,
        }),
    )
    .await?;

    let detail = load_debit_note_detail(cx, posted.id).await?;
    Ok(json!({
        "debit_note": detail,
        "journal_entry": je_summary,
        "inventory_movements": recorded_movements,
        "would_debit_ap_minor": posted.total_cents,
    }))
}

// ── Apply & Unapply ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyItemInput {
    bill_id: Uuid,
    amount_cents: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInput {
    id: Uuid,
    applications: Vec<ApplyItemInput>,
    applied_on: Option<NaiveDate>,
}

async fn apply(cx: &mut Cx<'_>, input: ApplyInput) -> Result<Value, CommandError> {
    if input.applications.is_empty() {
        return Err(app_err(DebitApplicationError::NoApplications));
    }

    let mut unique_bill_ids = Vec::with_capacity(input.applications.len());
    let mut seen_req = HashSet::with_capacity(input.applications.len());
    for item in &input.applications {
        if !seen_req.insert(item.bill_id) {
            return Err(app_err(DebitApplicationError::DuplicateBill { bill_id: item.bill_id }));
        }
        if item.amount_cents <= Cents::ZERO {
            return Err(app_err(DebitApplicationError::Bill(
                visibooks_domain::vendor_payment::BillApplicationError::NonPositiveAmount,
            )));
        }
        unique_bill_ids.push(item.bill_id);
    }
    unique_bill_ids.sort();

    // Canonical lock order: lock debit note FIRST, then bills in ascending UUID order.
    let dn = debit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;

    if !dn.status.is_posted() {
        return Err(app_err(DebitApplicationError::DebitNoteNotPosted { status: dn.status }));
    }

    let locked_bills = bills::get_many_for_update(&mut cx.tx, &unique_bill_ids).await?;
    let bill_by_id: HashMap<Uuid, &Bill> = locked_bills.iter().map(|b| (b.id, b)).collect();

    let existing_apps = debit_notes::list_active_applications_for_debit_note(&mut cx.tx, dn.id).await?;
    let already_applied = Cents(existing_apps.iter().map(|a| a.amount_cents.0).sum());
    let existing_active_bill_ids: HashSet<Uuid> = existing_apps.into_iter().map(|a| a.bill_id).collect();

    // Load bill targets through the ONE shared helper in `commands/vendor_payment.rs`
    // and enforce the ONE shared payable-bill rule (`ensure_bill_payable_for_application`).
    let requested_pairs: Vec<(Uuid, Cents)> = input
        .applications
        .iter()
        .map(|item| (item.bill_id, item.amount_cents))
        .collect();
    let targets = vendor_payment_cmd::load_payable_bill_targets(cx, &bill_by_id, &requested_pairs).await?;

    let _batch_total = debit_note::validate_debit_application_batch(
        dn.status,
        dn.contact_id,
        dn.total_cents,
        already_applied,
        &existing_active_bill_ids,
        &targets,
    )
    .map_err(app_err)?;

    for target in &targets {
        vendor_payment_cmd::check_bill_payable_for_application(target, dn.contact_id)?;
    }

    // A debit note only reduces bills in its own currency: amounts are cents of
    // one currency, never converted.
    for item in &input.applications {
        let bill = bill_by_id[&item.bill_id];
        if bill.currency != dn.currency {
            return Err(CommandError::refused(
                "currency_mismatch",
                format!(
                    "debit note is in {} but bill {} is in {}; apply it only to bills in the same currency",
                    dn.currency,
                    bill.bill_number.as_deref().unwrap_or("(unnumbered)"),
                    bill.currency
                ),
            ));
        }
    }

    let applied_on = input.applied_on.unwrap_or_else(|| cx.now.date_naive());
    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let mut applied_rows = Vec::with_capacity(input.applications.len());
    let mut bills_out = Vec::with_capacity(input.applications.len());
    let mut event_apps = Vec::with_capacity(input.applications.len());
    let mut paid_bills_payloads = Vec::new();

    for item in &input.applications {
        let bill = bill_by_id[&item.bill_id];
        let balance_before = bill.balance_due_cents;

        let created_app = debit_notes::create_application(
            &mut cx.tx,
            cx.company_id,
            NewDebitNoteApplication {
                debit_note_id: dn.id,
                bill_id: bill.id,
                amount_cents: item.amount_cents,
                applied_on,
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        // Recompute bill paid/balance ONLY through the single existing path.
        let (updated_bill, state) = vendor_payment_cmd::recompute_and_save_bill_balances(cx, bill).await?;
        let balance_after = updated_bill.balance_due_cents;

        if balance_after <= Cents::ZERO {
            paid_bills_payloads.push(debit_note::build_bill_paid_via_debit_note_payload(
                updated_bill.id,
                updated_bill.bill_number.as_deref(),
                updated_bill.vendor_invoice_number.as_deref(),
                updated_bill.external_id.as_deref(),
                updated_bill.external_source.as_deref(),
                updated_bill.total_cents,
                updated_bill.contact_id,
                dn.id,
                dn.issue_date,
            ));
        }

        applied_rows.push(json!({
            "id": created_app.id,
            "bill_id": updated_bill.id,
            "bill_number": updated_bill.bill_number,
            "vendor_invoice_number": updated_bill.vendor_invoice_number,
            "applied_on": applied_on,
            "amount_cents": item.amount_cents,
            "balance_before_cents": balance_before,
            "balance_after_cents": balance_after,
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

    // Recompute debit note's applied and remaining balances.
    let new_applied = debit_notes::active_applied_sum_for_debit_note(&mut cx.tx, dn.id).await?;
    let recomputed_dn =
        debit_note::recompute_debit_note_balances(dn.total_cents, dn.status, new_applied).map_err(calc_err)?;
    debit_notes::update_application_balances(
        &mut cx.tx,
        dn.id,
        recomputed_dn.amount_applied_cents,
        recomputed_dn.balance_remaining_cents,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("debit_note_not_posted", "debit note is no longer posted", Map::new())
    })?;

    // Applying posts NO journal entry: A/P was already debited on post.
    // The transactional event carries `paid_bills` so outbound webhooks are
    // dispatched AFTER commit (never inside the transaction, and never on preview).
    cx.emit(
        "debit_note_applied",
        Some(dn.id),
        json!({
            "debit_note_id": dn.id,
            "applications": event_apps,
            "amount_applied_cents": recomputed_dn.amount_applied_cents,
            "balance_remaining_cents": recomputed_dn.balance_remaining_cents,
            "paid_bills": paid_bills_payloads,
        }),
    )
    .await?;

    for paid_bill in &paid_bills_payloads {
        let bill_id = paid_bill["bill_id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        cx.emit(
            "bill.paid",
            bill_id,
            json!({
                "bill_paid": paid_bill,
                "originated_from": Option::<&str>::None,
            }),
        )
        .await?;
    }

    // Outbound `books.bill.paid` webhooks (carrying `paid_via: "debit_note"`)
    // are dispatched strictly post-commit from the committed `bill.paid`
    // event-log rows (`webhook_worker`).

    let detail = load_debit_note_detail(cx, dn.id).await?;
    Ok(json!({
        "debit_note": detail,
        "applications": applied_rows,
        "bills": bills_out,
        "paid_bills": paid_bills_payloads,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnapplyInput {
    application_id: Uuid,
    reason: Option<String>,
}

async fn unapply(cx: &mut Cx<'_>, input: UnapplyInput) -> Result<Value, CommandError> {
    let reason = debit_note::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(validation_err)?
        .unwrap_or_else(|| END_REASON_UNAPPLIED.to_owned());

    let app = debit_notes::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("debit_note_application"))?;

    // Canonical lock order: debit note FIRST, then bill.
    let dn = debit_notes::get_for_update(&mut cx.tx, app.debit_note_id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;
    let bill_row = bills::get_for_update(&mut cx.tx, app.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if dn.status == DebitNoteStatus::Void {
        return Err(CommandError::conflict_with(
            "debit_note_void",
            "cannot unapply from a void debit note",
            Map::new(),
        ));
    }

    let fresh_app = debit_notes::get_application_by_id(&mut cx.tx, input.application_id)
        .await?
        .ok_or(CommandError::NotFound("debit_note_application"))?;
    if fresh_app.status != ApplicationStatus::Active {
        return Err(CommandError::conflict_with(
            "application_already_voided",
            "debit note application is already voided",
            Map::new(),
        ));
    }

    let voided_on = cx.now.date_naive().max(fresh_app.applied_on);
    period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;

    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let voided_app = debit_notes::void_application(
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
            "debit note application is already voided",
            Map::new(),
        )
    })?;

    // Recompute bill paid/balance due through the single existing path.
    let (updated_bill, bill_state) = vendor_payment_cmd::recompute_and_save_bill_balances(cx, &bill_row).await?;

    // Recompute debit note applied/remaining balances.
    let remaining_applied = debit_notes::active_applied_sum_for_debit_note(&mut cx.tx, dn.id).await?;
    let recomputed_dn =
        debit_note::recompute_debit_note_balances(dn.total_cents, dn.status, remaining_applied).map_err(calc_err)?;
    debit_notes::update_application_balances(
        &mut cx.tx,
        dn.id,
        recomputed_dn.amount_applied_cents,
        recomputed_dn.balance_remaining_cents,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("debit_note_not_posted", "debit note is no longer posted", Map::new())
    })?;

    cx.emit(
        "debit_note.unapplied",
        Some(dn.id),
        json!({
            "debit_note_id": dn.id,
            "application_id": voided_app.id,
            "bill_id": updated_bill.id,
            "amount_cents": voided_app.amount_cents,
            "reason": reason,
        }),
    )
    .await?;

    let detail = load_debit_note_detail(cx, dn.id).await?;
    Ok(json!({
        "debit_note": detail,
        "voided_application": serialize_application(
            voided_app,
            updated_bill.bill_number.clone(),
            updated_bill.vendor_invoice_number.clone(),
        ),
        "bill": serialize_affected_bill(&updated_bill, bill_state),
    }))
}

// ── Void ──────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidInput {
    id: Uuid,
    reversal_date: Option<NaiveDate>,
}

async fn void(cx: &mut Cx<'_>, input: VoidInput) -> Result<Value, CommandError> {
    let before = debit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("debit_note"))?;

    if before.status != DebitNoteStatus::Posted {
        return Err(CommandError::conflict_with(
            "debit_note_not_posted",
            format!(
                "only posted debit notes can be voided (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    let has_active = debit_notes::has_active_applications(&mut cx.tx, before.id).await?;
    if has_active || before.amount_applied_cents.is_positive() {
        return Err(CommandError::refused(
            "debit_note_has_applications",
            "debit note has amounts applied; unapply first",
        ));
    }

    let void_date = input.reversal_date.unwrap_or_else(|| cx.now.date_naive());
    let mut reversal_entry_id = None;
    let mut reversed_movement_count = 0usize;

    let lines = debit_notes::list_lines(&mut cx.tx, before.id).await?;
    let line_ids: Vec<Uuid> = lines.iter().map(|l| l.id).collect();
    let unreversed_before = debit_notes::unreversed_movements_for_debit_note_lines(&mut cx.tx, &line_ids)
        .await?
        .len();

    if let Some(je_id) = before.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
    {
        match je.status {
            EntryStatus::Posted if je.reversed_by_id.is_none() => {
                let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or(CommandError::NotFound("period"))?;

                if orig_period.status.accepts_edits() && input.reversal_date.is_none() {
                    // Original period is open: reverse in place on original date.
                    // `reverse_entry_in_tx` invokes `apply_reversal_side_effects`,
                    // which reverses inventory movements linked to `je.id`.
                    let (_updated_orig, reversal) =
                        journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
                    reversal_entry_id = Some(reversal.id);
                } else {
                    // Original period is closed (or caller supplied reversal_date):
                    // void-reverse into today's open period.
                    if let Some(start) = journal::ledger_start_date(&mut cx.tx).await?
                        && void_date < start
                    {
                        return Err(CommandError::refused(
                            "period_closed",
                            format!("void date {void_date} precedes the ledger start date {start}"),
                        ));
                    }
                    let reversal_period = period_cmd::find_or_create_open_period_for_date(cx, void_date)
                        .await
                        .map_err(map_period_closed)?;
                    let (_updated_orig, reversal) =
                        journal_cmd::reverse_entry_in_tx(cx, je, &reversal_period, Some(void_date)).await?;
                    reversal_entry_id = Some(reversal.id);
                }
            }
            EntryStatus::Reversed => {
                reversal_entry_id = je.reversed_by_id;
            }
            _ => {}
        }
    }

    // Reverse any remaining unreversed debit_note_line inventory movements (e.g.
    // imported notes whose movements lacked `journal_entry_id`). Already-reversed
    // movements are excluded so this is strictly idempotent and never gives
    // stock back twice when the journal entry was reversed earlier or above.
    let remaining = debit_notes::unreversed_movements_for_debit_note_lines(&mut cx.tx, &line_ids).await?;
    let reversed_by_je = unreversed_before.saturating_sub(remaining.len());
    reversed_movement_count += reversed_by_je;

    if !remaining.is_empty() {
        let item_ids: Vec<Uuid> = remaining.iter().map(|m| m.item_id).collect();
        inventory::lock_items(&mut cx.tx, &item_ids).await?;
        let to_reverse = debit_notes::unreversed_movements_for_debit_note_lines(&mut cx.tx, &line_ids).await?;
        for m in &to_reverse {
            let inv_qty = m
                .quantity
                .checked_neg()
                .ok_or_else(|| CommandError::refused("valuation_overflow", "quantity negation overflow"))?;
            let inv_val = m
                .value_cents
                .0
                .checked_neg()
                .map(Cents)
                .ok_or_else(|| CommandError::refused("valuation_overflow", "value negation overflow"))?;
            inventory::insert_movement(
                &mut cx.tx,
                cx.company_id,
                NewInventoryMovement {
                    item_id: m.item_id,
                    occurred_on: void_date,
                    quantity: inv_qty,
                    value_cents: inv_val,
                    unit_cost_snapshot: m.unit_cost_snapshot,
                    source_type: m.source_type,
                    source_id: m.source_id,
                    journal_entry_id: reversal_entry_id,
                    segment_id: m.segment_id,
                    provisional: false,
                    reversal_of_id: Some(m.id),
                },
                cx.now,
            )
            .await
            .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to reverse inventory movement: {e:?}")))?;
            reversed_movement_count += 1;
        }
    }

    let voided = debit_notes::mark_void(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| {
            CommandError::conflict_with("debit_note_not_posted", "debit note is no longer posted", Map::new())
        })?;

    cx.emit(
        "debit_note_voided",
        Some(voided.id),
        json!({
            "debit_note_id": voided.id,
            "debit_note_number": voided.debit_note_number,
            "contact_id": voided.contact_id,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "reversed_movement_count": reversed_movement_count,
            "voided_at": voided.voided_at,
        }),
    )
    .await?;

    let detail = load_debit_note_detail(cx, voided.id).await?;
    Ok(json!({
        "debit_note": detail,
        "reversal_entry_id": reversal_entry_id,
        "reversed_movement_count": reversed_movement_count,
    }))
}
