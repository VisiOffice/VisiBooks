use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::credit_note::{
    self, CreditApplicationError, CreditApplicationTarget, CreditNoteCalculationError, CreditNotePostingAccounts,
    CreditNotePostingError, CreditNotePostingInput, CreditNotePostingLine, CreditNoteStatus, END_REASON_UNAPPLIED,
    MAX_CREDIT_NOTE_NUMBER_CHARS, MAX_EXTERNAL_CHARS, MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS, MAX_REASON_CHARS,
};
use visibooks_domain::invoice::{self, InvoiceLineCalcInput, InvoiceValidationError, Quantity};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::tax_rate::{self, TaxAccountDestination, TaxRateAccounts, TaxSide};
use visibooks_store::credit_notes::{
    self, CreditNote, CreditNoteApplication, CreditNoteFilter, CreditNoteLine, CreditNoteLinePostUpdate,
    NewCreditNoteApplication, NewCreditNoteLine, NewDraftCreditNote, PostCreditNoteUpdate, UpdateDraftCreditNote,
    WriteError,
};
use visibooks_store::events::ActorKind;
use visibooks_store::invoices::{self, Invoice};
use visibooks_store::{accounts, contacts, journal, payments, periods, settings, tax_rates};

use super::journal as journal_cmd;
use super::payment as payment_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "credit_note.list" => list(cx, parse(input)?).await,
        "credit_note.get" => get(cx, parse(input)?).await,
        "credit_note.create" => create(cx, parse(input)?).await,
        "credit_note.update" => update(cx, parse(input)?).await,
        "credit_note.delete" => delete(cx, parse(input)?).await,
        "credit_note.post" => post(cx, parse(input)?).await,
        "credit_note.post_gl" => post_gl(cx, parse(input)?).await,
        "credit_note.apply" => apply(cx, parse(input)?).await,
        "credit_note.unapply" => unapply(cx, parse(input)?).await,
        "credit_note.void" => void(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn inv_validation_err(e: InvoiceValidationError) -> CommandError {
    CommandError::Invalid(e.to_string())
}

fn calc_err(e: CreditNoteCalculationError) -> CommandError {
    match e {
        CreditNoteCalculationError::Overflow => CommandError::refused("amount_overflow", e.to_string()),
        CreditNoteCalculationError::AppliedExceedsTotal { .. } => {
            CommandError::refused("exceeds_credit_note", e.to_string())
        }
        CreditNoteCalculationError::Invoice(invoice::InvoiceCalculationError::Overflow) => {
            CommandError::refused("amount_overflow", e.to_string())
        }
        _ => CommandError::Invalid(e.to_string()),
    }
}

fn posting_err(e: CreditNotePostingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn app_err(e: CreditApplicationError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateCreditNoteNumber => CommandError::refused(
            "duplicate_credit_note_number",
            "a credit note with this credit_note_number already exists in this company",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a credit note with this external_source and external_id already exists in this company",
        ),
        WriteError::DuplicateLineExternalId => CommandError::refused(
            "duplicate_line_external_id",
            "two lines on this credit note share the same external_source and external_id",
        ),
        WriteError::DuplicateActiveApplication => CommandError::refused(
            "application_already_exists",
            "credit note already has an active application to this invoice",
        ),
        WriteError::ExceedsCreditNoteTotal => CommandError::refused(
            "exceeds_credit_note",
            "active credit applications exceed credit note total",
        ),
        WriteError::ExceedsInvoiceTotal => CommandError::refused(
            "EXCEEDS_INVOICE_BALANCE",
            "active payment and credit applications exceed invoice total",
        ),
        WriteError::ImmutableCreditNote => CommandError::conflict_with(
            "credit_note_not_draft",
            "only draft credit notes can be modified",
            Map::new(),
        ),
        WriteError::ImmutableApplication => {
            CommandError::conflict_with("application_immutable", e.to_string(), Map::new())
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
struct SerializedCreditNote {
    id: Uuid,
    credit_note_number: Option<String>,
    status: CreditNoteStatus,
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
    gl_recorded: bool,
    refunded_payment_id: Option<Uuid>,
    posted_at: Option<DateTime<Utc>>,
    voided_at: Option<DateTime<Utc>>,
    last_sent_at: Option<DateTime<Utc>>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedCreditNoteLine {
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
    revenue_account_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
}

#[derive(Serialize)]
struct SerializedCreditNoteApplication {
    id: Uuid,
    credit_note_id: Uuid,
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
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedCreditNoteDetail {
    #[serde(flatten)]
    credit_note: SerializedCreditNote,
    lines: Vec<SerializedCreditNoteLine>,
    applications: Vec<SerializedCreditNoteApplication>,
    application_history: Vec<SerializedCreditNoteApplication>,
}

fn serialize_credit_note(cn: CreditNote, contact_name: String) -> SerializedCreditNote {
    let gl_recorded = cn.journal_entry_id.is_some();
    SerializedCreditNote {
        id: cn.id,
        credit_note_number: cn.credit_note_number,
        status: cn.status,
        contact_id: cn.contact_id,
        contact_name,
        issue_date: cn.issue_date,
        currency: cn.currency,
        reason: cn.reason,
        notes: cn.notes,
        subtotal_cents: cn.subtotal_cents,
        tax_cents: cn.tax_cents,
        total_cents: cn.total_cents,
        amount_applied_cents: cn.amount_applied_cents,
        balance_remaining_cents: cn.balance_remaining_cents,
        journal_entry_id: cn.journal_entry_id,
        gl_recorded,
        refunded_payment_id: cn.refunded_payment_id,
        posted_at: cn.posted_at,
        voided_at: cn.voided_at,
        last_sent_at: cn.last_sent_at,
        originated_from: cn.originated_from,
        external_source: cn.external_source,
        external_id: cn.external_id,
        created_at: cn.created_at,
        updated_at: cn.updated_at,
    }
}

fn serialize_line(line: CreditNoteLine, rate_lookup: &HashMap<Uuid, i32>) -> SerializedCreditNoteLine {
    let label_rate = line
        .tax_rate_millipercent_snapshot
        .or_else(|| line.tax_rate_id.and_then(|id| rate_lookup.get(&id).copied()));
    SerializedCreditNoteLine {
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
        revenue_account_id: line.revenue_account_id,
        external_source: line.external_source,
        external_id: line.external_id,
    }
}

fn serialize_application(
    app: CreditNoteApplication,
    invoice_number: Option<String>,
) -> SerializedCreditNoteApplication {
    SerializedCreditNoteApplication {
        id: app.id,
        credit_note_id: app.credit_note_id,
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
        created_at: app.created_at,
        updated_at: app.updated_at,
    }
}

async fn load_tax_rates_for_lines(
    cx: &mut Cx<'_>,
    lines: &[CreditNoteLine],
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

async fn load_credit_note_detail(
    cx: &mut Cx<'_>,
    credit_note_id: Uuid,
) -> Result<SerializedCreditNoteDetail, CommandError> {
    let found = credit_notes::get_by_id(&mut cx.tx, credit_note_id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;
    let lines = credit_notes::list_lines(&mut cx.tx, found.credit_note.id).await?;
    let rate_lookup = load_tax_rates_for_lines(cx, &lines).await?;
    let all_apps = credit_notes::list_applications_for_credit_note(&mut cx.tx, found.credit_note.id).await?;

    let mut active = Vec::new();
    let mut history = Vec::new();
    for item in all_apps {
        let ser = serialize_application(item.application, item.invoice_number);
        match ser.status {
            ApplicationStatus::Active => active.push(ser),
            ApplicationStatus::Voided => history.push(ser),
        }
    }

    Ok(SerializedCreditNoteDetail {
        credit_note: serialize_credit_note(found.credit_note, found.contact_name),
        lines: lines.into_iter().map(|l| serialize_line(l, &rate_lookup)).collect(),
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

async fn ensure_refunded_payment(cx: &mut Cx<'_>, payment_id: Uuid) -> Result<(), CommandError> {
    if payments::get_by_id(&mut cx.tx, payment_id).await?.is_none() {
        return Err(CommandError::refused(
            "refunded_payment_not_found",
            "refunded payment not found",
        ));
    }
    Ok(())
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

// ── List & Get ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<CreditNoteStatus>,
    contact_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    #[serde(default)]
    unapplied_only: bool,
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

    let rows = credit_notes::list(
        &mut cx.tx,
        CreditNoteFilter {
            status: input.status,
            contact_id: input.contact_id,
            from: input.from,
            to: input.to,
            unapplied_only: input.unapplied_only,
            without_ledger_entry: input.without_ledger_entry,
            query: input.query.as_deref(),
            limit,
        },
    )
    .await?;

    let mut total_cents = Cents::ZERO;
    let mut amount_applied_cents = Cents::ZERO;
    let mut balance_remaining_cents = Cents::ZERO;
    let mut without_ledger_entry = 0usize;
    let mut serialized = Vec::with_capacity(rows.len());

    for row in rows {
        total_cents = total_cents
            .checked_add(row.credit_note.total_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "credit note totals overflowed"))?;
        amount_applied_cents = amount_applied_cents
            .checked_add(row.credit_note.amount_applied_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "credit note applied totals overflowed"))?;
        balance_remaining_cents = balance_remaining_cents
            .checked_add(row.credit_note.balance_remaining_cents)
            .ok_or_else(|| CommandError::refused("amount_overflow", "credit note remaining totals overflowed"))?;
        if row.credit_note.journal_entry_id.is_none() {
            without_ledger_entry += 1;
        }
        serialized.push(serialize_credit_note(row.credit_note, row.contact_name));
    }

    Ok(json!({
        "count": serialized.len(),
        "totals": {
            "total_cents": total_cents,
            "amount_applied_cents": amount_applied_cents,
            "balance_remaining_cents": balance_remaining_cents,
            "without_ledger_entry": without_ledger_entry,
        },
        "credit_notes": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let detail = load_credit_note_detail(cx, input.id).await?;
    Ok(json!({ "credit_note": detail }))
}

// ── Draft Create / Update / Delete ────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    description: String,
    quantity: Option<String>,
    unit_price_cents: Cents,
    position: Option<i32>,
    tax_rate_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    external_source: Option<String>,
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
    revenue_account_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
}

#[derive(Default)]
struct ExistingRefs {
    tax_rates: HashSet<Uuid>,
    accounts: HashSet<Uuid>,
}

impl ExistingRefs {
    fn from_lines(lines: &[CreditNoteLine]) -> Self {
        let mut refs = Self::default();
        for l in lines {
            if let Some(id) = l.tax_rate_id {
                refs.tax_rates.insert(id);
            }
            if let Some(id) = l.revenue_account_id {
                refs.accounts.insert(id);
            }
        }
        refs
    }
}

async fn resolve_and_compute_lines(
    cx: &mut Cx<'_>,
    raw_lines: Vec<LineInput>,
    existing_refs: &ExistingRefs,
    rate_cache: &mut HashMap<Uuid, i32>,
) -> Result<(Vec<PreparedLine>, credit_note::ComputedCreditNoteTotals), CommandError> {
    struct IntermediateLine {
        position: i32,
        description: String,
        quantity: Quantity,
        unit_price_cents: Cents,
        tax_rate_id: Option<Uuid>,
        revenue_account_id: Option<Uuid>,
        external_source: Option<String>,
        external_id: Option<String>,
    }

    let mut intermediate = Vec::with_capacity(raw_lines.len());
    let mut calc_inputs = Vec::with_capacity(raw_lines.len());
    let mut validated_accounts: HashSet<Uuid> = HashSet::new();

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
        let unit_price_cents = credit_note::validate_unit_price(line.unit_price_cents)
            .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let position = match line.position {
            Some(p) => {
                invoice::validate_position(p).map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?
            }
            None => i32::try_from(idx).map_err(|_| CommandError::Invalid("too many credit note lines".into()))?,
        };
        let external_source =
            invoice::normalize_optional_text(line.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;
        let external_id =
            invoice::normalize_optional_text(line.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
                .map_err(|e| CommandError::Invalid(format!("line {line_no}: {e}")))?;

        if let Some(acct_id) = line.revenue_account_id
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

        let tax_rate_millipercent = match line.tax_rate_id {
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
            tax_rate_id: line.tax_rate_id,
            revenue_account_id: line.revenue_account_id,
            external_source,
            external_id,
        });
    }

    let totals = credit_note::calculate_credit_note_totals(&calc_inputs, Cents::ZERO, CreditNoteStatus::Draft)
        .map_err(calc_err)?;

    let mut prepared = Vec::with_capacity(intermediate.len());
    for (item, computed) in intermediate.into_iter().zip(totals.lines.iter()) {
        prepared.push(PreparedLine {
            position: item.position,
            description: item.description,
            quantity: item.quantity,
            unit_price_cents: item.unit_price_cents,
            amount_cents: computed.amount,
            tax_rate_id: item.tax_rate_id,
            tax_amount_cents: computed.tax_amount,
            revenue_account_id: item.revenue_account_id,
            external_source: item.external_source,
            external_id: item.external_id,
        });
    }

    Ok((prepared, totals))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    contact_id: Uuid,
    credit_note_number: Option<String>,
    issue_date: NaiveDate,
    currency: Option<String>,
    reason: Option<String>,
    notes: Option<String>,
    refunded_payment_id: Option<Uuid>,
    originated_from: Option<String>,
    external_source: Option<String>,
    external_id: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let credit_note_number = invoice::normalize_optional_text(
        input.credit_note_number.as_deref(),
        "credit_note_number",
        MAX_CREDIT_NOTE_NUMBER_CHARS,
    )
    .map_err(inv_validation_err)?;
    let currency = invoice::normalize_currency(input.currency.as_deref()).map_err(inv_validation_err)?;
    let reason = invoice::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(inv_validation_err)?;
    let notes = invoice::normalize_optional_text(input.notes.as_deref(), "notes", MAX_NOTES_CHARS)
        .map_err(inv_validation_err)?;
    let originated_from = invoice::normalize_optional_text(
        input.originated_from.as_deref(),
        "originated_from",
        MAX_ORIGINATED_FROM_CHARS,
    )
    .map_err(inv_validation_err)?;
    let external_source =
        invoice::normalize_optional_text(input.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(inv_validation_err)?;
    let external_id = invoice::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(inv_validation_err)?;

    let contact_name = ensure_contact(cx, input.contact_id, false).await?;
    if let Some(pid) = input.refunded_payment_id {
        ensure_refunded_payment(cx, pid).await?;
    }

    let mut rate_cache = HashMap::new();
    let existing_refs = ExistingRefs::default();
    let (prepared_lines, totals) = resolve_and_compute_lines(cx, input.lines, &existing_refs, &mut rate_cache).await?;

    let new_lines: Vec<NewCreditNoteLine<'_>> = prepared_lines
        .iter()
        .map(|l| NewCreditNoteLine {
            position: l.position,
            description: &l.description,
            quantity: l.quantity,
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
            tax_rate_id: l.tax_rate_id,
            tax_amount_cents: l.tax_amount_cents,
            revenue_account_id: l.revenue_account_id,
            external_source: l.external_source.as_deref(),
            external_id: l.external_id.as_deref(),
        })
        .collect();

    let (created, stored_lines) = credit_notes::create_draft(
        &mut cx.tx,
        cx.company_id,
        NewDraftCreditNote {
            contact_id: input.contact_id,
            credit_note_number: credit_note_number.as_deref(),
            issue_date: input.issue_date,
            currency: &currency,
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_remaining_cents: totals.balance_remaining,
            refunded_payment_id: input.refunded_payment_id,
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        &new_lines,
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let detail = SerializedCreditNoteDetail {
        credit_note: serialize_credit_note(created.clone(), contact_name),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
        applications: Vec::new(),
        application_history: Vec::new(),
    };

    cx.emit(
        "credit_note.created",
        Some(created.id),
        json!({
            "credit_note_id": created.id,
            "contact_id": created.contact_id,
            "credit_note_number": created.credit_note_number,
            "total_cents": created.total_cents,
            "line_count": detail.lines.len(),
        }),
    )
    .await?;

    Ok(json!({ "credit_note": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    credit_note_number: Option<Option<String>>,
    issue_date: Option<NaiveDate>,
    currency: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    reason: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    refunded_payment_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    originated_from: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_source: Option<Option<String>>,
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
    revenue_account_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
}

fn comparable_from_stored(l: &CreditNoteLine) -> LineComparable {
    LineComparable {
        position: l.position,
        description: l.description.clone(),
        quantity: l.quantity,
        unit_price_cents: l.unit_price_cents,
        amount_cents: l.amount_cents,
        tax_rate_id: l.tax_rate_id,
        tax_amount_cents: l.tax_amount_cents,
        revenue_account_id: l.revenue_account_id,
        external_source: l.external_source.clone(),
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
        revenue_account_id: l.revenue_account_id,
        external_source: l.external_source.clone(),
        external_id: l.external_id.clone(),
    }
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "credit_note_not_draft",
            format!(
                "only draft credit notes can be modified (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    let existing_lines = credit_notes::list_lines(&mut cx.tx, before.id).await?;
    let existing_refs = ExistingRefs::from_lines(&existing_lines);

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let contact_name = ensure_contact(cx, contact_id, contact_id == before.contact_id).await?;

    let credit_note_number = match input.credit_note_number {
        Some(raw) => {
            invoice::normalize_optional_text(raw.as_deref(), "credit_note_number", MAX_CREDIT_NOTE_NUMBER_CHARS)
                .map_err(inv_validation_err)?
        }
        None => before.credit_note_number.clone(),
    };
    let issue_date = input.issue_date.unwrap_or(before.issue_date);
    let currency = match input.currency {
        Some(ref raw) => invoice::normalize_currency(Some(raw)).map_err(inv_validation_err)?,
        None => before.currency.clone(),
    };
    let reason = match input.reason {
        Some(raw) => {
            invoice::normalize_optional_text(raw.as_deref(), "reason", MAX_REASON_CHARS).map_err(inv_validation_err)?
        }
        None => before.reason.clone(),
    };
    let notes = match input.notes {
        Some(raw) => {
            invoice::normalize_optional_text(raw.as_deref(), "notes", MAX_NOTES_CHARS).map_err(inv_validation_err)?
        }
        None => before.notes.clone(),
    };
    let refunded_payment_id = input.refunded_payment_id.unwrap_or(before.refunded_payment_id);
    if let Some(pid) = refunded_payment_id
        && refunded_payment_id != before.refunded_payment_id
    {
        ensure_refunded_payment(cx, pid).await?;
    }
    let originated_from = match input.originated_from {
        Some(raw) => invoice::normalize_optional_text(raw.as_deref(), "originated_from", MAX_ORIGINATED_FROM_CHARS)
            .map_err(inv_validation_err)?,
        None => before.originated_from.clone(),
    };
    let external_source = match input.external_source {
        Some(raw) => invoice::normalize_optional_text(raw.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(inv_validation_err)?,
        None => before.external_source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => invoice::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(inv_validation_err)?,
        None => before.external_id.clone(),
    };

    let mut rate_cache = HashMap::new();
    let (prepared_lines, totals, lines_changed) = match input.lines {
        Some(raw_lines) => {
            let (mut prepared, totals) =
                resolve_and_compute_lines(cx, raw_lines, &existing_refs, &mut rate_cache).await?;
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
                    Some(tid) => Some(ensure_sales_tax_rate(cx, tid, true, &mut rate_cache).await?),
                    None => None,
                };
                calc_inputs.push(InvoiceLineCalcInput {
                    quantity: line.quantity,
                    unit_price: line.unit_price_cents,
                    tax_rate_millipercent: rate,
                });
            }
            let totals = credit_note::calculate_credit_note_totals(&calc_inputs, Cents::ZERO, CreditNoteStatus::Draft)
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
                        description: l.description.clone(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: c.amount,
                        tax_rate_id: l.tax_rate_id,
                        tax_amount_cents: c.tax_amount,
                        revenue_account_id: l.revenue_account_id,
                        external_source: l.external_source.clone(),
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
    record_change(
        &mut changes,
        "credit_note_number",
        &before.credit_note_number,
        &credit_note_number,
    );
    record_change(&mut changes, "issue_date", &before.issue_date, &issue_date);
    record_change(&mut changes, "currency", &before.currency, &currency);
    record_change(&mut changes, "reason", &before.reason, &reason);
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(
        &mut changes,
        "refunded_payment_id",
        &before.refunded_payment_id,
        &refunded_payment_id,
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
        return Err(CommandError::NoChange("credit_note.update"));
    }

    let replacement_refs: Option<Vec<NewCreditNoteLine<'_>>> = prepared_lines.as_ref().map(|pl| {
        pl.iter()
            .map(|l| NewCreditNoteLine {
                position: l.position,
                description: &l.description,
                quantity: l.quantity,
                unit_price_cents: l.unit_price_cents,
                amount_cents: l.amount_cents,
                tax_rate_id: l.tax_rate_id,
                tax_amount_cents: l.tax_amount_cents,
                revenue_account_id: l.revenue_account_id,
                external_source: l.external_source.as_deref(),
                external_id: l.external_id.as_deref(),
            })
            .collect()
    });

    let (updated, stored_lines) = credit_notes::update_draft(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateDraftCreditNote {
            contact_id,
            credit_note_number: credit_note_number.as_deref(),
            issue_date,
            currency: &currency,
            reason: reason.as_deref(),
            notes: notes.as_deref(),
            subtotal_cents: totals.subtotal,
            tax_cents: totals.tax,
            total_cents: totals.total,
            balance_remaining_cents: totals.balance_remaining,
            refunded_payment_id,
            originated_from: originated_from.as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        replacement_refs.as_deref(),
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("credit_note_not_draft", "credit note is no longer a draft", Map::new())
    })?;

    let detail = SerializedCreditNoteDetail {
        credit_note: serialize_credit_note(updated.clone(), contact_name),
        lines: stored_lines
            .into_iter()
            .map(|l| serialize_line(l, &rate_cache))
            .collect(),
        applications: Vec::new(),
        application_history: Vec::new(),
    };

    cx.emit(
        "credit_note.updated",
        Some(updated.id),
        json!({ "credit_note_id": updated.id, "changes": changes }),
    )
    .await?;

    Ok(json!({ "credit_note": detail }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "credit_note_not_draft",
            format!(
                "only draft credit notes can be deleted (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    if !credit_notes::delete_draft(&mut cx.tx, before.id)
        .await
        .map_err(write_err)?
    {
        return Err(CommandError::conflict_with(
            "credit_note_not_draft",
            "credit note is no longer a draft",
            Map::new(),
        ));
    }

    cx.emit(
        "credit_note.deleted",
        Some(before.id),
        json!({
            "credit_note_id": before.id,
            "contact_id": before.contact_id,
            "credit_note_number": before.credit_note_number,
            "total_cents": before.total_cents,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "credit_note_id": before.id,
    }))
}

// ── Posting & GL backfill ─────────────────────────────────────────────────────

struct ResolvedTax {
    rate_millipercent: i32,
    collected_account_id: Option<Uuid>,
}

async fn resolve_tax_accounts_for_lines(
    cx: &mut Cx<'_>,
    lines: &[CreditNoteLine],
) -> Result<HashMap<Uuid, ResolvedTax>, CommandError> {
    let mut tax_cache: HashMap<Uuid, ResolvedTax> = HashMap::new();
    for line in lines {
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
            tax_cache.insert(
                tid,
                ResolvedTax {
                    rate_millipercent: tr.rate_millipercent,
                    collected_account_id,
                },
            );
        }
    }
    Ok(tax_cache)
}

struct PostGlParams<'a> {
    credit_note_number: &'a str,
    contact_id: Uuid,
    customer_name: &'a str,
    issue_date: NaiveDate,
    total_cents: Cents,
    fallback_tax_cents: Cents,
    posting_lines: &'a [CreditNotePostingLine],
}

async fn post_gl_entry_for_credit_note(
    cx: &mut Cx<'_>,
    params: PostGlParams<'_>,
) -> Result<(Uuid, NaiveDate, Value), CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(ledger_start_date) = company_settings.ledger_start_date else {
        return Err(CommandError::refused(
            "ledger_start_date_missing",
            "opening balances must be saved before posting credit notes",
        ));
    };

    let built = credit_note::build_posting_entry(&CreditNotePostingInput {
        credit_note_number: params.credit_note_number,
        customer_name: params.customer_name,
        contact_id: params.contact_id,
        issue_date: params.issue_date,
        ledger_start_date,
        total_cents: params.total_cents,
        fallback_tax_cents: params.fallback_tax_cents,
        lines: params.posting_lines,
        accounts: CreditNotePostingAccounts {
            ar_account_id: company_settings.ar_account_id,
            default_revenue_account_id: company_settings.default_revenue_account_id,
            tax_payable_account_id: company_settings.tax_payable_account_id,
        },
    })
    .map_err(posting_err)?;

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
        })).collect::<Vec<_>>(),
    });

    Ok((posted_je.id, posted_je.entry_date, je_summary))
}

async fn post(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if !before.status.is_draft() {
        return Err(CommandError::conflict_with(
            "credit_note_not_draft",
            format!("credit note is not a draft (current status: {})", before.status),
            Map::new(),
        ));
    }

    let existing_lines = credit_notes::list_lines(&mut cx.tx, before.id).await?;
    if existing_lines.is_empty() {
        return Err(posting_err(CreditNotePostingError::EmptyCreditNote));
    }

    let contact = contacts::get_by_id(&mut cx.tx, before.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "contact not found"))?;

    let tax_cache = resolve_tax_accounts_for_lines(cx, &existing_lines).await?;

    let is_external = before.external_source.is_some();
    let (subtotal_cents, tax_cents, total_cents, balance_remaining_cents, line_updates, line_amounts, line_taxes) =
        if is_external {
            let mut updates = Vec::with_capacity(existing_lines.len());
            let mut amounts = Vec::with_capacity(existing_lines.len());
            let mut taxes = Vec::with_capacity(existing_lines.len());
            for line in &existing_lines {
                let snapshot = line
                    .tax_rate_id
                    .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent))
                    .or(line.tax_rate_millipercent_snapshot);
                updates.push(CreditNoteLinePostUpdate {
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
                before.balance_remaining_cents,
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
            let computed = credit_note::calculate_credit_note_totals(
                &calc_inputs,
                before.amount_applied_cents,
                CreditNoteStatus::Posted,
            )
            .map_err(calc_err)?;

            let mut updates = Vec::with_capacity(existing_lines.len());
            let mut amounts = Vec::with_capacity(existing_lines.len());
            let mut taxes = Vec::with_capacity(existing_lines.len());
            for (line, comp) in existing_lines.iter().zip(computed.lines.iter()) {
                let snapshot = line
                    .tax_rate_id
                    .and_then(|tid| tax_cache.get(&tid).map(|t| t.rate_millipercent));
                updates.push(CreditNoteLinePostUpdate {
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
                computed.balance_remaining,
                updates,
                amounts,
                taxes,
            )
        };

    // Assign sequential CN- number from shared invoice_sequences row only when blank.
    let credit_note_number = match before.credit_note_number {
        Some(existing) => existing,
        None => credit_notes::next_credit_note_number(&mut cx.tx, cx.company_id, cx.now)
            .await
            .map_err(write_err)?,
    };

    let posting_lines: Vec<CreditNotePostingLine> = existing_lines
        .iter()
        .enumerate()
        .map(|(idx, line)| CreditNotePostingLine {
            description: line.description.clone(),
            amount_cents: line_amounts[idx],
            tax_amount_cents: line_taxes[idx],
            tax_collected_account_id: line
                .tax_rate_id
                .and_then(|tid| tax_cache.get(&tid).and_then(|t| t.collected_account_id)),
            revenue_account_id: line.revenue_account_id,
        })
        .collect();

    let (je_id, entry_date, je_summary) = post_gl_entry_for_credit_note(
        cx,
        PostGlParams {
            credit_note_number: &credit_note_number,
            contact_id: before.contact_id,
            customer_name: &contact.name,
            issue_date: before.issue_date,
            total_cents,
            fallback_tax_cents: if is_external { tax_cents } else { Cents::ZERO },
            posting_lines: &posting_lines,
        },
    )
    .await?;

    // Persist line snapshots & recalculated amounts while credit note is still draft.
    credit_notes::update_lines_for_posting(&mut cx.tx, &line_updates, cx.now)
        .await
        .map_err(write_err)?;

    let posted = credit_notes::mark_posted(
        &mut cx.tx,
        before.id,
        PostCreditNoteUpdate {
            credit_note_number: &credit_note_number,
            subtotal_cents,
            tax_cents,
            total_cents,
            balance_remaining_cents,
            journal_entry_id: je_id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("credit_note_not_draft", "credit note is no longer a draft", Map::new())
    })?;

    cx.emit(
        "credit_note_posted",
        Some(posted.id),
        json!({
            "credit_note_id": posted.id,
            "credit_note_number": posted.credit_note_number,
            "contact_id": posted.contact_id,
            "journal_entry_id": je_id,
            "entry_date": entry_date,
            "total_cents": posted.total_cents,
            "balance_remaining_cents": posted.balance_remaining_cents,
        }),
    )
    .await?;

    // SEAM(#72): Credit note PDF generation and email delivery (`send_credit_note`)
    // belong to #72. Posting intentionally does NOT send email so credit notes
    // can be posted silently; delivery is triggered explicitly in #72.

    let detail = load_credit_note_detail(cx, posted.id).await?;
    Ok(json!({
        "credit_note": detail,
        "journal_entry": je_summary,
        "would_credit_ar_minor": posted.total_cents,
    }))
}

async fn post_gl(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if before.status != CreditNoteStatus::Posted {
        return Err(CommandError::conflict_with(
            "credit_note_not_posted",
            format!(
                "only posted credit notes can backfill a GL entry (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    if before.journal_entry_id.is_some() {
        return Err(CommandError::conflict_with(
            "credit_note_already_has_journal_entry",
            "credit note already has a linked journal entry",
            Map::new(),
        ));
    }

    let existing_lines = credit_notes::list_lines(&mut cx.tx, before.id).await?;
    if existing_lines.is_empty() {
        return Err(posting_err(CreditNotePostingError::EmptyCreditNote));
    }

    let contact = contacts::get_by_id(&mut cx.tx, before.contact_id)
        .await?
        .ok_or_else(|| CommandError::refused("contact_not_found", "contact not found"))?;

    let tax_cache = resolve_tax_accounts_for_lines(cx, &existing_lines).await?;
    let credit_note_number = before.credit_note_number.as_deref().unwrap_or("");

    let posting_lines: Vec<CreditNotePostingLine> = existing_lines
        .iter()
        .map(|line| CreditNotePostingLine {
            description: line.description.clone(),
            amount_cents: line.amount_cents,
            tax_amount_cents: line.tax_amount_cents,
            tax_collected_account_id: line
                .tax_rate_id
                .and_then(|tid| tax_cache.get(&tid).and_then(|t| t.collected_account_id)),
            revenue_account_id: line.revenue_account_id,
        })
        .collect();

    let (je_id, entry_date, je_summary) = post_gl_entry_for_credit_note(
        cx,
        PostGlParams {
            credit_note_number,
            contact_id: before.contact_id,
            customer_name: &contact.name,
            issue_date: before.issue_date,
            total_cents: before.total_cents,
            fallback_tax_cents: before.tax_cents,
            posting_lines: &posting_lines,
        },
    )
    .await?;

    let updated = credit_notes::attach_journal_entry(&mut cx.tx, before.id, je_id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| {
            CommandError::conflict_with(
                "credit_note_already_has_journal_entry",
                "credit note already has a linked journal entry or is no longer posted",
                Map::new(),
            )
        })?;

    cx.emit(
        "credit_note.gl_posted",
        Some(updated.id),
        json!({
            "credit_note_id": updated.id,
            "credit_note_number": updated.credit_note_number,
            "journal_entry_id": je_id,
            "entry_date": entry_date,
            "total_cents": updated.total_cents,
        }),
    )
    .await?;

    let detail = load_credit_note_detail(cx, updated.id).await?;
    Ok(json!({
        "credit_note": detail,
        "journal_entry": je_summary,
    }))
}

// ── Apply & Unapply ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyItemInput {
    invoice_id: Uuid,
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
        return Err(app_err(CreditApplicationError::NoApplications));
    }

    let mut unique_invoice_ids = Vec::with_capacity(input.applications.len());
    let mut seen_req = HashSet::with_capacity(input.applications.len());
    for item in &input.applications {
        if !seen_req.insert(item.invoice_id) {
            return Err(app_err(CreditApplicationError::DuplicateInvoice {
                invoice_id: item.invoice_id,
            }));
        }
        if item.amount_cents <= Cents::ZERO {
            return Err(app_err(CreditApplicationError::NonPositiveAmount));
        }
        unique_invoice_ids.push(item.invoice_id);
    }
    unique_invoice_ids.sort();

    // Canonical lock order: lock credit note FIRST, then invoices in
    // deterministic UUID ascending order to prevent deadlocks.
    let cn = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    let locked_invoices = invoices::get_many_for_update(&mut cx.tx, &unique_invoice_ids).await?;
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

    let existing_apps = credit_notes::list_active_applications_for_credit_note(&mut cx.tx, cn.id).await?;
    let already_applied = Cents(existing_apps.iter().map(|a| a.amount_cents.0).sum());
    let existing_active_invoice_ids: HashSet<Uuid> = existing_apps.into_iter().map(|a| a.invoice_id).collect();

    let mut targets = Vec::with_capacity(input.applications.len());
    for item in &input.applications {
        let inv = invoice_by_id[&item.invoice_id];
        let active_payments = payments::active_applied_sum_for_invoice(&mut cx.tx, inv.id).await?;
        let active_credits = credit_notes::active_applied_sum_for_invoice(&mut cx.tx, inv.id).await?;
        targets.push(CreditApplicationTarget {
            invoice_id: inv.id,
            amount: item.amount_cents,
            invoice_status: inv.status,
            invoice_contact_id: inv.contact_id,
            invoice_total_cents: inv.total_cents,
            invoice_active_payments_cents: active_payments,
            invoice_active_credits_cents: active_credits,
        });
    }

    let _batch_total = credit_note::validate_application_batch(
        cn.status,
        cn.contact_id,
        cn.total_cents,
        already_applied,
        &existing_active_invoice_ids,
        &targets,
    )
    .map_err(app_err)?;

    // An application is dated when it is made (Rails: `created_at`), never
    // the credit note's issue date, which can predate the invoice.
    let applied_on = input.applied_on.unwrap_or_else(|| cx.now.date_naive());
    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let mut applied_rows = Vec::with_capacity(input.applications.len());
    let mut event_apps = Vec::with_capacity(input.applications.len());

    for item in &input.applications {
        let inv = invoice_by_id[&item.invoice_id];
        let balance_before = inv.balance_due_cents;

        let created_app = credit_notes::create_application(
            &mut cx.tx,
            cx.company_id,
            NewCreditNoteApplication {
                credit_note_id: cn.id,
                invoice_id: inv.id,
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

        // Update invoice paid/balance ONLY (never document totals).
        let updated_inv = payment_cmd::recompute_and_save_invoice_balances(cx, inv).await?;

        applied_rows.push(json!({
            "id": created_app.id,
            "invoice_id": inv.id,
            "invoice_number": inv.invoice_number,
            "applied_on": applied_on,
            "amount_cents": item.amount_cents,
            "balance_before_cents": balance_before,
            "balance_after_cents": updated_inv.balance_due_cents,
        }));

        event_apps.push(json!({
            "application_id": created_app.id,
            "invoice_id": inv.id,
            "amount_cents": item.amount_cents,
            "applied_on": applied_on,
        }));
    }

    // Recompute credit note's applied and remaining balances.
    let new_applied = credit_notes::active_applied_sum_for_credit_note(&mut cx.tx, cn.id).await?;
    let recomputed_cn =
        credit_note::recompute_credit_note_balances(cn.total_cents, cn.status, new_applied).map_err(calc_err)?;
    credit_notes::update_application_balances(
        &mut cx.tx,
        cn.id,
        recomputed_cn.amount_applied_cents,
        recomputed_cn.balance_remaining_cents,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("credit_note_not_posted", "credit note is no longer posted", Map::new())
    })?;

    // Applying posts NO journal entry: A/R was already credited at issue.
    cx.emit(
        "credit_note_applied",
        Some(cn.id),
        json!({
            "credit_note_id": cn.id,
            "applications": event_apps,
            "amount_applied_cents": recomputed_cn.amount_applied_cents,
            "balance_remaining_cents": recomputed_cn.balance_remaining_cents,
        }),
    )
    .await?;

    let detail = load_credit_note_detail(cx, cn.id).await?;
    Ok(json!({
        "credit_note": detail,
        "applications": applied_rows,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnapplyInput {
    application_id: Uuid,
    reason: Option<String>,
}

async fn unapply(cx: &mut Cx<'_>, input: UnapplyInput) -> Result<Value, CommandError> {
    let reason = invoice::normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_CHARS)
        .map_err(inv_validation_err)?
        .unwrap_or_else(|| END_REASON_UNAPPLIED.to_owned());
    unapply_with_date(cx, input.application_id, reason, None).await
}

async fn unapply_with_date(
    cx: &mut Cx<'_>,
    application_id: Uuid,
    reason: String,
    explicit_voided_on: Option<NaiveDate>,
) -> Result<Value, CommandError> {
    let app = credit_notes::get_application_by_id(&mut cx.tx, application_id)
        .await?
        .ok_or(CommandError::NotFound("credit_note_application"))?;

    // Canonical lock order: credit note FIRST, then invoice.
    let cn = credit_notes::get_for_update(&mut cx.tx, app.credit_note_id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;
    let invoice_row = invoices::get_for_update(&mut cx.tx, app.invoice_id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    if cn.status == CreditNoteStatus::Void {
        return Err(CommandError::conflict_with(
            "credit_note_void",
            "cannot unapply from a void credit note",
            Map::new(),
        ));
    }

    // Re-read after locking credit note so concurrent unapply cannot double-void.
    let fresh_app = credit_notes::get_application_by_id(&mut cx.tx, application_id)
        .await?
        .ok_or(CommandError::NotFound("credit_note_application"))?;
    if fresh_app.status != ApplicationStatus::Active {
        return Err(CommandError::conflict_with(
            "application_already_voided",
            "credit note application is already voided",
            Map::new(),
        ));
    }

    let voided_on = explicit_voided_on
        .unwrap_or_else(|| cx.now.date_naive())
        .max(fresh_app.applied_on);
    period_cmd::ensure_date_not_in_closed_period(cx, voided_on).await?;

    let (voided_by_kind, voided_by_id) = actor_identity(cx.actor);
    let voided_app = credit_notes::void_application(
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
            "credit note application is already voided",
            Map::new(),
        )
    })?;

    // Recompute invoice paid/balance due and credit note applied/remaining.
    let updated_invoice = payment_cmd::recompute_and_save_invoice_balances(cx, &invoice_row).await?;
    let remaining_applied = credit_notes::active_applied_sum_for_credit_note(&mut cx.tx, cn.id).await?;
    let recomputed_cn =
        credit_note::recompute_credit_note_balances(cn.total_cents, cn.status, remaining_applied).map_err(calc_err)?;
    credit_notes::update_application_balances(
        &mut cx.tx,
        cn.id,
        recomputed_cn.amount_applied_cents,
        recomputed_cn.balance_remaining_cents,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or_else(|| {
        CommandError::conflict_with("credit_note_not_posted", "credit note is no longer posted", Map::new())
    })?;

    cx.emit(
        "credit_note.unapplied",
        Some(cn.id),
        json!({
            "credit_note_id": cn.id,
            "application_id": voided_app.id,
            "invoice_id": updated_invoice.id,
            "amount_cents": voided_app.amount_cents,
            "reason": reason,
        }),
    )
    .await?;

    let detail = load_credit_note_detail(cx, cn.id).await?;
    Ok(json!({
        "credit_note": detail,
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

// ── Void ──────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidInput {
    id: Uuid,
    reversal_date: Option<NaiveDate>,
}

async fn void(cx: &mut Cx<'_>, input: VoidInput) -> Result<Value, CommandError> {
    let before = credit_notes::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if before.status != CreditNoteStatus::Posted {
        return Err(CommandError::conflict_with(
            "credit_note_not_posted",
            format!(
                "only posted credit notes can be voided (current status: {})",
                before.status
            ),
            Map::new(),
        ));
    }

    let has_active = credit_notes::has_active_applications(&mut cx.tx, before.id).await?;
    if has_active || before.amount_applied_cents.is_positive() {
        return Err(CommandError::refused(
            "credit_note_has_applications",
            "credit note has amounts applied; unapply first",
        ));
    }

    // Reverse the posted journal entry through the canonical journal reversal
    // code and the single period rule.
    let mut reversal_entry_id = None;
    if let Some(je_id) = before.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
    {
        match je.status {
            EntryStatus::Posted if je.reversed_by_id.is_none() => {
                let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or(CommandError::NotFound("period"))?;
                if orig_period.status.accepts_edits() && input.reversal_date.is_none() {
                    let (_updated_orig, reversal) =
                        journal_cmd::reverse_entry_in_tx(cx, je, &orig_period, None).await?;
                    reversal_entry_id = Some(reversal.id);
                } else {
                    let rev_date = input.reversal_date.unwrap_or_else(|| cx.now.date_naive());
                    let rev_period = period_cmd::find_or_create_open_period_for_date(cx, rev_date).await?;
                    let (_updated_orig, reversal) =
                        journal_cmd::reverse_entry_in_tx(cx, je, &rev_period, Some(rev_date)).await?;
                    reversal_entry_id = Some(reversal.id);
                }
            }
            EntryStatus::Reversed => {
                reversal_entry_id = je.reversed_by_id;
            }
            _ => {}
        }
    }

    let voided = credit_notes::mark_void(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or_else(|| {
            CommandError::conflict_with("credit_note_not_posted", "credit note is no longer posted", Map::new())
        })?;

    cx.emit(
        "credit_note_voided",
        Some(voided.id),
        json!({
            "credit_note_id": voided.id,
            "credit_note_number": voided.credit_note_number,
            "contact_id": voided.contact_id,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "voided_at": voided.voided_at,
        }),
    )
    .await?;

    let detail = load_credit_note_detail(cx, voided.id).await?;
    Ok(json!({
        "credit_note": detail,
        "reversal_entry_id": reversal_entry_id,
    }))
}

// ── Internal helpers for customer payment refunds (#75) ───────────────────────

pub(crate) struct RefundCreditNoteParams<'a> {
    pub contact_id: Uuid,
    pub payment_id: Uuid,
    pub payment_reference: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub amount_cents: Cents,
    pub reason: Option<&'a str>,
    pub applications: Vec<(Uuid, Cents)>,
}

/// Creates, posts, and applies a concession credit note for a customer payment
/// refund inside the caller's transaction, reusing the canonical `create`,
/// `post`, and `apply` credit note paths.
pub(crate) async fn issue_and_apply_for_refund(
    cx: &mut Cx<'_>,
    params: RefundCreditNoteParams<'_>,
) -> Result<(Uuid, Value), CommandError> {
    let label = params
        .payment_reference
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| params.payment_id.to_string());
    let reason_trimmed = params.reason.map(str::trim).filter(|s| !s.is_empty());
    let line_description = reason_trimmed.unwrap_or("Refund").to_owned();
    let notes = Some(
        reason_trimmed
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Refund of payment {label}")),
    );

    let created = create(
        cx,
        CreateInput {
            contact_id: params.contact_id,
            credit_note_number: None,
            issue_date: params.issue_date,
            currency: Some(params.currency.to_owned()),
            reason: reason_trimmed.map(str::to_owned),
            notes,
            refunded_payment_id: Some(params.payment_id),
            originated_from: None,
            external_source: None,
            external_id: None,
            lines: vec![LineInput {
                description: line_description,
                quantity: None,
                unit_price_cents: params.amount_cents,
                position: Some(1),
                tax_rate_id: None,
                revenue_account_id: None,
                external_source: None,
                external_id: None,
            }],
        },
    )
    .await?;

    let cn_id: Uuid = created["credit_note"]["id"]
        .as_str()
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("credit_note.create missing id")))?
        .parse()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid credit_note id: {e}")))?;

    post(cx, IdInput { id: cn_id }).await?;

    if !params.applications.is_empty() {
        let app_inputs = params
            .applications
            .into_iter()
            .map(|(invoice_id, amount_cents)| ApplyItemInput {
                invoice_id,
                amount_cents,
            })
            .collect();
        apply(
            cx,
            ApplyInput {
                id: cn_id,
                applications: app_inputs,
                applied_on: Some(params.issue_date),
            },
        )
        .await?;
    }

    let detail = load_credit_note_detail(cx, cn_id).await?;
    let detail_json = serde_json::to_value(&detail).map_err(|e| CommandError::Internal(e.into()))?;
    Ok((cn_id, detail_json))
}

/// Unapplies all active applications on a refund's concession credit note and
/// voids the credit note in place, refusing if the credit note's journal entry
/// period is closed.
pub(crate) async fn unapply_and_void_for_refund(
    cx: &mut Cx<'_>,
    credit_note_id: Uuid,
    reason: &str,
) -> Result<Option<Uuid>, CommandError> {
    let cn = credit_notes::get_for_update(&mut cx.tx, credit_note_id)
        .await?
        .ok_or(CommandError::NotFound("credit_note"))?;

    if cn.status == CreditNoteStatus::Void {
        return Ok(None);
    }

    // Refuse in a closed period rather than void-reversing into a later period.
    if let Some(je_id) = cn.journal_entry_id
        && let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await?
        && je.status == EntryStatus::Posted
        && je.reversed_by_id.is_none()
    {
        let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
            .await?
            .ok_or(CommandError::NotFound("period"))?;
        if !orig_period.status.accepts_edits() {
            return Err(CommandError::refused(
                "period_closed",
                "cannot void refund credit note because its accounting period is closed",
            ));
        }
    }

    let active_apps = credit_notes::list_active_applications_for_credit_note(&mut cx.tx, cn.id).await?;
    for app in active_apps {
        unapply_with_date(cx, app.id, reason.to_owned(), Some(cn.issue_date)).await?;
    }

    let voided = void(
        cx,
        VoidInput {
            id: cn.id,
            reversal_date: None,
        },
    )
    .await?;

    let reversal_entry_id = voided["reversal_entry_id"]
        .as_str()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid reversal_entry_id: {e}")))?;

    Ok(reversal_entry_id)
}
