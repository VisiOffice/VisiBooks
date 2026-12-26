use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::ap_ownership::{GuardAction, RecordingContext};
use visibooks_domain::bill::{
    self, BillCalculationError, BillLineCalcInput, BillPostingAccounts, BillPostingError, BillPostingInput,
    BillPostingLine, BillStatus, BillValidationError, ItemDisposition, MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS,
    MAX_NOTES_CHARS, MAX_PO_NUMBER_CHARS, MAX_VENDOR_INVOICE_NUMBER_CHARS,
};
use visibooks_domain::inventory::MovementSourceType;
use visibooks_domain::invoice::{self as domain_invoice, Quantity};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::settings::AccountingBasis;
use visibooks_domain::tax_rate::{self, TaxAccountDestination, TaxRateAccounts, TaxSide};
use visibooks_domain::vendor_payment::{self as domain_vendor_payment, BillPaymentStatus};
use visibooks_store::accounts::{self, Account};
use visibooks_store::bills::{
    self, Bill, BillFilter, BillLine, BillLinePostUpdate, NewBillLine, NewDraftBill, PostBillUpdate, UpdateDraftBill,
    WriteError,
};
use visibooks_store::inventory::{self, InventoryItem, NewInventoryMovement};
use visibooks_store::{contacts, journal, periods, segments, settings, tax_rates, vendor_payments};

use super::ap_ownership::{self, GuardTarget};
use super::inventory_item as inventory_cmd;
use super::journal as journal_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;
const MAX_BULK_POST_IDS: usize = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "bill.list" => list(cx, parse(input)?).await,
        "bill.get" => get(cx, parse(input)?).await,
        "bill.create" => create(cx, parse(input)?).await,
        "bill.update" => update(cx, parse(input)?).await,
        "bill.delete" => delete(cx, parse(input)?).await,
        "bill.post" => post(cx, parse(input)?).await,
        "bill.bulk_post" => bulk_post(cx, parse(input)?).await,
        "bill.void" => void(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: BillValidationError) -> CommandError {
    match e {
        BillValidationError::DispositionWithoutItem | BillValidationError::DirectToJobNeedsJobSegment => {
            CommandError::refused(e.code(), e.to_string())
        }
        other => CommandError::Invalid(other.to_string()),
    }
}

fn calc_err(e: BillCalculationError) -> CommandError {
    match e {
        BillCalculationError::NegativeUnitPrice
        | BillCalculationError::NegativeTax
        | BillCalculationError::NegativeAmountPaid
        | BillCalculationError::Tax(_) => CommandError::Invalid(e.to_string()),
        BillCalculationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
    }
}

fn posting_err(e: BillPostingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateBillNumber => CommandError::refused(
            "duplicate_bill_number",
            "a bill with this bill_number already exists in this company",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a bill with this external_source and external_id already exists in this company",
        ),
        WriteError::ImmutableBill => {
            CommandError::conflict_with("bill_not_draft", "Bills cannot be modified after posting", Map::new())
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

#[derive(Serialize)]
struct SerializedBill {
    id: Uuid,
    bill_number: Option<String>,
    vendor_invoice_number: Option<String>,
    normalized_vendor_invoice_number: Option<String>,
    po_number: Option<String>,
    status: BillStatus,
    payment_status: Option<BillPaymentStatus>,
    payment_queued: bool,
    contact_id: Uuid,
    contact_name: String,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: String,
    subtotal_cents: Cents,
    tax_cents: Cents,
    total_cents: Cents,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
    journal_entry_id: Option<Uuid>,
    gl_recorded: bool,
    posted_at: Option<DateTime<Utc>>,
    voided_at: Option<DateTime<Utc>>,
    notes: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    metadata: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedBillLine {
    id: Uuid,
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    disposition: Option<ItemDisposition>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_rate_label: Option<String>,
    tax_amount_cents: Cents,
    segment_id: Option<Uuid>,
}

#[derive(Serialize)]
struct SerializedBillDetail {
    #[serde(flatten)]
    bill: SerializedBill,
    lines: Vec<SerializedBillLine>,
}

fn serialize_bill(b: Bill, contact_name: String, has_pending_payment: bool) -> SerializedBill {
    let normalized_vendor_invoice_number = bill::normalize_vendor_invoice_number(b.vendor_invoice_number.as_deref());
    let gl_recorded = b.journal_entry_id.is_some();
    let payment_queued = b.status == BillStatus::Posted && has_pending_payment;
    let payment_status = domain_vendor_payment::derive_bill_payment_status(
        b.status,
        b.amount_paid_cents,
        b.balance_due_cents,
        has_pending_payment,
    );
    SerializedBill {
        id: b.id,
        bill_number: b.bill_number,
        vendor_invoice_number: b.vendor_invoice_number,
        normalized_vendor_invoice_number,
        po_number: b.po_number,
        status: b.status,
        payment_status,
        payment_queued,
        contact_id: b.contact_id,
        contact_name,
        issue_date: b.issue_date,
        due_date: b.due_date,
        currency: b.currency,
        subtotal_cents: b.subtotal_cents,
        tax_cents: b.tax_cents,
        total_cents: b.total_cents,
        amount_paid_cents: b.amount_paid_cents,
        balance_due_cents: b.balance_due_cents,
        journal_entry_id: b.journal_entry_id,
        gl_recorded,
        posted_at: b.posted_at,
        voided_at: b.voided_at,
        notes: b.notes,
        external_source: b.external_source,
        external_id: b.external_id,
        metadata: b.metadata,
        created_at: b.created_at,
        updated_at: b.updated_at,
    }
}

fn serialize_line(line: BillLine, rate_lookup: &HashMap<Uuid, i32>) -> SerializedBillLine {
    let label_rate = line
        .tax_rate_millipercent_snapshot
        .or_else(|| line.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()));
    SerializedBillLine {
        id: line.id,
        position: line.position,
        account_id: line.account_id,
        item_id: line.item_id,
        disposition: line.disposition,
        description: line.description,
        quantity: line.quantity,
        unit_price_cents: line.unit_price_cents,
        amount_cents: line.amount_cents,
        tax_rate_id: line.tax_rate_id,
        tax_rate_millipercent_snapshot: line.tax_rate_millipercent_snapshot,
        tax_rate_label: domain_invoice::format_tax_rate_label(label_rate),
        tax_amount_cents: line.tax_amount_cents,
        segment_id: line.segment_id,
    }
}

async fn load_tax_rates_for_lines(cx: &mut Cx<'_>, lines: &[BillLine]) -> Result<HashMap<Uuid, i32>, CommandError> {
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
                "tax rate '{}' is a sales rate and cannot be charged on a bill",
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

fn validate_metadata(raw: Option<Value>) -> Result<Value, CommandError> {
    match raw {
        None => Ok(json!({})),
        Some(v) if v.is_object() => Ok(v),
        Some(_) => Err(validation_err(BillValidationError::InvalidMetadata)),
    }
}

/// Resolves the COGS expense account for a `direct_to_job` item line without
/// ever creating an account on the fly.
async fn resolve_cogs_account(cx: &mut Cx<'_>, item: &InventoryItem) -> Result<Account, CommandError> {
    if let Some(acct_id) = item.cogs_account_id {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
            return Err(CommandError::refused(
                "account_not_found",
                "cogs account not found in this company",
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("cogs account '{}' is inactive", acct.name),
            ));
        }
        if acct.account_type != AccountType::Expense {
            return Err(CommandError::refused(
                "invalid_cogs_account",
                format!("cogs account '{}' must be an expense account", acct.name),
            ));
        }
        return Ok(acct);
    }

    let expense_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Expense)).await?;
    expense_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::Cogs))
        .ok_or_else(|| {
            CommandError::refused(
                "cogs_account_missing",
                "no active Cost of Goods Sold account found; run inventory_item.setup_accounts or set cogs_account_id on the item",
            )
        })
}

