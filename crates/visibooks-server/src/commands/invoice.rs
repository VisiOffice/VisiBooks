use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::DOWNLOAD_URL_TTL_SECS;
use visibooks_domain::invoice::{
    self, InvoiceCalculationError, InvoiceLineCalcInput, InvoicePostingAccounts, InvoicePostingError,
    InvoicePostingInput, InvoicePostingLine, InvoiceStatus, InvoiceValidationError, MAX_EXTERNAL_CHARS,
    MAX_INVOICE_NUMBER_CHARS, MAX_NOTES_CHARS, Quantity,
};
use visibooks_domain::invoice_pdf::{self, InvoicePdfInput, InvoicePdfLine};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::mail::{
    self, EmailKind, InvoiceEmailConfig, InvoiceEmailInput, InvoiceEmailLine, InvoiceSendStatus, OutboxStatus,
};
use visibooks_domain::service::InvoiceLineOverrides;
use visibooks_domain::tax_rate::{self, TaxAccountDestination, TaxRateAccounts, TaxSide};
use visibooks_store::invoices::{
    self, Invoice, InvoiceFilter, InvoiceLine, InvoiceLinePostUpdate, InvoicePageFilter, NewDraftInvoice,
    NewInvoiceLine, PostInvoiceUpdate, UpdateDraftInvoice, WriteError,
};
use visibooks_store::mail::{self as mail_store, CapAttempt, NewOutboxEntry, QueuedOutboxEntry};
use visibooks_store::{
    access, accounts, contacts, journal, payments, periods, reminders as store_rem, segments, services, settings,
    tax_rates,
};

use super::journal as journal_cmd;
use super::period as period_cmd;
use super::reminder as reminder_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::mailer::{MailAttachment, OutboundEmail};
use crate::storage::SignedDownloadRequest;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "invoice.list" => list(cx, parse(input)?).await,
        "invoice.get" => get(cx, parse(input)?).await,
        "invoice.create" => create(cx, parse(input)?).await,
        "invoice.update" => update(cx, parse(input)?).await,
        "invoice.delete" => delete(cx, parse(input)?).await,
        "invoice.post" => post(cx, parse(input)?).await,
        "invoice.void" => void(cx, parse(input)?).await,
        "invoice.pdf" => pdf(cx, parse(input)?).await,
        "invoice.send" => send(cx, parse(input)?).await,
        "invoice.pause_reminders" => pause_reminders(cx, parse(input)?).await,
        "invoice.resume_reminders" => resume_reminders(cx, parse(input)?).await,
        "invoice.set_reminder_policy" => set_reminder_policy(cx, parse(input)?).await,
        "invoice.send_reminder" => send_reminder(cx, parse(input)?).await,
        "invoice.list_page" => list_page(cx, parse(input)?).await,
        "invoice.get_by_external_id" => get_by_external_id(cx, parse(input)?).await,
        "invoice.add_line" => add_line(cx, parse(input)?).await,
        "invoice.update_line" => update_line(cx, parse(input)?).await,
        "invoice.delete_line" => delete_line(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: InvoiceValidationError) -> CommandError {
    CommandError::Invalid(e.to_string())
}