async fn resolve_tax_expense_account_id(cx: &mut Cx<'_>) -> Result<Option<Uuid>, CommandError> {
    let expense_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Expense)).await?;
    Ok(expense_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::Tax))
        .map(|a| a.id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<BillStatus>,
    contact_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    #[serde(default)]
    open_only: bool,
    #[serde(default)]
    without_ledger_entry: bool,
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

    let rows = bills::list(
        &mut cx.tx,
        BillFilter {
            status: input.status,
            contact_id: input.contact_id,
            from: input.from,
            to: input.to,
            open_only: input.open_only,
            without_ledger_entry: input.without_ledger_entry,
            query: input.query.as_deref(),
            limit,
        },
    )
    .await?;

    let bill_ids: Vec<Uuid> = rows.iter().map(|r| r.bill.id).collect();
    let pending_bill_ids = vendor_payments::bill_ids_with_pending_payment(&mut cx.tx, &bill_ids).await?;

    let mut total_cents = Cents::ZERO;
    let mut balance_due_cents = Cents::ZERO;
    let mut without_ledger_entry = 0usize;
    let mut serialized = Vec::with_capacity(rows.len());

    for row in rows {
        total_cents = total_cents
            .checked_add(row.bill.total_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "bill totals overflowed"))?;
        balance_due_cents = balance_due_cents
            .checked_add(row.bill.balance_due_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "bill balance totals overflowed"))?;
        if row.bill.journal_entry_id.is_none() {
            without_ledger_entry += 1;
        }
        let has_pending = pending_bill_ids.contains(&row.bill.id);
        serialized.push(serialize_bill(row.bill, row.contact_name, has_pending));
    }

    Ok(json!({
        "count": serialized.len(),
        "totals": {
            "total_cents": total_cents,
            "balance_due_cents": balance_due_cents,
            "without_ledger_entry": without_ledger_entry,
        },
        "bills": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let found = bills::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let lines = bills::list_lines(&mut cx.tx, found.bill.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let has_pending = vendor_payments::bill_has_pending_payment(&mut cx.tx, found.bill.id).await?;
    let detail = SerializedBillDetail {
        bill: serialize_bill(found.bill, found.contact_name, has_pending),
        lines: lines.into_iter().map(|l| serialize_line(l, &rate_lookup)).collect(),
    };
    Ok(json!({ "bill": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    disposition: Option<ItemDisposition>,
    description: Option<String>,
    quantity: Option<String>,
    unit_price_cents: Cents,
    tax_rate_id: Option<Uuid>,
    #[serde(default)]
    tax_amount_cents: Cents,
    segment_id: Option<Uuid>,
    position: Option<i32>,
}

struct PreparedLine {
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    disposition: Option<ItemDisposition>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
    segment_id: Option<Uuid>,
}

#[derive(Default)]
struct ExistingRefs {
    accounts: HashSet<Uuid>,
    items: HashSet<Uuid>,
    tax_rates: HashSet<Uuid>,
    segments: HashSet<Uuid>,
}

impl ExistingRefs {
    fn from_lines(lines: &[BillLine]) -> Self {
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
            if let Some(id) = l.segment_id {
                refs.segments.insert(id);
            }
        }
        refs
    }
}

async fn resolve_and_compute_lines(
    cx: &mut Cx<'_>,
    raw_lines: Vec<LineInput>,
    header_tax_cents: Cents,
    existing_refs: &ExistingRefs,
    rate_cache: &mut HashMap<Uuid, i32>,
) -> Result<(Vec<PreparedLine>, bill::ComputedBillTotals), CommandError> {
    struct IntermediateLine {
        position: i32,
        account_id: Option<Uuid>,
        item_id: Option<Uuid>,
        disposition: Option<ItemDisposition>,
        description: Option<String>,
        quantity: Quantity,
        unit_price_cents: Cents,
        tax_rate_id: Option<Uuid>,
        segment_id: Option<Uuid>,
    }

    let mut intermediate = Vec::with_capacity(raw_lines.len());
    let mut calc_inputs = Vec::with_capacity(raw_lines.len());
    let mut validated_accounts: HashSet<Uuid> = HashSet::new();
    let mut validated_items: HashSet<Uuid> = HashSet::new();
    let mut segment_type_code_cache: HashMap<Uuid, String> = HashMap::new();

    for (idx, line) in raw_lines.into_iter().enumerate() {
        let line_no = idx + 1;
        let description =
            bill::normalize_optional_text(line.description.as_deref(), "description", MAX_DESCRIPTION_CHARS)
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let quantity = match line.quantity {
            Some(ref raw) => raw
                .parse::<Quantity>()
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?,
            None => Quantity::ONE,
        };
        let unit_price_cents = bill::validate_unit_price(line.unit_price_cents)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let existing_tax_amount = bill::validate_non_negative_tax(line.tax_amount_cents)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let position = match line.position {
            Some(p) => bill::validate_position(p).map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?,
            None => i32::try_from(idx).map_err(|_| CommandError::Invalid("too many bill lines".into()))?,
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

        let segment_type_code = if let Some(seg_id) = line.segment_id {
            if let Some(code) = segment_type_code_cache.get(&seg_id) {
                Some(code.clone())
            } else {
                let Some(seg) = segments::get_segment_by_id(&mut cx.tx, seg_id).await? else {
                    return Err(CommandError::refused(
                        "segment_not_found",
                        format!("line {line_no}: segment not found"),
                    ));
                };
                if !seg.active && !existing_refs.segments.contains(&seg_id) {
                    return Err(CommandError::refused(
                        "segment_inactive",
                        format!("line {line_no}: segment '{}' is inactive", seg.name),
                    ));
                }
                let Some(st) = segments::get_type_by_id(&mut cx.tx, seg.segment_type_id).await? else {
                    return Err(CommandError::refused(
                        "segment_type_not_found",
                        format!("line {line_no}: segment type not found"),
                    ));
                };
                segment_type_code_cache.insert(seg_id, st.code.clone());
                Some(st.code)
            }
        } else {
            None
        };

        let disposition = bill::resolve_item_disposition(line.item_id, line.disposition, segment_type_code.as_deref())
            .map_err(validation_err)?;

        let tax_rate_millipercent = match line.tax_rate_id {
            Some(tid) => {
                let allow_archived = existing_refs.tax_rates.contains(&tid);
                Some(ensure_purchase_tax_rate(cx, tid, allow_archived, rate_cache).await?)
            }
            None => None,
        };

        calc_inputs.push(BillLineCalcInput {
            quantity,
            unit_price: unit_price_cents,
            tax_rate_millipercent,
            existing_tax_amount,
        });

        intermediate.push(IntermediateLine {
            position,
            account_id: line.account_id,
            item_id: line.item_id,
            disposition,
            description,
            quantity,
            unit_price_cents,
            tax_rate_id: line.tax_rate_id,
            segment_id: line.segment_id,
        });
    }

    let totals =
        bill::calculate_totals(&calc_inputs, header_tax_cents, Cents::ZERO, BillStatus::Draft).map_err(calc_err)?;

    let mut prepared = Vec::with_capacity(intermediate.len());
    for (item, computed) in intermediate.into_iter().zip(totals.lines.iter()) {
        prepared.push(PreparedLine {
            position: item.position,
            account_id: item.account_id,
            item_id: item.item_id,
            disposition: item.disposition,
            description: item.description,
            quantity: item.quantity,
            unit_price_cents: item.unit_price_cents,
            amount_cents: computed.amount,
            tax_rate_id: item.tax_rate_id,
            tax_rate_millipercent_snapshot: computed.tax_rate_millipercent_snapshot,
            tax_amount_cents: computed.tax_amount,
            segment_id: item.segment_id,
        });
    }

    Ok((prepared, totals))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    contact_id: Uuid,
    vendor_invoice_number: Option<String>,
    po_number: Option<String>,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: Option<String>,
    #[serde(default)]
    tax_cents: Cents,
    notes: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    metadata: Option<Value>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let vendor_invoice_number = bill::normalize_optional_text(
        input.vendor_invoice_number.as_deref(),
        "vendor_invoice_number",
        MAX_VENDOR_INVOICE_NUMBER_CHARS,
    )
    .map_err(validation_err)?;
    let po_number = bill::normalize_optional_text(input.po_number.as_deref(), "po_number", MAX_PO_NUMBER_CHARS)
        .map_err(validation_err)?;
    let currency = bill::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let header_tax_cents = bill::validate_non_negative_tax(input.tax_cents).map_err(validation_err)?;
    let notes =
        bill::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?;
    let external_source =
        bill::normalize_optional_text(input.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?;
    let external_id = bill::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;
    let metadata = validate_metadata(input.metadata)?;

    let contact_name = ensure_contact(cx, input.contact_id, false).await?;
    ap_ownership::guard(
        cx,
        GuardTarget::Contacts(&[input.contact_id]),
        GuardAction::BillWrite,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;
    let mut rate_cache = HashMap::new();
    let existing_refs = ExistingRefs::default();

    let (prepared_lines, totals) =
        resolve_and_compute_lines(cx, input.lines, header_tax_cents, &existing_refs, &mut rate_cache).await?;

    let new_lines: Vec<NewBillLine<'_>> = prepared_lines
        .iter()
        .map(|l| NewBillLine {
            position: l.position,
            account_id: l.account_id,
            item_id: l.item_id,
            disposition: l.disposition,
            description: l.description.as_deref(),
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
            tax_rate_id: l.tax_rate_id,
            tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
            tax_amount_cents: l.tax_amount_cents,
            segment_id: l.segment_id,
        })
        .collect();

    let (created, stored_lines) = bills::create_draft(
        &mut cx.tx,
        cx.company_id,
        NewDraftBill {
            contact_id: input.contact_id,
            vendor_invoice_number: vendor_invoice_number.as_deref(),
            po_number: po_number.as_deref(),
            issue_date: input.issue_date,
            due_date: input.due_date,
            currency: &currency,
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_due_cents: totals.balance_due,
            notes: notes.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
            metadata: &metadata,
        },
        &new_lines,
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let detail = SerializedBillDetail {
        bill: serialize_bill(created.clone(), contact_name, false),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
    };

    let mut payload = json!({
        "bill_id": created.id,
        "contact_id": created.contact_id,
        "vendor_invoice_number": created.vendor_invoice_number,
        "total_cents": created.total_cents,
        "line_count": detail.lines.len(),
    });
    if let Some(ref ext_id) = created.external_id {
        payload["external_id"] = json!(ext_id);
    }
    cx.emit("bill.created", Some(created.id), payload).await?;

    Ok(json!({ "bill": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    vendor_invoice_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    po_number: Option<Option<String>>,
    issue_date: Option<NaiveDate>,
    due_date: Option<NaiveDate>,
    currency: Option<String>,
    tax_cents: Option<Cents>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
    metadata: Option<Value>,
    lines: Option<Vec<LineInput>>,
}

#[derive(PartialEq, Eq)]
struct LineComparable {
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    disposition: Option<ItemDisposition>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
    segment_id: Option<Uuid>,
}

fn comparable_from_stored(l: &BillLine) -> LineComparable {
    LineComparable {
        position: l.position,
        account_id: l.account_id,
        item_id: l.item_id,
        disposition: l.disposition,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
        tax_amount_cents: l.tax_amount_cents,
        segment_id: l.segment_id,
    }
}

fn comparable_from_prepared(l: &PreparedLine) -> LineComparable {
    LineComparable {
        position: l.position,
        account_id: l.account_id,
        item_id: l.item_id,
        disposition: l.disposition,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
        tax_amount_cents: l.tax_amount_cents,
        segment_id: l.segment_id,
    }
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = bills::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "bill_not_draft",
            format!("only draft bills can be modified (current status: {})", before.status),
            Map::new(),
        ));
    }

    let existing_lines = bills::list_lines(&mut cx.tx, before.id).await?;
    let existing_refs = ExistingRefs::from_lines(&existing_lines);

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let contact_name = ensure_contact(cx, contact_id, contact_id == before.contact_id).await?;
    if contact_id != before.contact_id {
        ap_ownership::guard(
            cx,
            GuardTarget::Contacts(&[before.contact_id, contact_id]),
            GuardAction::BillWrite,
            RecordingContext::for_command(cx.spec.name),
        )
        .await?;
    }

    let vendor_invoice_number = match input.vendor_invoice_number {
        Some(raw) => {
            bill::normalize_optional_text(raw.as_deref(), "vendor_invoice_number", MAX_VENDOR_INVOICE_NUMBER_CHARS)
                .map_err(validation_err)?
        }
        None => before.vendor_invoice_number.clone(),
    };
    let po_number = match input.po_number {
        Some(raw) => {
            bill::normalize_optional_text(raw.as_deref(), "po_number", MAX_PO_NUMBER_CHARS).map_err(validation_err)?
        }
        None => before.po_number.clone(),
    };
    let issue_date = input.issue_date.unwrap_or(before.issue_date);
    let due_date = input.due_date.unwrap_or(before.due_date);
    let currency = match input.currency {
        Some(ref raw) => bill::normalize_currency(Some(raw)).map_err(validation_err)?,
        None => before.currency.clone(),
    };
    let header_tax_cents = match input.tax_cents {
        Some(t) => bill::validate_non_negative_tax(t).map_err(validation_err)?,
        None => before.tax_cents,
    };
    let notes = match input.notes {
        Some(raw) => bill::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?,
        None => before.notes.clone(),
    };
    let external_source = match input.external_source {
        Some(raw) => bill::normalize_optional_text(raw.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => {
            bill::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS).map_err(validation_err)?
        }
        None => before.external_id.clone(),
    };
    let metadata = match input.metadata {
        Some(v) => validate_metadata(Some(v))?,
        None => before.metadata.clone(),
    };

    let mut rate_cache = HashMap::new();

    let (prepared_lines, totals, lines_changed) = match input.lines {
        Some(raw_lines) => {
            let (mut prepared, totals) =
                resolve_and_compute_lines(cx, raw_lines, header_tax_cents, &existing_refs, &mut rate_cache).await?;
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
                calc_inputs.push(BillLineCalcInput {
                    quantity: line.quantity,
                    unit_price: line.unit_price_cents,
                    tax_rate_millipercent: rate,
                    existing_tax_amount: line.tax_amount_cents,
                });
            }
            let totals = bill::calculate_totals(&calc_inputs, header_tax_cents, Cents::ZERO, BillStatus::Draft)
                .map_err(calc_err)?;

            let line_amounts_drifted = existing_lines.iter().zip(totals.lines.iter()).any(|(l, c)| {
                l.amount_cents != c.amount
                    || l.tax_amount_cents != c.tax_amount
                    || l.tax_rate_millipercent_snapshot != c.tax_rate_millipercent_snapshot
            });

            if line_amounts_drifted {
                let refreshed: Vec<PreparedLine> = existing_lines
                    .iter()
                    .zip(totals.lines.iter())
                    .map(|(l, c)| PreparedLine {
                        position: l.position,
                        account_id: l.account_id,
                        item_id: l.item_id,
                        disposition: l.disposition,
                        description: l.description.clone(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: c.amount,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: c.tax_rate_millipercent_snapshot,
                        tax_amount_cents: c.tax_amount,
                        segment_id: l.segment_id,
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
    record_change(
        &mut changes,
        "vendor_invoice_number",
        &before.vendor_invoice_number,
        &vendor_invoice_number,
    );
    record_change(&mut changes, "po_number", &before.po_number, &po_number);
    record_change(&mut changes, "issue_date", &before.issue_date, &issue_date);
    record_change(&mut changes, "due_date", &before.due_date, &due_date);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(&mut changes, "subtotal_cents", &before.subtotal_cents, &totals.subtotal);
    record_change(&mut changes, "tax_cents", &before.tax_cents, &totals.tax);
    record_change(&mut changes, "total_cents", &before.total_cents, &totals.total);
    record_change(
        &mut changes,
        "balance_due_cents",
        &before.balance_due_cents,
        &totals.balance_due,
    );
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(
        &mut changes,
        "external_source",
        &before.external_source,
        &external_source,
    );
    record_change(&mut changes, "external_id", &before.external_id, &external_id);
    record_change(&mut changes, "metadata", &before.metadata, &metadata);
    if lines_changed {
        let new_count = prepared_lines.as_ref().map_or(existing_lines.len(), Vec::len);
        changes.insert(
            "lines".to_owned(),
            json!({ "from_count": existing_lines.len(), "to_count": new_count }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("bill.update"));
    }

    let replacement_refs: Option<Vec<NewBillLine<'_>>> = prepared_lines.as_ref().map(|pl| {
        pl.iter()
            .map(|l| NewBillLine {
                position: l.position,
                account_id: l.account_id,
                item_id: l.item_id,
                disposition: l.disposition,
                description: l.description.as_deref(),
                quantity: l.quantity,
                unit_price_cents: l.unit_price_cents,
                amount_cents: l.amount_cents,
                tax_rate_id: l.tax_rate_id,
                tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                tax_amount_cents: l.tax_amount_cents,
                segment_id: l.segment_id,
            })
            .collect()
    });

    let (updated, stored_lines) = bills::update_draft(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateDraftBill {
            contact_id,
            vendor_invoice_number: vendor_invoice_number.as_deref(),
            po_number: po_number.as_deref(),
            issue_date,
            due_date,
            currency: &currency,
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_due_cents: totals.balance_due,
            notes: notes.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
            metadata: &metadata,
        },
        replacement_refs.as_deref(),
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("bill_not_draft", "bill is no longer a draft", Map::new()))?;

    let detail = SerializedBillDetail {
        bill: serialize_bill(updated.clone(), contact_name, false),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
    };

    cx.emit(
        "bill.updated",
        Some(updated.id),
        json!({ "bill_id": updated.id, "changes": changes }),
    )
    .await?;

    Ok(json!({ "bill": detail }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = bills::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "bill_not_draft",
            format!("only draft bills can be deleted (current status: {})", before.status),
            Map::new(),
        ));
    }

    if !bills::delete_draft(&mut cx.tx, before.id).await.map_err(write_err)? {
        return Err(CommandError::conflict_with(
            "bill_not_draft",
            "bill is no longer a draft",
            Map::new(),
        ));
    }

    cx.emit(
        "bill.deleted",
        Some(before.id),
        json!({
            "bill_id": before.id,
            "contact_id": before.contact_id,
            "vendor_invoice_number": before.vendor_invoice_number,
            "total_cents": before.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "bill_id": before.id,
    }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}

// ── Posting & bulk posting (#86) ──────────────────────────────────────────────

pub(crate) struct PostedBillOutcome {
    pub(crate) bill: Bill,
    pub(crate) detail: Value,
    pub(crate) journal_entry: Value,
    pub(crate) inventory_movements: Vec<Value>,
}

pub(crate) async fn post_bill_in_tx(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<PostedBillOutcome, CommandError> {
    let before = bills::get_for_update(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "bill_not_draft",
            format!("bill is not a draft (current status: {})", before.status),
            Map::new(),
        ));
    }

    ap_ownership::guard(
        cx,
        GuardTarget::Contacts(&[before.contact_id]),
        GuardAction::BillWrite,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    let existing_lines = bills::list_lines(&mut cx.tx, before.id).await?;
    if existing_lines.is_empty() {
        return Err(posting_err(BillPostingError::EmptyBill));
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting bills",
        ));
    };

    if before.issue_date < ledger_start_date {
        return Err(posting_err(BillPostingError::BeforeLedgerStart {
            issue_date: before.issue_date,
            ledger_start_date,
        }));
    }

    let has_item_lines = existing_lines.iter().any(|l| l.item_id.is_some());
    if has_item_lines && company_settings.default_basis == AccountingBasis::Cash {
        return Err(posting_err(BillPostingError::InventoryRequiresAccrual));
    }

    let contact = contacts::get_by_id(&mut cx.tx, before.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "vendor contact not found"))?;

    // Lock touched inventory items in ascending UUID order before touching the shelf.
    let item_ids: Vec<Uuid> = existing_lines.iter().filter_map(|l| l.item_id).collect();
    let locked_items = inventory::lock_items(&mut cx.tx, &item_ids).await?;
    let items_by_id: HashMap<Uuid, InventoryItem> = locked_items.into_iter().map(|i| (i.id, i)).collect();

    // Resolve segments and their segment_type codes for every line.
    let mut segment_info: HashMap<Uuid, (Uuid, String)> = HashMap::new();
    for line in &existing_lines {
        if let Some(seg_id) = line.segment_id
            && !segment_info.contains_key(&seg_id)
        {
            let Some(seg) = segments::get_segment_by_id(&mut cx.tx, seg_id).await? else {
                return Err(CommandError::refused("segment_not_found", "segment not found"));
            };
            let Some(st) = segments::get_type_by_id(&mut cx.tx, seg.segment_type_id).await? else {
                return Err(CommandError::refused(
                    "segment_type_not_found",
                    "segment type not found",
                ));
            };
            segment_info.insert(seg_id, (seg.segment_type_id, st.code));
        }
    }

    // Resolve purchase-side tax rates and validate reclaimable accounts.
    struct ResolvedTax {
        rate_millipercent: i32,
        destination: TaxAccountDestination,
    }
    let mut tax_cache: HashMap<Uuid, ResolvedTax> = HashMap::new();
    let mut rate_lookup: HashMap<Uuid, i32> = HashMap::new();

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

            rate_lookup.insert(tid, tr.rate_millipercent);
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
    let calc_inputs: Vec<BillLineCalcInput> = existing_lines
        .iter()
        .map(|line| BillLineCalcInput {
            quantity: line.quantity,
            unit_price: line.unit_price_cents,
            tax_rate_millipercent: line
                .tax_rate_id
                .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent)),
            existing_tax_amount: line.tax_amount_cents,
        })
        .collect();
    let computed = bill::calculate_totals(
        &calc_inputs,
        before.tax_cents,
        before.amount_paid_cents,
        BillStatus::Posted,
    )
    .map_err(calc_err)?;

    // Resolve each line's debit account and disposition.
    let mut posting_lines = Vec::with_capacity(existing_lines.len());
    let mut line_updates = Vec::with_capacity(existing_lines.len());

    for (line, comp) in existing_lines.iter().zip(computed.lines.iter()) {
        let seg_meta = line.segment_id.map(|id| &segment_info[&id]);
        let resolved_disposition =
            bill::resolve_item_disposition(line.item_id, line.disposition, seg_meta.map(|(_, code)| code.as_str()))
                .map_err(validation_err)?;

        let debit_account_id = if let Some(item_id) = line.item_id {
            let Some(item) = items_by_id.get(&item_id) else {
                return Err(CommandError::refused(
                    "inventory_item_not_found",
                    "inventory item not found in this company",
                ));
            };
            let acct = match resolved_disposition {
                Some(ItemDisposition::DirectToJob) => resolve_cogs_account(cx, item).await?,
                Some(ItemDisposition::Stock) | None => inventory_cmd::resolve_stock_account(cx, item).await?,
            };
            Some(acct.id)
        } else if let Some(acct_id) = line.account_id {
            let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
                return Err(CommandError::refused("account_not_found", "line account not found"));
            };
            if !acct.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("line account '{}' is inactive", acct.name),
                ));
            }
            Some(acct.id)
        } else {
            None
        };

        let rated_tax_destination = line
            .tax_rate_id
            .and_then(|tid| tax_cache.get(&tid).map(|t| t.destination));

        posting_lines.push(BillPostingLine {
            bill_line_id: line.id,
            description: line.description.clone(),
            quantity: line.quantity,
            amount_cents: comp.amount,
            tax_amount_cents: comp.tax_amount,
            rated_tax_destination,
            debit_account_id,
            item_id: line.item_id,
            disposition: resolved_disposition,
            segment: line.segment_id.map(|seg_id| (segment_info[&seg_id].0, seg_id)),
        });

        line_updates.push(BillLinePostUpdate {
            id: line.id,
            amount_cents: comp.amount,
            tax_rate_millipercent_snapshot: comp.tax_rate_millipercent_snapshot,
            tax_amount_cents: comp.tax_amount,
        });
    }

    // Validate configured AP account (never silently created).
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

    // Assign gapless bill number (locked FOR UPDATE) if not already set.
    let bill_number = match before.bill_number {
        Some(existing) => existing,
        None => bills::next_bill_number(&mut cx.tx, cx.company_id, cx.now)
            .await
            .map_err(write_err)?,
    };

    let built = bill::build_posting_entry(&BillPostingInput {
        bill_number: &bill_number,
        vendor_name: &contact.name,
        contact_id: before.contact_id,
        issue_date: before.issue_date,
        ledger_start_date,
        accounting_basis: company_settings.default_basis,
        tax_cents: computed.tax,
        total_cents: computed.total,
        lines: &posting_lines,
        accounts: BillPostingAccounts {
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
            segments: l
                .segments
                .iter()
                .map(|&(segment_type_id, segment_id)| journal_cmd::LineSegmentInput {
                    segment_type_id,
                    segment_id,
                })
                .collect(),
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

    // Write stock receipts through the #119 inventory movement ledger.
    let mut recorded_movements = Vec::with_capacity(built.inventory_receipts.len());
    for receipt in &built.inventory_receipts {
        let mv = inventory::insert_movement(
            &mut cx.tx,
            cx.company_id,
            NewInventoryMovement {
                item_id: receipt.item_id,
                occurred_on: posted_je.entry_date,
                quantity: receipt.quantity,
                value_cents: receipt.value_cents,
                unit_cost_snapshot: receipt.unit_cost_snapshot,
                source_type: MovementSourceType::BillLine,
                source_id: Some(receipt.bill_line_id),
                journal_entry_id: Some(posted_je.id),
                segment_id: receipt.segment_id,
                provisional: false,
                reversal_of_id: None,
            },
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to record inventory movement: {e:?}")))?;
        recorded_movements.push(serde_json::to_value(&mv).map_err(|e| CommandError::Internal(e.into()))?);
    }

    // Persist recalculated line amounts & rate snapshots while bill is still draft.
    bills::update_lines_for_posting(&mut cx.tx, &line_updates, cx.now)
        .await
        .map_err(write_err)?;

    let posted = bills::mark_posted(
        &mut cx.tx,
        before.id,
        PostBillUpdate {
            bill_number: &bill_number,
            subtotal_cents: computed.subtotal,
            tax_cents: computed.tax,
            total_cents: computed.total,
            balance_due_cents: computed.balance_due,
            journal_entry_id: posted_je.id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("bill_not_draft", "bill is no longer a draft", Map::new()))?;

    let stored_lines = bills::list_lines(&mut cx.tx, posted.id).await?;
    let detail = serde_json::to_value(SerializedBillDetail {
        bill: serialize_bill(posted.clone(), contact.name, false),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_lookup))
            .collect(),
    })
    .map_err(|e| CommandError::Internal(e.into()))?;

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
            "segments": l.segments.iter().map(|(st, s)| json!({
                "segment_type_id": st,
                "segment_id": s,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });

    // Omit `external_id` when None rather than emitting null (matching
    // `zero_amount_and_null_external_id_spec.rb`).
    let mut payload = json!({
        "bill_id": posted.id,
        "bill_number": posted.bill_number,
        "vendor_invoice_number": posted.vendor_invoice_number,
        "contact_id": posted.contact_id,
        "journal_entry_id": posted_je.id,
        "entry_date": posted_je.entry_date,
        "total_cents": posted.total_cents,
        "balance_due_cents": posted.balance_due_cents,
    });
    if let Some(ref ext_id) = posted.external_id {
        payload["external_id"] = json!(ext_id);
    }
    cx.emit("bill.posted", Some(posted.id), payload).await?;

    // SEAM: outbound webhook `books.bill.posted` is out of scope for VisiBooks core.

    Ok(PostedBillOutcome {
        bill: posted,
        detail,
        journal_entry: je_summary,
        inventory_movements: recorded_movements,
    })
}

async fn post(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = post_bill_in_tx(cx, input.id).await?;
    Ok(json!({
        "bill": outcome.detail,
        "journal_entry": outcome.journal_entry,
        "inventory_movements": outcome.inventory_movements,
        "would_credit_ap_minor": outcome.bill.total_cents,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkPostInput {
    bill_ids: Vec<Uuid>,
}

async fn bulk_post(cx: &mut Cx<'_>, input: BulkPostInput) -> Result<Value, CommandError> {
    if input.bill_ids.is_empty() {
        return Err(CommandError::Invalid(
            "bill_ids must contain at least one bill id".into(),
        ));
    }
    if input.bill_ids.len() > MAX_BULK_POST_IDS {
        return Err(CommandError::Invalid(format!(
            "bill_ids cannot exceed {MAX_BULK_POST_IDS} bills per batch"
        )));
    }

    // Deduplicate while preserving caller order.
    let mut seen = HashSet::with_capacity(input.bill_ids.len());
    let mut unique_ids = Vec::with_capacity(input.bill_ids.len());
    for id in input.bill_ids {
        if seen.insert(id) {
            unique_ids.push(id);
        }
    }

    let mut posted_ids = Vec::new();
    let mut failures = Vec::new();

    for bill_id in unique_ids {
        match cx
            .in_savepoint("bulk_post_bill", |cx| Box::pin(post_bill_in_tx(cx, bill_id)))
            .await
        {
            Ok(outcome) => {
                posted_ids.push(outcome.bill.id);
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => {
                let (bill_number, status) = match bills::get_by_id(&mut cx.tx, bill_id).await? {
                    Some(found) => (found.bill.bill_number, found.bill.status.as_str().to_owned()),
                    None => (None, "missing".to_owned()),
                };
                failures.push(json!({
                    "bill_id": bill_id,
                    "bill_number": bill_number,
                    "status": status,
                    "code": err.code(),
                    "errors": [err.to_string()],
                }));
            }
        }
    }

    Ok(json!({
        "posted": posted_ids.len(),
        "failed": failures.len(),
        "posted_bill_ids": posted_ids,
        "failures": failures,
    }))
}

// ── Voiding (#87) ─────────────────────────────────────────────────────────────

pub(crate) struct VoidedBillOutcome {
    pub(crate) bill: Bill,
    pub(crate) detail: Value,
    pub(crate) reversal_entry_id: Option<Uuid>,
    pub(crate) reversed_movement_count: usize,
}

pub(crate) async fn void_bill_in_tx(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<VoidedBillOutcome, CommandError> {
    let before = bills::get_for_update(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if before.status != BillStatus::Posted {
        return Err(CommandError::conflict_with(
            "bill_not_posted",
            format!("only posted bills can be voided (current status: {})", before.status),
            Map::new(),
        ));
    }

    // Active vendor payment (#88) and debit-note (#90) applications are queried directly.
    let apps = bills::active_applications(&mut cx.tx, before.id).await?;
    if apps.has_payment_applications {
        return Err(CommandError::refused(
            "bill_has_payments",
            "bill has payments applied; unapply payments first",
        ));
    }
    if apps.has_debit_note_applications {
        return Err(CommandError::refused(
            "bill_has_debit_notes",
            "bill has debit notes applied; unapply debit notes first",
        ));
    }
    if before.amount_paid_cents.is_positive() {
        return Err(CommandError::refused(
            "bill_has_payments",
            "bill has payments applied; unapply payments first",
        ));
    }

    let void_date = cx.now.date_naive();
    let mut reversal_entry_id = None;
    let mut reversed_movement_count = 0usize;

    let lines = bills::list_lines(&mut cx.tx, before.id).await?;
    let line_ids: Vec<Uuid> = lines.iter().map(|l| l.id).collect();
    let unreversed_before = bills::unreversed_movements_for_bill_lines(&mut cx.tx, &line_ids)
        .await?
        .len();

    if let Some(je_id) = before.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
        && je.status == EntryStatus::Posted
        && je.reversed_by_id.is_none()
    {
        let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
            .await?
            .ok_or(CommandError::NotFound("period"))?;

        if orig_period.status.accepts_edits() {
            // Original period is still open: reverse in place on original date.
            // `reverse_entry_in_tx` invokes `apply_reversal_side_effects`, which
            // reverses inventory movements linked to `je.id`.
            let (_updated_orig, reversal) = journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
            reversal_entry_id = Some(reversal.id);
        } else {
            // Original period is closed: void-reverse into today's open period.
            // Refuse clearly with `period_closed` if today precedes ledger start
            // or today's covering period is closed.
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

    // Reverse any remaining unreversed bill_line inventory movements (e.g. from
    // imported bills whose movements lacked `journal_entry_id`). Already-reversed
    // movements are excluded so this is strictly idempotent.
    let remaining = bills::unreversed_movements_for_bill_lines(&mut cx.tx, &line_ids).await?;
    let reversed_by_je = unreversed_before.saturating_sub(remaining.len());
    reversed_movement_count += reversed_by_je;

    if !remaining.is_empty() {
        let item_ids: Vec<Uuid> = remaining.iter().map(|m| m.item_id).collect();
        inventory::lock_items(&mut cx.tx, &item_ids).await?;
        let to_reverse = bills::unreversed_movements_for_bill_lines(&mut cx.tx, &line_ids).await?;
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

    let voided = bills::mark_void(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("bill_not_posted", "bill is no longer posted", Map::new()))?;

    let contact_name = contacts::get_by_id(&mut cx.tx, voided.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = serde_json::to_value(SerializedBillDetail {
        bill: serialize_bill(voided.clone(), contact_name, false),
        lines: lines.into_iter().map(|l| serialize_line(l, &rate_lookup)).collect(),
    })
    .map_err(|e| CommandError::Internal(e.into()))?;

    let mut payload = json!({
        "bill_id": voided.id,
        "bill_number": voided.bill_number,
        "vendor_invoice_number": voided.vendor_invoice_number,
        "contact_id": voided.contact_id,
        "journal_entry_id": voided.journal_entry_id,
        "reversal_entry_id": reversal_entry_id,
        "reversed_movement_count": reversed_movement_count,
        "voided_at": voided.voided_at,
    });
    if let Some(ref ext_id) = voided.external_id {
        payload["external_id"] = json!(ext_id);
    }
    cx.emit("bill.voided", Some(voided.id), payload).await?;

    // SEAM: outbound webhook `books.bill.voided` is out of scope for VisiBooks core;
    // payment authorization cancellation, inbox document reset, and commitment
    // allocation release belong to Payvy (AP workflow).

    Ok(VoidedBillOutcome {
        bill: voided,
        detail,
        reversal_entry_id,
        reversed_movement_count,
    })
}

async fn void(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = void_bill_in_tx(cx, input.id).await?;
    Ok(json!({
        "bill": outcome.detail,
        "reversal_entry_id": outcome.reversal_entry_id,
        "reversed_movement_count": outcome.reversed_movement_count,
    }))
}