fn calc_err(e: InvoiceCalculationError) -> CommandError {
    match e {
        InvoiceCalculationError::NegativeDiscount
        | InvoiceCalculationError::NegativeAmountPaid
        | InvoiceCalculationError::Tax(_) => CommandError::Invalid(e.to_string()),
        InvoiceCalculationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateInvoiceNumber => CommandError::refused(
            "duplicate_invoice_number",
            "an invoice with this invoice_number already exists in this company",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "an invoice with this source and external_id already exists in this company",
        ),
        WriteError::DuplicatePaymentToken => CommandError::refused(
            "duplicate_payment_token",
            "an invoice with this payment_token already exists",
        ),
        WriteError::DuplicateLineExternalId => CommandError::refused(
            "duplicate_line_external_id",
            "two lines on this invoice share the same source and external_id",
        ),
        WriteError::ImmutableInvoice => {
            CommandError::conflict_with("invoice_not_draft", "only draft invoices can be modified", Map::new())
        }
        WriteError::Db(err) => CommandError::Internal(err),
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
struct SerializedInvoice {
    id: Uuid,
    invoice_number: Option<String>,
    status: InvoiceStatus,
    contact_id: Uuid,
    contact_name: String,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: String,
    default_tax_rate_id: Option<Uuid>,
    subtotal_cents: Cents,
    discount_cents: Cents,
    tax_cents: Cents,
    total_cents: Cents,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
    journal_entry_id: Option<Uuid>,
    gl_recorded: bool,
    posted_at: Option<DateTime<Utc>>,
    voided_at: Option<DateTime<Utc>>,
    last_sent_at: Option<DateTime<Utc>>,
    payment_token: Option<String>,
    notes: Option<String>,
    reminder_policy_id: Option<Uuid>,
    reminders_paused: bool,
    next_reminder_date: Option<NaiveDate>,
    source: Option<String>,
    external_id: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_send_status: Option<InvoiceSendStatus>,
    last_send_error: Option<String>,
}

#[derive(Serialize)]
struct SerializedInvoiceLine {
    id: Uuid,
    position: i32,
    description: String,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_rate_label: Option<String>,
    tax_amount_cents: Cents,
    service_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

#[derive(Serialize)]
struct SerializedInvoiceDetail {
    #[serde(flatten)]
    invoice: SerializedInvoice,
    lines: Vec<SerializedInvoiceLine>,
    invoice_reminders: Vec<reminder_cmd::SerializedInvoiceReminder>,
}

fn serialize_invoice(inv: Invoice, contact_name: String, next_reminder_date: Option<NaiveDate>) -> SerializedInvoice {
    let gl_recorded = inv.journal_entry_id.is_some();
    SerializedInvoice {
        id: inv.id,
        invoice_number: inv.invoice_number,
        status: inv.status,
        contact_id: inv.contact_id,
        contact_name,
        issue_date: inv.issue_date,
        due_date: inv.due_date,
        currency: inv.currency,
        default_tax_rate_id: inv.default_tax_rate_id,
        subtotal_cents: inv.subtotal_cents,
        discount_cents: inv.discount_cents,
        tax_cents: inv.tax_cents,
        total_cents: inv.total_cents,
        amount_paid_cents: inv.amount_paid_cents,
        balance_due_cents: inv.balance_due_cents,
        journal_entry_id: inv.journal_entry_id,
        gl_recorded,
        posted_at: inv.posted_at,
        voided_at: inv.voided_at,
        last_sent_at: inv.last_sent_at,
        payment_token: inv.payment_token,
        notes: inv.notes,
        reminder_policy_id: inv.reminder_policy_id,
        reminders_paused: inv.reminders_paused,
        next_reminder_date,
        source: inv.source,
        external_id: inv.external_id,
        created_at: inv.created_at,
        updated_at: inv.updated_at,
        last_send_status: inv.last_send_status,
        last_send_error: inv.last_send_error,
    }
}

async fn build_invoice_detail(
    cx: &mut Cx<'_>,
    inv: Invoice,
    contact_name: String,
    lines: Vec<InvoiceLine>,
    rate_lookup: &HashMap<Uuid, i32>,
) -> Result<SerializedInvoiceDetail, CommandError> {
    let reminders = store_rem::list_reminders_for_invoice(&mut cx.tx, inv.id).await?;
    let next_reminder_date = reminders
        .iter()
        .filter(|r| r.reminder.status.is_pending())
        .map(|r| r.reminder.scheduled_date)
        .min();
    Ok(SerializedInvoiceDetail {
        invoice: serialize_invoice(inv, contact_name, next_reminder_date),
        lines: lines.into_iter().map(|l| serialize_line(l, rate_lookup)).collect(),
        invoice_reminders: reminders.into_iter().map(reminder_cmd::serialize_reminder).collect(),
    })
}

async fn ensure_reminder_policy(cx: &mut Cx<'_>, policy_id: Uuid) -> Result<(), CommandError> {
    let found = store_rem::get_policy_by_id(&mut cx.tx, policy_id).await?;
    if found.is_none() {
        return Err(CommandError::refused(
            "reminder_policy_not_found",
            "reminder policy not found",
        ));
    }
    Ok(())
}

fn serialize_line(line: InvoiceLine, rate_lookup: &HashMap<Uuid, i32>) -> SerializedInvoiceLine {
    let label_rate = line
        .tax_rate_millipercent_snapshot
        .or_else(|| line.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()));
    SerializedInvoiceLine {
        id: line.id,
        position: line.position,
        description: line.description,
        quantity: line.quantity,
        unit_price_cents: line.unit_price_cents,
        amount_cents: line.amount_cents,
        tax_rate_id: line.tax_rate_id,
        tax_rate_millipercent_snapshot: line.tax_rate_millipercent_snapshot,
        tax_rate_label: invoice::format_tax_rate_label(label_rate),
        tax_amount_cents: line.tax_amount_cents,
        service_id: line.service_id,
        revenue_account_id: line.revenue_account_id,
        segment_id: line.segment_id,
        source: line.source,
        external_id: line.external_id,
    }
}

async fn load_tax_rates_for_lines(cx: &mut Cx<'_>, lines: &[InvoiceLine]) -> Result<HashMap<Uuid, i32>, CommandError> {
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

async fn ensure_sales_tax_rate(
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
    if !rate.kind.charged_on_sales() {
        return Err(CommandError::refused(
            "tax_rate_not_for_sales",
            format!("tax rate '{}' is charged on purchases only", rate.name),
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<InvoiceStatus>,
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

    let rows = invoices::list(
        &mut cx.tx,
        InvoiceFilter {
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

    let invoice_ids: Vec<Uuid> = rows.iter().map(|r| r.invoice.id).collect();
    let next_dates = store_rem::next_pending_reminder_dates(&mut cx.tx, &invoice_ids).await?;

    let mut total_cents = Cents::ZERO;
    let mut balance_due_cents = Cents::ZERO;
    let mut without_ledger_entry = 0usize;
    let mut serialized = Vec::with_capacity(rows.len());

    for row in rows {
        total_cents = total_cents
            .checked_add(row.invoice.total_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "invoice totals overflowed"))?;
        balance_due_cents = balance_due_cents
            .checked_add(row.invoice.balance_due_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "invoice balance totals overflowed"))?;
        if row.invoice.journal_entry_id.is_none() {
            without_ledger_entry += 1;
        }
        let next_date = next_dates.get(&row.invoice.id).copied();
        serialized.push(serialize_invoice(row.invoice, row.contact_name, next_date));
    }

    Ok(json!({
        "count": serialized.len(),
        "totals": {
            "total_cents": total_cents,
            "balance_due_cents": balance_due_cents,
            "without_ledger_entry": without_ledger_entry,
        },
        "invoices": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let found = invoices::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let lines = invoices::list_lines(&mut cx.tx, found.invoice.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = build_invoice_detail(cx, found.invoice, found.contact_name, lines, &rate_lookup).await?;
    Ok(json!({ "invoice": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    description: String,
    quantity: Option<String>,
    unit_price_cents: Option<Cents>,
    position: Option<i32>,
    service_id: Option<Uuid>,
    tax_rate_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

struct PreparedLine {
    position: i32,
    description: String,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_amount_cents: Cents,
    service_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

#[derive(Default)]
struct ExistingRefs {
    services: HashSet<Uuid>,
    tax_rates: HashSet<Uuid>,
    accounts: HashSet<Uuid>,
    segments: HashSet<Uuid>,
}

impl ExistingRefs {
    fn from_lines(lines: &[InvoiceLine]) -> Self {
        let mut refs = Self::default();
        for l in lines {
            if let Some(id) = l.service_id {
                refs.services.insert(id);
            }
            if let Some(id) = l.tax_rate_id {
                refs.tax_rates.insert(id);
            }
            if let Some(id) = l.revenue_account_id {
                refs.accounts.insert(id);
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
    default_tax_rate_id: Option<Uuid>,
    discount_cents: Cents,
    existing_refs: &ExistingRefs,
    rate_cache: &mut HashMap<Uuid, i32>,
) -> Result<(Vec<PreparedLine>, invoice::ComputedInvoiceTotals), CommandError> {
    struct IntermediateLine {
        position: i32,
        description: String,
        quantity: Quantity,
        unit_price_cents: Cents,
        tax_rate_id: Option<Uuid>,
        tax_rate_millipercent: Option<i32>,
        service_id: Option<Uuid>,
        revenue_account_id: Option<Uuid>,
        segment_id: Option<Uuid>,
        source: Option<String>,
        external_id: Option<String>,
    }

    let mut intermediate = Vec::with_capacity(raw_lines.len());
    let mut calc_inputs = Vec::with_capacity(raw_lines.len());
    let mut service_cache: HashMap<Uuid, visibooks_domain::service::ServiceLineDefaults> = HashMap::new();
    let mut validated_accounts: HashSet<Uuid> = HashSet::new();
    let mut validated_segments: HashSet<Uuid> = HashSet::new();

    for (idx, line) in raw_lines.into_iter().enumerate() {
        let line_no = idx + 1;
        let description = invoice::normalize_description(&line.description)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?
            .to_owned();
        let quantity = match line.quantity {
            Some(ref raw) => raw
                .parse::<Quantity>()
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?,
            None => Quantity::ONE,
        };
        let position = match line.position {
            Some(p) => {
                invoice::validate_position(p).map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?
            }
            None => i32::try_from(idx).map_err(|_| CommandError::Invalid("too many invoice lines".into()))?,
        };
        let source = invoice::normalize_optional_text(line.source.as_deref(), "source", MAX_EXTERNAL_CHARS)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let external_id =
            invoice::normalize_optional_text(line.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;

        let service_defaults = if let Some(sid) = line.service_id {
            if let Some(&defaults) = service_cache.get(&sid) {
                Some(defaults)
            } else {
                let Some(svc) = services::get_by_id(&mut cx.tx, sid).await? else {
                    return Err(CommandError::refused(
                        "service_not_found",
                        format!("line {line_no}: service not found"),
                    ));
                };
                if svc.archived_at.is_some() && !existing_refs.services.contains(&sid) {
                    return Err(CommandError::refused(
                        "service_archived",
                        format!("line {line_no}: service '{}' is archived", svc.name),
                    ));
                }
                let defaults = svc.line_defaults();
                service_cache.insert(sid, defaults);
                Some(defaults)
            }
        } else {
            None
        };

        let resolved = invoice::resolve_line_fields(
            InvoiceLineOverrides {
                unit_price: line.unit_price_cents,
                revenue_account_id: line.revenue_account_id,
                tax_rate_id: line.tax_rate_id,
            },
            service_defaults.as_ref(),
            default_tax_rate_id,
        );

        let Some(unit_price_cents) = resolved.unit_price else {
            return Err(CommandError::Invalid(format!(
                "line {line_no}: unit_price_cents is required when no service default unit price is set"
            )));
        };

        if let Some(acct_id) = resolved.revenue_account_id
            && !validated_accounts.contains(&acct_id)
        {
            let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
                return Err(CommandError::refused(
                    "account_not_found",
                    format!("line {line_no}: revenue account not found"),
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

        if let Some(seg_id) = line.segment_id
            && !validated_segments.contains(&seg_id)
        {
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
            validated_segments.insert(seg_id);
        }

        let tax_rate_millipercent = match resolved.tax_rate_id {
            Some(tid) => {
                let allow_archived = existing_refs.tax_rates.contains(&tid);
                Some(ensure_sales_tax_rate(cx, tid, allow_archived, rate_cache).await?)
            }
            None => None,
        };

        calc_inputs.push(InvoiceLineCalcInput {
            quantity,
            unit_price: unit_price_cents,
            tax_rate_millipercent,
        });

        intermediate.push(IntermediateLine {
            position,
            description,
            quantity,
            unit_price_cents,
            tax_rate_id: resolved.tax_rate_id,
            tax_rate_millipercent,
            service_id: line.service_id,
            revenue_account_id: resolved.revenue_account_id,
            segment_id: line.segment_id,
            source,
            external_id,
        });
    }

    let totals =
        invoice::calculate_totals(&calc_inputs, discount_cents, Cents::ZERO, InvoiceStatus::Draft).map_err(calc_err)?;

    let mut prepared = Vec::with_capacity(intermediate.len());
    for (item, computed) in intermediate.into_iter().zip(totals.lines.iter()) {
        let _ = item.tax_rate_millipercent;
        prepared.push(PreparedLine {
            position: item.position,
            description: item.description,
            quantity: item.quantity,
            unit_price_cents: item.unit_price_cents,
            amount_cents: computed.amount,
            tax_rate_id: item.tax_rate_id,
            tax_amount_cents: computed.tax_amount,
            service_id: item.service_id,
            revenue_account_id: item.revenue_account_id,
            segment_id: item.segment_id,
            source: item.source,
            external_id: item.external_id,
        });
    }

    Ok((prepared, totals))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    contact_id: Uuid,
    invoice_number: Option<String>,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: Option<String>,
    default_tax_rate_id: Option<Uuid>,
    #[serde(default)]
    discount_cents: Cents,
    notes: Option<String>,
    reminder_policy_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let invoice_number = invoice::normalize_optional_text(
        input.invoice_number.as_deref(),
        "invoice_number",
        MAX_INVOICE_NUMBER_CHARS,
    )
    .map_err(validation_err)?;
    let currency = invoice::normalize_currency(input.currency.as_deref()).map_err(validation_err)?;
    let discount_cents = invoice::validate_discount(input.discount_cents).map_err(validation_err)?;
    let notes =
        invoice::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?;
    let source = invoice::normalize_optional_text(input.source.as_deref(), "source", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;
    let external_id = invoice::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    let contact_name = ensure_contact(cx, input.contact_id, false).await?;
    if let Some(pid) = input.reminder_policy_id {
        ensure_reminder_policy(cx, pid).await?;
    }
    let mut rate_cache = HashMap::new();
    if let Some(tid) = input.default_tax_rate_id {
        ensure_sales_tax_rate(cx, tid, false, &mut rate_cache).await?;
    }

    let existing_refs = ExistingRefs::default();
    let (prepared_lines, totals) = resolve_and_compute_lines(
        cx,
        input.lines,
        input.default_tax_rate_id,
        discount_cents,
        &existing_refs,
        &mut rate_cache,
    )
    .await?;

    let new_lines: Vec<NewInvoiceLine<'_>> = prepared_lines
        .iter()
        .map(|l| NewInvoiceLine {
            position: l.position,
            description: &l.description,
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
            tax_rate_id: l.tax_rate_id,
            tax_amount_cents: l.tax_amount_cents,
            service_id: l.service_id,
            revenue_account_id: l.revenue_account_id,
            segment_id: l.segment_id,
            source: l.source.as_deref(),
            external_id: l.external_id.as_deref(),
        })
        .collect();

    let (created, stored_lines) = invoices::create_draft(
        &mut cx.tx,
        cx.company_id,
        NewDraftInvoice {
            contact_id: input.contact_id,
            invoice_number: invoice_number.as_deref(),
            issue_date: input.issue_date,
            due_date: input.due_date,
            currency: &currency,
            default_tax_rate_id: input.default_tax_rate_id,
            subtotal_cents: totals.subtotal,
            discount_cents: totals.discount,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_due_cents: totals.balance_due,
            notes: notes.as_deref(),
            reminder_policy_id: input.reminder_policy_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        &new_lines,
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let detail = build_invoice_detail(cx, created.clone(), contact_name, stored_lines, &rate_cache).await?;

    // Outbound `books.invoice.created` webhooks are dispatched post-commit from
    // this committed `invoice.created` event row (`webhook_worker`).
    cx.emit(
        "invoice.created",
        Some(created.id),
        json!({
            "invoice_id": created.id,
            "contact_id": created.contact_id,
            "invoice_number": created.invoice_number,
            "total_cents": created.total_cents,
            "line_count": detail.lines.len(),
            "source": created.source,
            "external_id": created.external_id,
        }),
    )
    .await?;

    Ok(json!({ "invoice": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    invoice_number: Option<Option<String>>,
    issue_date: Option<NaiveDate>,
    due_date: Option<NaiveDate>,
    currency: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_tax_rate_id: Option<Option<Uuid>>,
    discount_cents: Option<Cents>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    reminder_policy_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
    lines: Option<Vec<LineInput>>,
}

#[derive(PartialEq, Eq)]
struct LineComparable {
    position: i32,
    description: String,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_amount_cents: Cents,
    service_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

fn comparable_from_stored(l: &InvoiceLine) -> LineComparable {
    LineComparable {
        position: l.position,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_amount_cents: l.tax_amount_cents,
        service_id: l.service_id,
        revenue_account_id: l.revenue_account_id,
        segment_id: l.segment_id,
        source: l.source.clone(),
        external_id: l.external_id.clone(),
    }
}

fn comparable_from_prepared(l: &PreparedLine) -> LineComparable {
    LineComparable {
        position: l.position,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_amount_cents: l.tax_amount_cents,
        service_id: l.service_id,
        revenue_account_id: l.revenue_account_id,
        segment_id: l.segment_id,
        source: l.source.clone(),
        external_id: l.external_id.clone(),
    }
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            format!(
                "only draft invoices can be modified (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    let existing_lines = invoices::list_lines(&mut cx.tx, before.id).await?;
    let existing_refs = ExistingRefs::from_lines(&existing_lines);

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let contact_name = ensure_contact(cx, contact_id, contact_id == before.contact_id).await?;

    let invoice_number = match input.invoice_number {
        Some(raw) => invoice::normalize_optional_text(raw.as_deref(), "invoice_number", MAX_INVOICE_NUMBER_CHARS)
            .map_err(validation_err)?,
        None => before.invoice_number.clone(),
    };
    let issue_date = input.issue_date.unwrap_or(before.issue_date);
    let due_date = input.due_date.unwrap_or(before.due_date);
    let currency = match input.currency {
        Some(ref raw) => invoice::normalize_currency(Some(raw)).map_err(validation_err)?,
        None => before.currency.clone(),
    };
    let default_tax_rate_id = input.default_tax_rate_id.unwrap_or(before.default_tax_rate_id);
    let discount_cents = match input.discount_cents {
        Some(d) => invoice::validate_discount(d).map_err(validation_err)?,
        None => before.discount_cents,
    };
    let notes = match input.notes {
        Some(raw) => {
            invoice::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(validation_err)?
        }
        None => before.notes.clone(),
    };
    let reminder_policy_id = input.reminder_policy_id.unwrap_or(before.reminder_policy_id);
    if let Some(pid) = reminder_policy_id
        && reminder_policy_id != before.reminder_policy_id
    {
        ensure_reminder_policy(cx, pid).await?;
    }
    let source = match input.source {
        Some(raw) => {
            invoice::normalize_optional_text(raw.as_deref(), "source", MAX_EXTERNAL_CHARS).map_err(validation_err)?
        }
        None => before.source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => invoice::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    let mut rate_cache = HashMap::new();
    if let Some(tid) = default_tax_rate_id {
        let unchanged = default_tax_rate_id == before.default_tax_rate_id;
        ensure_sales_tax_rate(cx, tid, unchanged, &mut rate_cache).await?;
    }

    let (prepared_lines, totals, lines_changed) = match input.lines {
        Some(raw_lines) => {
            let (mut prepared, totals) = resolve_and_compute_lines(
                cx,
                raw_lines,
                default_tax_rate_id,
                discount_cents,
                &existing_refs,
                &mut rate_cache,
            )
            .await?;
            prepared.sort_by_key(|l| l.position);

            let before_comp: Vec<LineComparable> = existing_lines.iter().map(comparable_from_stored).collect();
            let after_comp: Vec<LineComparable> = prepared.iter().map(comparable_from_prepared).collect();
            let changed = before_comp != after_comp;
            (Some(prepared), totals, changed)
        }
        None => {
            // Recompute totals from existing lines using their current rates
            // (so updating discount_cents always keeps total & balance_due exact).
            let mut calc_inputs = Vec::with_capacity(existing_lines.len());
            for line in &existing_lines {
                let rate = match line.tax_rate_id {
                    Some(tid) => Some(ensure_sales_tax_rate(cx, tid, true, &mut rate_cache).await?),
                    None => None,
                };
                calc_inputs.push(InvoiceLineCalcInput {
                    quantity: line.quantity,
                    unit_price: line.unit_price_cents,
                    tax_rate_millipercent: rate,
                });
            }
            let totals = invoice::calculate_totals(&calc_inputs, discount_cents, Cents::ZERO, InvoiceStatus::Draft)
                .map_err(calc_err)?;

            // If any existing line's computed amount/tax drifted (e.g. an active
            // tax rate was edited since draft creation), rewrite lines too.
            let line_amounts_drifted = existing_lines
                .iter()
                .zip(totals.lines.iter())
                .any(|(l, c)| l.amount_cents != c.amount || l.tax_amount_cents != c.tax_amount);

            if line_amounts_drifted {
                let refreshed: Vec<PreparedLine> = existing_lines
                    .iter()
                    .zip(totals.lines.iter())
                    .map(|(l, c)| PreparedLine {
                        position: l.position,
                        description: l.description.clone(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: c.amount,
                        tax_rate_id: l.tax_rate_id,
                        tax_amount_cents: c.tax_amount,
                        service_id: l.service_id,
                        revenue_account_id: l.revenue_account_id,
                        segment_id: l.segment_id,
                        source: l.source.clone(),
                        external_id: l.external_id.clone(),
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
    record_change(&mut changes, "invoice_number", &before.invoice_number, &invoice_number);
    record_change(&mut changes, "issue_date", &before.issue_date, &issue_date);
    record_change(&mut changes, "due_date", &before.due_date, &due_date);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(
        &mut changes,
        "default_tax_rate_id",
        &before.default_tax_rate_id,
        &default_tax_rate_id,
    );
    record_change(&mut changes, "subtotal_cents", &before.subtotal_cents, &totals.subtotal);
    record_change(&mut changes, "discount_cents", &before.discount_cents, &totals.discount);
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
        "reminder_policy_id",
        &before.reminder_policy_id,
        &reminder_policy_id,
    );
    record_change(&mut changes, "source", &before.source, &source);
    record_change(&mut changes, "external_id", &before.external_id, &external_id);
    if lines_changed {
        let new_count = prepared_lines.as_ref().map_or(existing_lines.len(), Vec::len);
        changes.insert(
            "lines".to_owned(),
            json!({ "from_count": existing_lines.len(), "to_count": new_count }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("invoice.update"));
    }

    let replacement_refs: Option<Vec<NewInvoiceLine<'_>>> = prepared_lines.as_ref().map(|pl| {
        pl.iter()
            .map(|l| NewInvoiceLine {
                position: l.position,
                description: &l.description,
                quantity: l.quantity,
                unit_price_cents: l.unit_price_cents,
                amount_cents: l.amount_cents,
                tax_rate_id: l.tax_rate_id,
                tax_amount_cents: l.tax_amount_cents,
                service_id: l.service_id,
                revenue_account_id: l.revenue_account_id,
                segment_id: l.segment_id,
                source: l.source.as_deref(),
                external_id: l.external_id.as_deref(),
            })
            .collect()
    });

    let (updated, stored_lines) = invoices::update_draft(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateDraftInvoice {
            contact_id,
            invoice_number: invoice_number.as_deref(),
            issue_date,
            due_date,
            currency: &currency,
            default_tax_rate_id,
            subtotal_cents: totals.subtotal,
            discount_cents: totals.discount,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_due_cents: totals.balance_due,
            notes: notes.as_deref(),
            reminder_policy_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        replacement_refs.as_deref(),
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("invoice_not_draft", "invoice is no longer a draft", Map::new()))?;

    let detail = build_invoice_detail(cx, updated.clone(), contact_name, stored_lines, &rate_cache).await?;

    cx.emit(
        "invoice.updated",
        Some(updated.id),
        json!({ "invoice_id": updated.id, "changes": changes }),
    )
    .await?;

    Ok(json!({ "invoice": detail }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            format!("only draft invoices can be deleted (current status: {})", before.status),
            Map::new(),
        ));
    }

    if !invoices::delete_draft(&mut cx.tx, before.id).await.map_err(write_err)? {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            "invoice is no longer a draft",
            Map::new(),
        ));
    }

    cx.emit(
        "invoice.deleted",
        Some(before.id),
        json!({
            "invoice_id": before.id,
            "contact_id": before.contact_id,
            "invoice_number": before.invoice_number,
            "total_cents": before.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "invoice_id": before.id,
    }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}

// ── Posting & voiding (#71) ───────────────────────────────────────────────────

fn posting_err(e: InvoicePostingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn new_payment_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("random bytes");
    hex::encode(bytes)
}

/// Result of [`post_invoice_in_tx`], shared by `invoice.post` and
/// `proposal.create` / `proposal.approve` (`invoice_post`).
pub(crate) struct PostedInvoiceOutcome {
    pub(crate) invoice: Invoice,
    pub(crate) detail: Value,
    pub(crate) journal_entry: Value,
    pub(crate) journal_entry_id: Uuid,
    pub(crate) auto_send: Option<Value>,
}

/// Posts a draft customer invoice in the caller's transaction:
/// locks the invoice row, recalculates totals (unless externally sourced),
/// snapshots line tax rates, assigns the next gapless sequence number if blank,
/// builds the balanced journal entry via [`invoice::build_posting_entry`],
/// resolves/creates the open period via
/// [`period_cmd::find_or_create_open_period_for_date`], posts the entry via
/// [`journal_cmd::create_and_post_entry_in_tx`], always issues a
/// `payment_token`, marks the invoice posted, and emits `invoice.posted`.
pub(crate) async fn post_invoice_in_tx(
    cx: &mut Cx<'_>,
    invoice_id: Uuid,
) -> Result<PostedInvoiceOutcome, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            format!("invoice is not a draft (current status: {})", before.status),
            Map::new(),
        ));
    }

    let existing_lines = invoices::list_lines(&mut cx.tx, before.id).await?;
    if existing_lines.is_empty() {
        return Err(posting_err(InvoicePostingError::EmptyInvoice));
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting invoices",
        ));
    };

    let contact = contacts::get_by_id(&mut cx.tx, before.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "contact not found"))?;

    // Resolve tax rates for snapshotting and per-rate collected account lookup.
    struct ResolvedTax {
        rate_millipercent: i32,
        collected_account_id: Option<Uuid>,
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
            let dest = tax_rate::tax_account_for(
                TaxRateAccounts {
                    kind: tr.kind,
                    recoverable: tr.recoverable,
                    collected_account_id: tr.collected_account_id,
                    reclaimable_account_id: tr.reclaimable_account_id,
                },
                TaxSide::Sales,
            )
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
            let collected_account_id = match dest {
                TaxAccountDestination::Account(id) => Some(id),
                TaxAccountDestination::DefaultTaxPayable | TaxAccountDestination::NonRecoverablePurchaseTax => None,
            };
            rate_lookup.insert(tid, tr.rate_millipercent);
            tax_cache.insert(
                tid,
                ResolvedTax {
                    rate_millipercent: tr.rate_millipercent,
                    collected_account_id,
                },
            );
        }
    }

    // Recalculate totals unless the invoice came from an external source (in
    // which case the source's stored totals are trusted verbatim).
    let is_external = before.source.is_some();
    let (subtotal_cents, tax_cents, total_cents, balance_due_cents, line_updates, line_amounts, line_taxes) =
        if is_external {
            let mut updates = Vec::with_capacity(existing_lines.len());
            let mut amounts = Vec::with_capacity(existing_lines.len());
            let mut taxes = Vec::with_capacity(existing_lines.len());
            for line in &existing_lines {
                let snapshot = line
                    .tax_rate_id
                    .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent))
                    .or(line.tax_rate_millipercent_snapshot);
                updates.push(InvoiceLinePostUpdate {
                    id: line.id,
                    amount_cents: line.amount_cents,
                    tax_rate_millipercent_snapshot: snapshot,
                    tax_amount_cents: line.tax_amount_cents,
                });
                amounts.push(line.amount_cents);
                taxes.push(line.tax_amount_cents);
            }
            (
                before.subtotal_cents,
                before.tax_cents,
                before.total_cents,
                before.balance_due_cents,
                updates,
                amounts,
                taxes,
            )
        } else {
            let calc_inputs: Vec<InvoiceLineCalcInput> = existing_lines
                .iter()
                .map(|line| InvoiceLineCalcInput {
                    quantity: line.quantity,
                    unit_price: line.unit_price_cents,
                    tax_rate_millipercent: line
                        .tax_rate_id
                        .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent)),
                })
                .collect();
            let computed = invoice::calculate_totals(
                &calc_inputs,
                before.discount_cents,
                before.amount_paid_cents,
                InvoiceStatus::Posted,
            )
            .map_err(calc_err)?;

            let mut updates = Vec::with_capacity(existing_lines.len());
            let mut amounts = Vec::with_capacity(existing_lines.len());
            let mut taxes = Vec::with_capacity(existing_lines.len());
            for (line, comp) in existing_lines.iter().zip(computed.lines.iter()) {
                let snapshot = line
                    .tax_rate_id
                    .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent));
                updates.push(InvoiceLinePostUpdate {
                    id: line.id,
                    amount_cents: comp.amount,
                    tax_rate_millipercent_snapshot: snapshot,
                    tax_amount_cents: comp.tax_amount,
                });
                amounts.push(comp.amount);
                taxes.push(comp.tax_amount);
            }
            (
                computed.subtotal,
                computed.tax,
                computed.total,
                computed.balance_due,
                updates,
                amounts,
                taxes,
            )
        };

    // Resolve optional segment -> (segment_type_id, segment_id) for each line.
    let mut segment_type_by_id: HashMap<Uuid, Uuid> = HashMap::new();
    for line in &existing_lines {
        if let Some(seg_id) = line.segment_id
            && !segment_type_by_id.contains_key(&seg_id)
        {
            let Some(seg) = segments::get_segment_by_id(&mut cx.tx, seg_id).await? else {
                return Err(CommandError::refused("segment_not_found", "segment not found"));
            };
            segment_type_by_id.insert(seg_id, seg.segment_type_id);
        }
    }

    // Assign sequential number (locked FOR UPDATE) only when blank.
    let invoice_number = match before.invoice_number {
        Some(existing) => existing,
        None => invoices::next_invoice_number(&mut cx.tx, cx.company_id, cx.now)
            .await
            .map_err(write_err)?,
    };

    let posting_lines: Vec<InvoicePostingLine> = existing_lines
        .iter()
        .enumerate()
        .map(|(idx, line)| InvoicePostingLine {
            description: line.description.clone(),
            amount_cents: line_amounts[idx],
            tax_amount_cents: line_taxes[idx],
            tax_collected_account_id: line
                .tax_rate_id
                .and_then(|tid| tax_cache.get(&tid).and_then(|t| t.collected_account_id)),
            revenue_account_id: line.revenue_account_id,
            segment: line.segment_id.map(|seg_id| (segment_type_by_id[&seg_id], seg_id)),
        })
        .collect();

    let built = invoice::build_posting_entry(&InvoicePostingInput {
        invoice_number: &invoice_number,
        customer_name: &contact.name,
        contact_id: before.contact_id,
        issue_date: before.issue_date,
        ledger_start_date,
        discount_cents: before.discount_cents,
        total_cents,
        fallback_tax_cents: if is_external { tax_cents } else { Cents::ZERO },
        lines: &posting_lines,
        accounts: InvoicePostingAccounts {
            ar_account_id: company_settings.ar_account_id,
            default_revenue_account_id: company_settings.default_revenue_account_id,
            tax_payable_account_id: company_settings.tax_payable_account_id,
            sales_discounts_account_id: company_settings.sales_discounts_account_id,
        },
    })
    .map_err(posting_err)?;

    // Single period rule: open period covering effective entry date, or create
    // the calendar-month open period; refuses closed periods with `period_locked`.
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

    // Persist line snapshots & recalculated amounts while invoice is still draft.
    invoices::update_lines_for_posting(&mut cx.tx, &line_updates, cx.now)
        .await
        .map_err(write_err)?;

    // Always issue a public payment token (never gated on payment processor setup).
    let payment_token = before.payment_token.unwrap_or_else(new_payment_token);

    let mut posted = invoices::mark_posted(
        &mut cx.tx,
        before.id,
        PostInvoiceUpdate {
            invoice_number: &invoice_number,
            subtotal_cents,
            tax_cents,
            total_cents,
            balance_due_cents,
            journal_entry_id: posted_je.id,
            payment_token: &payment_token,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("invoice_not_draft", "invoice is no longer a draft", Map::new()))?;

    let stored_lines = invoices::list_lines(&mut cx.tx, posted.id).await?;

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
        "lines": built.lines.iter().enumerate().map(|(idx, l)| json!({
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

    cx.emit(
        "invoice.posted",
        Some(posted.id),
        json!({
            "invoice_id": posted.id,
            "invoice_number": posted.invoice_number,
            "contact_id": posted.contact_id,
            "journal_entry_id": posted_je.id,
            "entry_date": posted_je.entry_date,
            "total_cents": posted.total_cents,
            "balance_due_cents": posted.balance_due_cents,
        }),
    )
    .await?;

    // Schedule invoice reminders from the invoice's policy or active default (#79).
    let _scheduled_reminders = reminder_cmd::schedule_for_invoice_in_tx(cx, &posted).await?;

    let auto_send = if company_settings.auto_send_on_post {
        let (updated_inv, summary) =
            auto_send_posted_invoice(cx, &posted, &stored_lines, &contact, &rate_lookup).await?;
        posted = updated_inv;
        Some(summary)
    } else {
        None
    };

    let detail_struct = build_invoice_detail(cx, posted.clone(), contact.name, stored_lines, &rate_lookup).await?;
    let detail = serde_json::to_value(detail_struct).map_err(|e| CommandError::Internal(e.into()))?;

    Ok(PostedInvoiceOutcome {
        invoice: posted,
        detail,
        journal_entry: je_summary,
        journal_entry_id: posted_je.id,
        auto_send,
    })
}

async fn post(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = post_invoice_in_tx(cx, input.id).await?;
    let mut body = json!({
        "invoice": outcome.detail,
        "journal_entry": outcome.journal_entry,
        "would_debit_ar_minor": outcome.invoice.total_cents,
    });
    if let Some(auto_send) = outcome.auto_send
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("auto_send".into(), auto_send);
    }
    Ok(body)
}

async fn void(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if before.status != InvoiceStatus::Posted {
        return Err(CommandError::conflict_with(
            "invoice_not_posted",
            format!("only posted invoices can be voided (current status: {})", before.status),
            Map::new(),
        ));
    }

    let apps = invoices::active_applications(&mut cx.tx, before.id).await?;
    if apps.has_payment_applications {
        return Err(CommandError::refused(
            "invoice_has_payments",
            "invoice has payments applied; unapply payments first",
        ));
    }
    if apps.has_credit_applications {
        return Err(CommandError::refused(
            "invoice_has_credits",
            "invoice has credits applied; unapply credits first",
        ));
    }
    if before.amount_paid_cents.is_positive() {
        return Err(CommandError::refused(
            "invoice_has_payments",
            "invoice has payments applied; unapply payments first",
        ));
    }

    let mut reversal_entry_id = None;
    if let Some(je_id) = before.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
        && je.status == EntryStatus::Posted
        && je.reversed_by_id.is_none()
    {
        let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
            .await?
            .ok_or(CommandError::NotFound("period"))?;
        let (_updated_orig, reversal) = journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
        reversal_entry_id = Some(reversal.id);
    }

    let voided = invoices::mark_void(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("invoice_not_posted", "invoice is no longer posted", Map::new()))?;

    let contact_name = contacts::get_by_id(&mut cx.tx, voided.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();
    let lines = invoices::list_lines(&mut cx.tx, voided.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = build_invoice_detail(cx, voided.clone(), contact_name, lines, &rate_lookup).await?;

    // Outbound `books.invoice.voided` webhooks are dispatched post-commit from
    // this committed `invoice.voided` event row (`webhook_worker`).
    cx.emit(
        "invoice.voided",
        Some(voided.id),
        json!({
            "invoice_id": voided.id,
            "invoice_number": voided.invoice_number,
            "contact_id": voided.contact_id,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "voided_at": voided.voided_at,
            "source": voided.source,
            "external_id": voided.external_id,
        }),
    )
    .await?;

    Ok(json!({
        "invoice": detail,
        "reversal_entry_id": reversal_entry_id,
    }))
}

// ── PDF rendering & email delivery (#72) ──────────────────────────────────────

const PDF_CONTENT_TYPE: &str = "application/pdf";

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendInput {
    id: Uuid,
    to: Option<Vec<String>>,
    #[serde(default = "default_true")]
    attach_pdf: bool,
}

async fn resolve_tax_rate_label_for_invoice(
    cx: &mut Cx<'_>,
    inv: &Invoice,
    lines: &[InvoiceLine],
    rate_lookup: &HashMap<Uuid, i32>,
) -> Result<Option<String>, CommandError> {
    let line_rates: Vec<Option<i32>> = lines
        .iter()
        .map(|l| {
            l.tax_rate_millipercent_snapshot
                .or_else(|| l.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()))
        })
        .collect();
    let default_rate = match inv.default_tax_rate_id {
        Some(tid) => match rate_lookup.get(&tid).copied() {
            Some(r) => Some(r),
            None => tax_rates::get_by_id(&mut cx.tx, tid)
                .await?
                .map(|t| t.rate_millipercent),
        },
        None => None,
    };
    Ok(mail::resolve_invoice_tax_rate_label(&line_rates, default_rate))
}

struct InvoiceRenderContext<'a> {
    company_name: &'a str,
    inv: &'a Invoice,
    lines: &'a [InvoiceLine],
    contact: &'a contacts::Contact,
    tax_rate_label: Option<&'a str>,
}

/// Renders an invoice PDF off the Tokio worker thread via `spawn_blocking`.
async fn render_invoice_pdf_with_context(ctx: &InvoiceRenderContext<'_>) -> anyhow::Result<Vec<u8>> {
    let company_name = ctx.company_name.to_owned();
    let invoice_number = ctx.inv.invoice_number.clone();
    let status = ctx.inv.status;
    let issue_date = ctx.inv.issue_date;
    let due_date = ctx.inv.due_date;
    let currency = ctx.inv.currency.clone();
    let contact_name = ctx.contact.name.clone();
    let contact_email = ctx.contact.email.clone();
    let billing_address = ctx.contact.billing_address.clone();
    let subtotal_cents = ctx.inv.subtotal_cents;
    let discount_cents = ctx.inv.discount_cents;
    let tax_cents = ctx.inv.tax_cents;
    let tax_rate_label = ctx.tax_rate_label.map(str::to_owned);
    let total_cents = ctx.inv.total_cents;
    let amount_paid_cents = ctx.inv.amount_paid_cents;
    let balance_due_cents = ctx.inv.balance_due_cents;
    let notes = ctx.inv.notes.clone();
    let pdf_lines: Vec<InvoicePdfLine> = ctx
        .lines
        .iter()
        .map(|l| InvoicePdfLine {
            description: l.description.clone(),
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
        })
        .collect();

    tokio::task::spawn_blocking(move || {
        invoice_pdf::render_invoice_pdf(&InvoicePdfInput {
            company_name: &company_name,
            invoice_number: invoice_number.as_deref(),
            status,
            issue_date,
            due_date,
            currency: &currency,
            contact_name: &contact_name,
            contact_email: contact_email.as_deref(),
            billing_address: &billing_address,
            subtotal_cents,
            discount_cents,
            tax_cents,
            tax_rate_label: tax_rate_label.as_deref(),
            total_cents,
            amount_paid_cents,
            balance_due_cents,
            notes: notes.as_deref(),
            lines: &pdf_lines,
        })
    })
    .await
    .map_err(|e| anyhow::anyhow!("invoice PDF rendering task failed: {e}"))
}

async fn build_outbound_invoice_email(
    cx: &Cx<'_>,
    ctx: &InvoiceRenderContext<'_>,
    recipients: Vec<String>,
    attach_pdf: bool,
) -> Result<OutboundEmail, CommandError> {
    let number_label = ctx.inv.invoice_number.as_deref().unwrap_or("Draft");
    let email_lines: Vec<InvoiceEmailLine> = ctx
        .lines
        .iter()
        .map(|l| InvoiceEmailLine {
            description: l.description.clone(),
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
        })
        .collect();
    let cfg = cx.mailer.config();
    let rendered = mail::build_invoice_posted_email(
        &InvoiceEmailInput {
            company_name: ctx.company_name,
            invoice_id: ctx.inv.id,
            invoice_number: number_label,
            status: ctx.inv.status,
            issue_date: ctx.inv.issue_date,
            due_date: ctx.inv.due_date,
            currency: &ctx.inv.currency,
            contact_name: &ctx.contact.name,
            subtotal_cents: ctx.inv.subtotal_cents,
            discount_cents: ctx.inv.discount_cents,
            tax_cents: ctx.inv.tax_cents,
            tax_rate_label: ctx.tax_rate_label,
            total_cents: ctx.inv.total_cents,
            amount_paid_cents: ctx.inv.amount_paid_cents,
            balance_due_cents: ctx.inv.balance_due_cents,
            notes: ctx.inv.notes.as_deref(),
            payment_token: ctx.inv.payment_token.as_deref(),
            lines: &email_lines,
        },
        &InvoiceEmailConfig {
            from_email: &cfg.from_email,
            public_origin: &cfg.public_origin,
            app_origin: &cfg.app_origin,
            ses_configuration_set: cfg.ses_configuration_set.as_deref(),
        },
        recipients,
    );

    let mut attachments = Vec::new();
    if attach_pdf {
        let pdf_bytes = render_invoice_pdf_with_context(ctx)
            .await
            .map_err(CommandError::Internal)?;
        attachments.push(MailAttachment {
            filename: rendered.attachment_filename,
            content_type: PDF_CONTENT_TYPE.to_owned(),
            content: pdf_bytes,
        });
    }

    Ok(OutboundEmail {
        kind: EmailKind::InvoicePosted,
        from: rendered.from,
        to: rendered.to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: None,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: Some(rendered.html_body),
        headers: rendered.headers,
        attachments,
    })
}

/// Renders an invoice PDF and returns a signed download URL through the
/// existing blob download pattern (`GET /api/blobs/download?token=...` or S3
/// presigned URL).
///
/// Unauthenticated public PDF downloads at `/public/invoices/{token}/pdf`
/// reuse [`render_invoice_pdf_with_context`] via
/// [`render_public_invoice_pdf_in_tx`].
async fn pdf(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let found = invoices::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let inv = found.invoice;
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let contact = contacts::get_by_id(&mut cx.tx, inv.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    let lines = invoices::list_lines(&mut cx.tx, inv.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let tax_rate_label = resolve_tax_rate_label_for_invoice(cx, &inv, &lines, &rate_lookup).await?;

    let render_ctx = InvoiceRenderContext {
        company_name: &company.name,
        inv: &inv,
        lines: &lines,
        contact: &contact,
        tax_rate_label: tax_rate_label.as_deref(),
    };
    let pdf_bytes = render_invoice_pdf_with_context(&render_ctx)
        .await
        .map_err(CommandError::Internal)?;
    let sha256 = hex::encode(Sha256::digest(&pdf_bytes));
    let byte_size = i64::try_from(pdf_bytes.len()).map_err(|_| CommandError::Invalid("pdf size overflow".into()))?;
    let filename = mail::invoice_pdf_filename(inv.id, inv.invoice_number.as_deref());
    let blob_key = format!("companies/{}/invoice_pdfs/{}/{sha256}.pdf", cx.company_id, inv.id);

    if cx.preview {
        return Ok(json!({
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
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
        "invoice_id": inv.id,
        "invoice_number": inv.invoice_number,
        "filename": filename,
        "content_type": PDF_CONTENT_TYPE,
        "byte_size": byte_size,
        "sha256": sha256,
        "download_url": download_url,
        "download_url_expires_at": expires_at,
    }))
}

async fn send(cx: &mut Cx<'_>, input: SendInput) -> Result<Value, CommandError> {
    let inv = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if inv.status != InvoiceStatus::Posted {
        return Err(CommandError::conflict_with(
            "invoice_not_posted",
            format!("only posted invoices can be sent (current status: {})", inv.status),
            Map::new(),
        ));
    }

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let contact = contacts::get_by_id(&mut cx.tx, inv.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let raw_recipients = match input.to {
        Some(ref raw) => mail::normalize_recipients(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => mail::resolve_contact_recipients(contact.email.as_deref(), &contact.email_recipients)
            .map_err(|e| CommandError::Invalid(e.to_string()))?,
    };
    if raw_recipients.is_empty() {
        return Err(CommandError::refused(
            "no_recipients",
            "no email recipients available for this invoice",
        ));
    }

    let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &raw_recipients, &[], &[]).await?;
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

    let lines = invoices::list_lines(&mut cx.tx, inv.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let tax_rate_label = resolve_tax_rate_label_for_invoice(cx, &inv, &lines, &rate_lookup).await?;

    let render_ctx = InvoiceRenderContext {
        company_name: &company.name,
        inv: &inv,
        lines: &lines,
        contact: &contact,
        tax_rate_label: tax_rate_label.as_deref(),
    };
    let outbound = build_outbound_invoice_email(cx, &render_ctx, recipients, input.attach_pdf).await?;

    if cx.preview {
        // Preview never dispatches an external email; transaction rolls back.
        let outbox_row = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("invoice"),
                related_record_id: Some(inv.id),
                status: OutboxStatus::Pending,
                error: None,
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        let updated = invoices::record_email_sent(&mut cx.tx, inv.id, cx.now)
            .await
            .map_err(write_err)?
            .ok_or_else(|| {
                CommandError::conflict_with("invoice_not_posted", "invoice is no longer posted", Map::new())
            })?;
        cx.emit(
            "invoice_email_sent",
            Some(updated.id),
            json!({
                "invoice_id": updated.id,
                "invoice_number": updated.invoice_number,
                "recipients": outbound.to,
                "outbox_id": outbox_row.id,
                "attach_pdf": input.attach_pdf,
                "auto_sent": false,
                "provider_message_id": Value::Null,
            }),
        )
        .await?;

        let detail = build_invoice_detail(cx, updated.clone(), contact.name, lines, &rate_lookup).await?;

        return Ok(json!({
            "sent": false,
            "recipients": outbound.to,
            "suppressed_recipients": filtered.suppressed,
            "from": outbound.from,
            "subject": outbound.subject,
            "attach_pdf": input.attach_pdf,
            "outbox_id": outbox_row.id,
            "provider_message_id": Value::Null,
            "last_sent_at": updated.last_sent_at,
            "daily_emails_sent": new_daily_count,
            "daily_email_cap": cap,
            "invoice": detail,
        }));
    }

    let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
    let outbox_row = mail_store::enqueue_outbox(
        &mut cx.tx,
        cx.company_id,
        QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some("invoice"),
            related_record_id: Some(inv.id),
            payload: &payload,
            sent_date: Some(sent_date),
            auto_send: false,
            attach_pdf: input.attach_pdf,
            max_attempts: None,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "invoice_email_queued",
        Some(inv.id),
        json!({
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "recipients": outbound.to,
            "suppressed_recipients": filtered.suppressed,
            "outbox_id": outbox_row.id,
            "attach_pdf": input.attach_pdf,
            "auto_sent": false,
        }),
    )
    .await?;

    // Deliver outside the DB transaction immediately after commit.
    cx.defer_outbox_delivery_after_commit(crate::outbox::PendingOutboxDispatch {
        outbox_id: outbox_row.id,
        kind: crate::outbox::OutboxDispatchKind::InvoiceSend,
    });

    let detail = build_invoice_detail(cx, inv.clone(), contact.name, lines, &rate_lookup).await?;

    Ok(json!({
        "sent": false,
        "recipients": outbound.to,
        "suppressed_recipients": filtered.suppressed,
        "from": outbound.from,
        "subject": outbound.subject,
        "attach_pdf": input.attach_pdf,
        "outbox_id": outbox_row.id,
        "provider_message_id": Value::Null,
        "last_sent_at": inv.last_sent_at,
        "daily_emails_sent": new_daily_count,
        "daily_email_cap": cap,
        "invoice": detail,
    }))
}

/// Auto-sends a newly posted invoice when `company_settings.auto_send_on_post`
/// is enabled. Never fails the invoice posting: records `no_recipients`,
/// `daily_cap`, or `failed` directly on the invoice and in `email_outbox` so
/// skips and failures are surfaced instead of swallowed silently.
///
/// The provider call runs AFTER the posting transaction commits so a rollback
/// can never leave an unrecorded sent email.
async fn auto_send_posted_invoice(
    cx: &mut Cx<'_>,
    posted: &Invoice,
    lines: &[InvoiceLine],
    contact: &contacts::Contact,
    rate_lookup: &HashMap<Uuid, i32>,
) -> Result<(Invoice, Value), CommandError> {
    let raw_recipients = match mail::resolve_contact_recipients(contact.email.as_deref(), &contact.email_recipients) {
        Ok(list) => list,
        Err(err) => {
            let msg = err.to_string();
            let updated =
                invoices::record_send_status(&mut cx.tx, posted.id, InvoiceSendStatus::Failed, Some(&msg), cx.now)
                    .await
                    .map_err(write_err)?
                    .unwrap_or_else(|| posted.clone());
            return Ok((
                updated,
                json!({
                    "attempted": true,
                    "sent": false,
                    "status": InvoiceSendStatus::Failed,
                    "error": msg,
                    "recipients": [],
                }),
            ));
        }
    };

    if raw_recipients.is_empty() {
        let updated =
            invoices::record_send_status(&mut cx.tx, posted.id, InvoiceSendStatus::NoRecipients, None, cx.now)
                .await
                .map_err(write_err)?
                .unwrap_or_else(|| posted.clone());
        return Ok((
            updated,
            json!({
                "attempted": true,
                "sent": false,
                "status": InvoiceSendStatus::NoRecipients,
                "recipients": [],
            }),
        ));
    }

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let tax_rate_label = resolve_tax_rate_label_for_invoice(cx, posted, lines, rate_lookup).await?;

    let render_ctx = InvoiceRenderContext {
        company_name: &company.name,
        inv: posted,
        lines,
        contact,
        tax_rate_label: tax_rate_label.as_deref(),
    };

    let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &raw_recipients, &[], &[]).await?;
    if filtered.to.is_empty() {
        let err_msg = format!(
            "recipient_suppressed: all recipients are suppressed ({})",
            filtered.suppressed.join(", ")
        );
        let outbound = build_outbound_invoice_email(cx, &render_ctx, raw_recipients, false).await?;
        let outbox = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("invoice"),
                related_record_id: Some(posted.id),
                status: OutboxStatus::Failed,
                error: Some(&err_msg),
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        let updated =
            invoices::record_send_status(&mut cx.tx, posted.id, InvoiceSendStatus::Failed, Some(&err_msg), cx.now)
                .await
                .map_err(write_err)?
                .unwrap_or_else(|| posted.clone());
        cx.emit(
            "invoice_email_failed",
            Some(updated.id),
            json!({
                "invoice_id": updated.id,
                "invoice_number": updated.invoice_number,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
                "error": err_msg,
                "suppressed": true,
            }),
        )
        .await?;
        return Ok((
            updated,
            json!({
                "attempted": true,
                "sent": false,
                "status": InvoiceSendStatus::Failed,
                "error": err_msg,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
            }),
        ));
    }
    let recipients = filtered.to;

    let cap = mail::daily_email_cap_for_plan(cx.entitlement_plan.as_deref());
    let sent_date = cx.now.date_naive();
    let cap_result = mail_store::try_consume_daily_cap(&mut cx.tx, cx.company_id, sent_date, cap, cx.now).await?;
    if let CapAttempt::Exceeded { cap, .. } = cap_result {
        let err_msg = format!("daily email limit reached ({cap})");
        let outbound = build_outbound_invoice_email(cx, &render_ctx, recipients, false).await?;
        let outbox = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("invoice"),
                related_record_id: Some(posted.id),
                status: OutboxStatus::SkippedDailyCap,
                error: Some("daily_cap"),
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        let updated = invoices::record_send_status(
            &mut cx.tx,
            posted.id,
            InvoiceSendStatus::DailyCap,
            Some(&err_msg),
            cx.now,
        )
        .await
        .map_err(write_err)?
        .unwrap_or_else(|| posted.clone());
        cx.emit(
            "invoice_email_skipped",
            Some(updated.id),
            json!({
                "invoice_id": updated.id,
                "invoice_number": updated.invoice_number,
                "reason": "daily_cap",
                "daily_email_cap": cap,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
            }),
        )
        .await?;
        return Ok((
            updated,
            json!({
                "attempted": true,
                "sent": false,
                "status": InvoiceSendStatus::DailyCap,
                "reason": "daily_cap",
                "daily_email_cap": cap,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
            }),
        ));
    }

    let outbound = build_outbound_invoice_email(cx, &render_ctx, recipients, true).await?;

    if cx.preview {
        let outbox = mail_store::record_outbox(
            &mut cx.tx,
            cx.company_id,
            NewOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("invoice"),
                related_record_id: Some(posted.id),
                status: OutboxStatus::Pending,
                error: None,
                provider_message_id: None,
                sent_at: None,
            },
            cx.now,
        )
        .await?;
        let updated = invoices::record_email_sent(&mut cx.tx, posted.id, cx.now)
            .await
            .map_err(write_err)?
            .unwrap_or_else(|| posted.clone());
        cx.emit(
            "invoice_email_sent",
            Some(updated.id),
            json!({
                "invoice_id": updated.id,
                "invoice_number": updated.invoice_number,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
                "attach_pdf": true,
                "auto_sent": true,
            }),
        )
        .await?;
        return Ok((
            updated,
            json!({
                "attempted": true,
                "sent": false,
                "status": InvoiceSendStatus::Sent,
                "recipients": outbound.to,
                "outbox_id": outbox.id,
            }),
        ));
    }

    let payload = serde_json::to_value(&outbound).map_err(|e| CommandError::Internal(e.into()))?;
    let outbox = mail_store::enqueue_outbox(
        &mut cx.tx,
        cx.company_id,
        QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some("invoice"),
            related_record_id: Some(posted.id),
            payload: &payload,
            sent_date: Some(sent_date),
            auto_send: true,
            attach_pdf: true,
            max_attempts: None,
        },
        cx.now,
    )
    .await?;

    cx.defer_outbox_delivery_after_commit(crate::outbox::PendingOutboxDispatch {
        outbox_id: outbox.id,
        kind: crate::outbox::OutboxDispatchKind::InvoiceAutoSend,
    });

    Ok((
        posted.clone(),
        json!({
            "attempted": true,
            "sent": false,
            "status": "pending",
            "recipients": outbound.to,
            "outbox_id": outbox.id,
        }),
    ))
}

/// Resolves the display tax-rate label for an invoice and its lines inside any
/// company-scoped transaction.
pub(crate) async fn resolve_tax_rate_label_in_tx(
    tx: &mut visibooks_store::Tx,
    inv: &Invoice,
    lines: &[InvoiceLine],
) -> anyhow::Result<Option<String>> {
    let mut rate_lookup = HashMap::new();
    for line in lines {
        if let Some(tid) = line.tax_rate_id
            && !rate_lookup.contains_key(&tid)
            && let Some(rate) = tax_rates::get_by_id(tx, tid).await?
        {
            rate_lookup.insert(tid, rate.rate_millipercent);
        }
    }
    let line_rates: Vec<Option<i32>> = lines
        .iter()
        .map(|l| {
            l.tax_rate_millipercent_snapshot
                .or_else(|| l.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()))
        })
        .collect();
    let default_rate = match inv.default_tax_rate_id {
        Some(tid) => match rate_lookup.get(&tid).copied() {
            Some(r) => Some(r),
            None => tax_rates::get_by_id(tx, tid).await?.map(|t| t.rate_millipercent),
        },
        None => None,
    };
    Ok(mail::resolve_invoice_tax_rate_label(&line_rates, default_rate))
}

/// Renders an invoice PDF inside an active company-scoped transaction using
/// [`render_invoice_pdf_with_context`], returning `(pdf_bytes, filename)`.
pub(crate) async fn render_public_invoice_pdf_in_tx(
    tx: &mut visibooks_store::Tx,
    company_name: &str,
    inv: &Invoice,
    contact: &contacts::Contact,
    lines: &[InvoiceLine],
) -> anyhow::Result<(Vec<u8>, String)> {
    let tax_rate_label = resolve_tax_rate_label_in_tx(tx, inv, lines).await?;
    let render_ctx = InvoiceRenderContext {
        company_name,
        inv,
        lines,
        contact,
        tax_rate_label: tax_rate_label.as_deref(),
    };
    let bytes = render_invoice_pdf_with_context(&render_ctx).await?;
    let filename = mail::invoice_pdf_filename(inv.id, inv.invoice_number.as_deref());
    Ok((bytes, filename))
}

// ── Invoice reminder controls (#79) ───────────────────────────────────────────

async fn pause_reminders(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if before.status == InvoiceStatus::Void {
        return Err(CommandError::conflict_with(
            "invoice_void",
            "cannot pause reminders on a void invoice",
            Map::new(),
        ));
    }
    if before.reminders_paused {
        return Err(CommandError::NoChange("invoice.pause_reminders"));
    }

    let updated = invoices::set_reminders_paused(&mut cx.tx, before.id, true, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("invoice_void", "invoice is void", Map::new()))?;

    let contact_name = contacts::get_by_id(&mut cx.tx, updated.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();
    let lines = invoices::list_lines(&mut cx.tx, updated.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = build_invoice_detail(cx, updated.clone(), contact_name, lines, &rate_lookup).await?;

    cx.emit(
        "invoice.reminders_paused",
        Some(updated.id),
        json!({
            "invoice_id": updated.id,
            "invoice_number": updated.invoice_number,
        }),
    )
    .await?;

    Ok(json!({ "invoice": detail }))
}

async fn resume_reminders(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if before.status == InvoiceStatus::Void {
        return Err(CommandError::conflict_with(
            "invoice_void",
            "cannot resume reminders on a void invoice",
            Map::new(),
        ));
    }
    if !before.reminders_paused {
        return Err(CommandError::NoChange("invoice.resume_reminders"));
    }

    let updated = invoices::set_reminders_paused(&mut cx.tx, before.id, false, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("invoice_void", "invoice is void", Map::new()))?;

    let contact_name = contacts::get_by_id(&mut cx.tx, updated.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();
    let lines = invoices::list_lines(&mut cx.tx, updated.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = build_invoice_detail(cx, updated.clone(), contact_name, lines, &rate_lookup).await?;

    cx.emit(
        "invoice.reminders_resumed",
        Some(updated.id),
        json!({
            "invoice_id": updated.id,
            "invoice_number": updated.invoice_number,
        }),
    )
    .await?;

    Ok(json!({ "invoice": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetReminderPolicyInput {
    id: Uuid,
    reminder_policy_id: Option<Uuid>,
}

async fn set_reminder_policy(cx: &mut Cx<'_>, input: SetReminderPolicyInput) -> Result<Value, CommandError> {
    let before = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if before.status == InvoiceStatus::Void {
        return Err(CommandError::conflict_with(
            "invoice_void",
            "cannot change reminder policy on a void invoice",
            Map::new(),
        ));
    }

    if let Some(pid) = input.reminder_policy_id {
        ensure_reminder_policy(cx, pid).await?;
    }

    if before.reminder_policy_id == input.reminder_policy_id {
        return Err(CommandError::NoChange("invoice.set_reminder_policy"));
    }

    let updated = invoices::set_reminder_policy(&mut cx.tx, before.id, input.reminder_policy_id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| CommandError::conflict_with("invoice_void", "invoice is void", Map::new()))?;

    // Unlike legacy Rails, setting or changing a policy on a posted invoice
    // reschedules its still-pending reminders while keeping sent/skipped/
    // suppressed reminders intact.
    let (removed_pending, scheduled) = if updated.status == InvoiceStatus::Posted {
        reminder_cmd::reschedule_pending_for_invoice_in_tx(cx, &updated).await?
    } else {
        (0, Vec::new())
    };

    let contact_name = contacts::get_by_id(&mut cx.tx, updated.contact_id)
        .await?
        .map(|c| c.name)
        .unwrap_or_default();
    let lines = invoices::list_lines(&mut cx.tx, updated.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let detail = build_invoice_detail(cx, updated.clone(), contact_name, lines, &rate_lookup).await?;

    cx.emit(
        "invoice.reminder_policy_updated",
        Some(updated.id),
        json!({
            "invoice_id": updated.id,
            "invoice_number": updated.invoice_number,
            "from_policy_id": before.reminder_policy_id,
            "to_policy_id": updated.reminder_policy_id,
            "removed_pending": removed_pending,
            "scheduled_count": scheduled.len(),
        }),
    )
    .await?;

    Ok(json!({
        "invoice": detail,
        "removed_pending": removed_pending,
        "scheduled_count": scheduled.len(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendReminderInput {
    id: Uuid,
    reminder_step_id: Option<Uuid>,
}

async fn send_reminder(cx: &mut Cx<'_>, input: SendReminderInput) -> Result<Value, CommandError> {
    let inv = invoices::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if inv.status != InvoiceStatus::Posted {
        return Err(CommandError::conflict_with(
            "invoice_not_posted",
            format!(
                "only posted invoices can receive reminders (current status: {})",
                inv.status
            ),
            Map::new(),
        ));
    }

    let step = match input.reminder_step_id {
        Some(step_id) => store_rem::get_step_by_id(&mut cx.tx, step_id)
            .await?
            .ok_or(CommandError::NotFound("reminder_step"))?,
        None => {
            let policy = match inv.reminder_policy_id {
                Some(pid) => store_rem::get_policy_by_id(&mut cx.tx, pid).await?,
                None => store_rem::get_default_policy(&mut cx.tx, false).await?,
            };
            let steps = match policy {
                Some(p) => store_rem::list_steps_for_policy(&mut cx.tx, p.id).await?,
                None => Vec::new(),
            };
            steps
                .into_iter()
                .next()
                .ok_or_else(|| CommandError::refused("no_reminder_step", "no reminder step found"))?
        }
    };

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let contact = contacts::get_by_id(&mut cx.tx, inv.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let raw_recipients = mail::resolve_contact_recipients(contact.email.as_deref(), &contact.email_recipients)
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    if raw_recipients.is_empty() {
        return Err(CommandError::refused(
            "no_recipients",
            "no email recipients available for this invoice",
        ));
    }

    let filtered = crate::outbox::filter_suppressed_recipients(&mut cx.tx, &raw_recipients, &[], &[]).await?;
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

    let mut reminder =
        store_rem::find_or_create_reminder_for_step(&mut cx.tx, cx.company_id, inv.id, step.id, sent_date, cx.now)
            .await?;
    let was_pending = reminder.status.is_pending();
    if was_pending && let Some(updated) = store_rem::mark_reminder_sent(&mut cx.tx, reminder.id, cx.now).await? {
        reminder = updated;
    }

    let (outbound, _pause_url) =
        reminder_cmd::build_outbound_reminder_email(cx, &company.name, &inv, &contact, &step, sent_date, recipients)
            .await?;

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
                related_record_id: Some(reminder.id),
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
        let row = mail_store::enqueue_outbox(
            &mut cx.tx,
            cx.company_id,
            QueuedOutboxEntry {
                kind: outbound.kind,
                recipients: &outbound.to,
                from_address: &outbound.from,
                subject: &outbound.subject,
                related_record_type: Some("invoice_reminder"),
                related_record_id: Some(reminder.id),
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
            kind: crate::outbox::OutboxDispatchKind::InvoiceReminderManual {
                reminder_id: reminder.id,
                was_pending,
            },
        });
        row
    };

    cx.emit(
        "invoice_reminder_sent",
        Some(inv.id),
        json!({
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "reminder_id": reminder.id,
            "reminder_step_id": step.id,
            "reminder_step_position": step.position,
            "severity": step.severity,
            "recipients": outbound.to,
            "suppressed_recipients": filtered.suppressed,
            "outbox_id": outbox_row.id,
            "manual": true,
        }),
    )
    .await?;

    let serialized_rem = reminder_cmd::serialize_reminder(store_rem::InvoiceReminderWithStep { reminder, step });

    Ok(json!({
        "sent": false,
        "recipients": outbound.to,
        "suppressed_recipients": filtered.suppressed,
        "from": outbound.from,
        "subject": outbound.subject,
        "outbox_id": outbox_row.id,
        "provider_message_id": Value::Null,
        "daily_emails_sent": new_daily_count,
        "daily_email_cap": cap,
        "reminder": serialized_rem,
    }))
}

/// Auto-sends an already-posted invoice through the standard `auto_send_posted_invoice`
/// path (suppression list, shared daily email cap, PDF attachment, and
/// post-commit outbox dispatch). Used by billing plans when a plan enables
/// `auto_send_posted_invoices` while company-wide `auto_send_on_post` is off.
pub(crate) async fn auto_send_posted_invoice_by_id(cx: &mut Cx<'_>, invoice_id: Uuid) -> Result<Value, CommandError> {
    let found = invoices::get_by_id(&mut cx.tx, invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let posted = found.invoice;
    let contact = contacts::get_by_id(&mut cx.tx, posted.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "contact not found"))?;
    let lines = invoices::list_lines(&mut cx.tx, posted.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let (_updated, summary) = auto_send_posted_invoice(cx, &posted, &lines, &contact, &rate_lookup).await?;
    Ok(summary)
}

// ── Public v1 API helpers, pagination, external lookup & line CRUD (#84) ──────

/// Machine-API entrypoint to `invoice.void` inside an active company-scoped
/// [`Cx`], keeping `invoice.void` `person_only: true` for human/MCP callers.
pub(crate) async fn void_in_tx(cx: &mut Cx<'_>, id: Uuid) -> Result<Value, CommandError> {
    void(cx, IdInput { id }).await
}

fn format_v1_invoice_line(line: &InvoiceLine) -> Value {
    json!({
        "id": line.id,
        "external_id": line.external_id,
        "position": line.position,
        "description": line.description,
        "quantity": line.quantity,
        "unit_price_cents": line.unit_price_cents,
        "amount_cents": line.amount_cents,
        "service_id": line.service_id,
        "revenue_account_id": line.revenue_account_id,
        "tax_rate_id": line.tax_rate_id,
        "tax_amount_cents": line.tax_amount_cents,
    })
}

fn format_v1_invoice_header(
    inv: &Invoice,
    contact_name: &str,
    contact_external_id: Option<&str>,
    pending_payment_cents: Cents,
) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("id".into(), json!(inv.id));
    map.insert("external_id".into(), json!(inv.external_id));
    map.insert("external_source".into(), json!(inv.source));
    map.insert("invoice_number".into(), json!(inv.invoice_number));
    map.insert("status".into(), json!(inv.status));
    map.insert("contact_id".into(), json!(inv.contact_id));
    map.insert("contact_external_id".into(), json!(contact_external_id));
    map.insert("contact_name".into(), json!(contact_name));
    map.insert("issue_date".into(), json!(inv.issue_date));
    map.insert("due_date".into(), json!(inv.due_date));
    map.insert("currency".into(), json!(inv.currency));
    map.insert("subtotal_cents".into(), json!(inv.subtotal_cents));
    map.insert("discount_cents".into(), json!(inv.discount_cents));
    map.insert("tax_cents".into(), json!(inv.tax_cents));
    map.insert("total_cents".into(), json!(inv.total_cents));
    map.insert("amount_paid_cents".into(), json!(inv.amount_paid_cents));
    map.insert("balance_due_cents".into(), json!(inv.balance_due_cents));
    map.insert("pending_payment_cents".into(), json!(pending_payment_cents));
    map.insert("notes".into(), json!(inv.notes));
    map.insert("posted_at".into(), json!(inv.posted_at));
    map.insert("voided_at".into(), json!(inv.voided_at));
    map.insert("created_at".into(), json!(inv.created_at));
    map.insert("updated_at".into(), json!(inv.updated_at));
    map
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPageInput {
    status: Option<InvoiceStatus>,
    contact_id: Option<Uuid>,
    invoice_number: Option<String>,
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

    let mut rows = invoices::list_page_by_id(
        &mut cx.tx,
        InvoicePageFilter {
            status: input.status,
            contact_id: input.contact_id,
            invoice_number: input.invoice_number.as_deref(),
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
        rows.last().map(|r| r.invoice.id.to_string())
    } else {
        None
    };

    let mut contact_ids: Vec<Uuid> = rows.iter().map(|r| r.invoice.contact_id).collect();
    contact_ids.sort();
    contact_ids.dedup();
    let pending_by_contact = payments::pending_stripe_payment_cents_for_contacts(&mut cx.tx, &contact_ids).await?;

    let data: Vec<Value> = rows
        .iter()
        .map(|row| {
            let pending = pending_by_contact
                .get(&row.invoice.contact_id)
                .copied()
                .unwrap_or(Cents::ZERO);
            Value::Object(format_v1_invoice_header(
                &row.invoice,
                &row.contact_name,
                row.contact_external_id.as_deref(),
                pending,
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
    let ext = invoice::normalize_optional_text(Some(&input.external_id), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?
        .ok_or_else(|| CommandError::Invalid("external_id must not be blank".into()))?;
    let found = invoices::get_by_external_id_with_contact_ext(&mut cx.tx, &ext)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let lines = invoices::list_lines(&mut cx.tx, found.invoice.id).await?;
    let apps = payments::list_active_applications_for_invoice(&mut cx.tx, found.invoice.id).await?;
    let pending_map =
        payments::pending_stripe_payment_cents_for_contacts(&mut cx.tx, &[found.invoice.contact_id]).await?;
    let pending = pending_map
        .get(&found.invoice.contact_id)
        .copied()
        .unwrap_or(Cents::ZERO);

    let mut obj = format_v1_invoice_header(
        &found.invoice,
        &found.contact_name,
        found.contact_external_id.as_deref(),
        pending,
    );
    obj.insert(
        "invoice_lines".into(),
        Value::Array(lines.iter().map(format_v1_invoice_line).collect()),
    );
    obj.insert(
        "payment_applications".into(),
        Value::Array(
            apps.iter()
                .map(|a| {
                    json!({
                        "id": a.id,
                        "payment_id": a.payment_id,
                        "payment_external_id": a.payment_external_id,
                        "amount_cents": a.amount_cents,
                        "payment_received_at": a.payment_received_at,
                    })
                })
                .collect(),
        ),
    );
    Ok(json!({ "invoice": Value::Object(obj) }))
}

async fn recompute_draft_invoice_totals(cx: &mut Cx<'_>, draft: &Invoice) -> Result<Invoice, CommandError> {
    let lines = invoices::list_lines(&mut cx.tx, draft.id).await?;
    let mut rate_cache = HashMap::new();
    let mut calc_inputs = Vec::with_capacity(lines.len());
    for line in &lines {
        let rate = match line.tax_rate_id {
            Some(tid) => Some(ensure_sales_tax_rate(cx, tid, true, &mut rate_cache).await?),
            None => None,
        };
        calc_inputs.push(InvoiceLineCalcInput {
            quantity: line.quantity,
            unit_price: line.unit_price_cents,
            tax_rate_millipercent: rate,
        });
    }
    let totals = invoice::calculate_totals(&calc_inputs, draft.discount_cents, Cents::ZERO, InvoiceStatus::Draft)
        .map_err(calc_err)?;
    invoices::update_draft_totals(
        &mut cx.tx,
        draft.id,
        totals.subtotal,
        totals.tax,
        totals.total,
        totals.balance_due,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| CommandError::conflict_with("invoice_not_draft", "invoice is no longer a draft", Map::new()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddLineInput {
    invoice_id: Uuid,
    description: String,
    quantity: Option<String>,
    unit_price_cents: Option<Cents>,
    position: Option<i32>,
    service_id: Option<Uuid>,
    tax_rate_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

async fn add_line(cx: &mut Cx<'_>, input: AddLineInput) -> Result<Value, CommandError> {
    let draft = invoices::get_for_update(&mut cx.tx, input.invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    if !draft.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            "only draft invoices can be modified",
            Map::new(),
        ));
    }

    let existing_lines = invoices::list_lines(&mut cx.tx, draft.id).await?;
    let next_position = existing_lines
        .iter()
        .map(|l| l.position)
        .max()
        .map_or(0, |m| m.saturating_add(1));

    let raw_line = LineInput {
        description: input.description,
        quantity: input.quantity,
        unit_price_cents: input.unit_price_cents,
        position: Some(input.position.unwrap_or(next_position)),
        service_id: input.service_id,
        tax_rate_id: input.tax_rate_id,
        revenue_account_id: input.revenue_account_id,
        segment_id: input.segment_id,
        source: input.source,
        external_id: input.external_id,
    };

    let existing_refs = ExistingRefs::default();
    let mut rate_cache = HashMap::new();
    let (mut prepared, _) = resolve_and_compute_lines(
        cx,
        vec![raw_line],
        draft.default_tax_rate_id,
        Cents::ZERO,
        &existing_refs,
        &mut rate_cache,
    )
    .await?;
    let pl = prepared.pop().expect("single prepared line");

    let inserted = invoices::insert_single_line(
        &mut cx.tx,
        cx.company_id,
        draft.id,
        &NewInvoiceLine {
            position: pl.position,
            description: &pl.description,
            quantity: pl.quantity,
            unit_price_cents: pl.unit_price_cents,
            amount_cents: pl.amount_cents,
            tax_rate_id: pl.tax_rate_id,
            tax_amount_cents: pl.tax_amount_cents,
            service_id: pl.service_id,
            revenue_account_id: pl.revenue_account_id,
            segment_id: pl.segment_id,
            source: pl.source.as_deref(),
            external_id: pl.external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let updated_inv = recompute_draft_invoice_totals(cx, &draft).await?;

    cx.emit(
        "invoice.line_added",
        Some(draft.id),
        json!({
            "invoice_id": draft.id,
            "line_id": inserted.id,
            "total_cents": updated_inv.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "line": serialize_line(inserted, &rate_cache),
        "invoice_id": updated_inv.id,
        "total_cents": updated_inv.total_cents,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateLineInput {
    invoice_id: Uuid,
    line_id: Uuid,
    description: Option<String>,
    quantity: Option<String>,
    unit_price_cents: Option<Cents>,
    position: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    service_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    tax_rate_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    revenue_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    segment_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update_line(cx: &mut Cx<'_>, input: UpdateLineInput) -> Result<Value, CommandError> {
    let draft = invoices::get_for_update(&mut cx.tx, input.invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    if !draft.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            "only draft invoices can be modified",
            Map::new(),
        ));
    }

    let before = invoices::get_line_by_id(&mut cx.tx, draft.id, input.line_id)
        .await?
        .ok_or(CommandError::NotFound("invoice_line"))?;

    let existing_refs = ExistingRefs::from_lines(std::slice::from_ref(&before));
    let merged = LineInput {
        description: input.description.unwrap_or_else(|| before.description.clone()),
        quantity: Some(input.quantity.unwrap_or_else(|| before.quantity.to_string())),
        unit_price_cents: Some(input.unit_price_cents.unwrap_or(before.unit_price_cents)),
        position: Some(input.position.unwrap_or(before.position)),
        service_id: input.service_id.unwrap_or(before.service_id),
        tax_rate_id: input.tax_rate_id.unwrap_or(before.tax_rate_id),
        revenue_account_id: input.revenue_account_id.unwrap_or(before.revenue_account_id),
        segment_id: input.segment_id.unwrap_or(before.segment_id),
        source: input.source.unwrap_or_else(|| before.source.clone()),
        external_id: input.external_id.unwrap_or_else(|| before.external_id.clone()),
    };

    let mut rate_cache = HashMap::new();
    let (mut prepared, _) = resolve_and_compute_lines(
        cx,
        vec![merged],
        draft.default_tax_rate_id,
        Cents::ZERO,
        &existing_refs,
        &mut rate_cache,
    )
    .await?;
    let pl = prepared.pop().expect("single prepared line");

    if comparable_from_stored(&before) == comparable_from_prepared(&pl) {
        return Err(CommandError::NoChange("invoice.update_line"));
    }

    let updated = invoices::update_single_line(
        &mut cx.tx,
        draft.id,
        before.id,
        &NewInvoiceLine {
            position: pl.position,
            description: &pl.description,
            quantity: pl.quantity,
            unit_price_cents: pl.unit_price_cents,
            amount_cents: pl.amount_cents,
            tax_rate_id: pl.tax_rate_id,
            tax_amount_cents: pl.tax_amount_cents,
            service_id: pl.service_id,
            revenue_account_id: pl.revenue_account_id,
            segment_id: pl.segment_id,
            source: pl.source.as_deref(),
            external_id: pl.external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("invoice_line"))?;

    let updated_inv = recompute_draft_invoice_totals(cx, &draft).await?;

    cx.emit(
        "invoice.line_updated",
        Some(draft.id),
        json!({
            "invoice_id": draft.id,
            "line_id": updated.id,
            "total_cents": updated_inv.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "line": serialize_line(updated, &rate_cache),
        "invoice_id": updated_inv.id,
        "total_cents": updated_inv.total_cents,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteLineInput {
    invoice_id: Uuid,
    line_id: Uuid,
}

async fn delete_line(cx: &mut Cx<'_>, input: DeleteLineInput) -> Result<Value, CommandError> {
    let draft = invoices::get_for_update(&mut cx.tx, input.invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    if !draft.status.is_draft() {
        return Err(CommandError::conflict_with(
            "invoice_not_draft",
            "only draft invoices can be modified",
            Map::new(),
        ));
    }

    let deleted = invoices::delete_single_line(&mut cx.tx, draft.id, input.line_id)
        .await
        .map_err(write_err)?;
    if !deleted {
        return Err(CommandError::NotFound("invoice_line"));
    }

    let updated_inv = recompute_draft_invoice_totals(cx, &draft).await?;

    cx.emit(
        "invoice.line_deleted",
        Some(draft.id),
        json!({
            "invoice_id": draft.id,
            "line_id": input.line_id,
            "total_cents": updated_inv.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "invoice_id": draft.id,
        "line_id": input.line_id,
        "total_cents": updated_inv.total_cents,
    }))
}
