use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::{PostingLifecycleStatus, TransactionStatus};
use visibooks_domain::ledger::{EntryStatus, EntryType};
use visibooks_domain::loan::{
    self, ActivationOpeningInput, DayCountConvention, LastPaymentSummary, LoanAccountTypes, LoanDirection, LoanError,
    LoanStatus, LoanSummary, LoanTerms, NextUnpaidPeriod, SchedulePeriod,
};
use visibooks_domain::loan_payment::{
    self, AutoMatchInput, EscrowChangePoint, LoanPaymentLifecycleStatus, PaymentJournalLinesInput, PaymentSplit,
    PaymentSplitInput, RecastInput, RecordedPaymentRef,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::bank_transactions::{self, ClosePostingLink, OpenPostingLink, WriteError as BankTxnWriteError};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::{self as store_journal, JournalEntryRow, JournalLineRow};
use visibooks_store::loan_payments::{
    self as store_lp, EscrowChangeRow, LoanPaymentRow, NewLoanPayment, WriteError as LpWriteError,
};
use visibooks_store::loans::{self as store_loans, LoanRow, LoanSchedulePeriodRow, NewLoan, UpdateLiveLoan};
use visibooks_store::opening_balances;
use visibooks_store::periods::{self, PeriodError};

use super::escrow_change::serialize_escrow_change;
use super::journal::{CreateEntryParams, LineInput, create_entry_in_tx, reverse_entry_in_tx, validate_and_post_draft};
use super::{CommandError, Cx, ledger as ledger_cmd, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "loan.list" => list(cx, parse(input)?).await,
        "loan.get" => get(cx, parse(input)?).await,
        "loan.create" => create(cx, parse(input)?).await,
        "loan.update" => update(cx, parse(input)?).await,
        "loan.activate" => activate(cx, parse(input)?).await,
        "loan.delete" => delete(cx, parse(input)?).await,
        "loan.record_payment" => record_payment(cx, parse(input)?).await,
        "loan.void_payment" => void_payment(cx, parse(input)?).await,
        "loan.scan_payments" => scan_payments(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn loan_err(e: LoanError) -> CommandError {
    CommandError::refused(e.code, e.message)
}

fn normalize_optional_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<LoanStatus>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
    until: Option<NaiveDate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    lender_name: Option<String>,
    #[serde(default)]
    direction: LoanDirection,
    #[serde(default)]
    day_count_convention: DayCountConvention,
    principal_minor: Cents,
    annual_rate_millipercent: i32,
    term_months: Option<i32>,
    #[serde(default)]
    interest_only_months: i32,
    amortization_months: Option<i32>,
    origination_date: NaiveDate,
    first_payment_date: NaiveDate,
    original_amount_minor: Option<Cents>,
    stub_interest_minor: Option<Cents>,
    stub_interest_date: Option<NaiveDate>,
    payment_override_minor: Option<Cents>,
    checkpoint_date: Option<NaiveDate>,
    monthly_escrow_minor: Option<Cents>,
    escrow_checkpoint_minor: Option<Cents>,
    liability_account_id: Uuid,
    interest_account_id: Uuid,
    cash_account_id: Uuid,
    escrow_account_id: Option<Uuid>,
    notes: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    lender_name: Option<Option<String>>,
    direction: Option<LoanDirection>,
    day_count_convention: Option<DayCountConvention>,
    principal_minor: Option<Cents>,
    annual_rate_millipercent: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    term_months: Option<Option<i32>>,
    interest_only_months: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    amortization_months: Option<Option<i32>>,
    origination_date: Option<NaiveDate>,
    first_payment_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    original_amount_minor: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    stub_interest_minor: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    stub_interest_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    payment_override_minor: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    checkpoint_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    monthly_escrow_minor: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    escrow_checkpoint_minor: Option<Option<Cents>>,
    liability_account_id: Option<Uuid>,
    interest_account_id: Option<Uuid>,
    cash_account_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    escrow_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
}

impl UpdateInput {
    /// Returns field names that were explicitly provided in the update payload
    /// and are locked once a loan is `active` or `closed`.
    fn locked_fields_provided(&self) -> Vec<&'static str> {
        let mut locked = Vec::new();
        if self.name.is_some() {
            locked.push("name");
        }
        if self.lender_name.is_some() {
            locked.push("lender_name");
        }
        if self.direction.is_some() {
            locked.push("direction");
        }
        if self.day_count_convention.is_some() {
            locked.push("day_count_convention");
        }
        if self.principal_minor.is_some() {
            locked.push("principal_minor");
        }
        if self.annual_rate_millipercent.is_some() {
            locked.push("annual_rate_millipercent");
        }
        if self.term_months.is_some() {
            locked.push("term_months");
        }
        if self.interest_only_months.is_some() {
            locked.push("interest_only_months");
        }
        if self.amortization_months.is_some() {
            locked.push("amortization_months");
        }
        if self.origination_date.is_some() {
            locked.push("origination_date");
        }
        if self.first_payment_date.is_some() {
            locked.push("first_payment_date");
        }
        if self.original_amount_minor.is_some() {
            locked.push("original_amount_minor");
        }
        if self.stub_interest_minor.is_some() {
            locked.push("stub_interest_minor");
        }
        if self.stub_interest_date.is_some() {
            locked.push("stub_interest_date");
        }
        if self.payment_override_minor.is_some() {
            locked.push("payment_override_minor");
        }
        if self.checkpoint_date.is_some() {
            locked.push("checkpoint_date");
        }
        if self.monthly_escrow_minor.is_some() {
            locked.push("monthly_escrow_minor");
        }
        if self.escrow_checkpoint_minor.is_some() {
            locked.push("escrow_checkpoint_minor");
        }
        locked
    }
}

async fn validate_loan_accounts(
    cx: &mut Cx<'_>,
    direction: LoanDirection,
    liability_account_id: Uuid,
    interest_account_id: Uuid,
    cash_account_id: Uuid,
    escrow_account_id: Option<Uuid>,
) -> Result<(), CommandError> {
    let mut ids = vec![liability_account_id, interest_account_id, cash_account_id];
    if let Some(eid) = escrow_account_id {
        ids.push(eid);
    }
    ids.sort();
    ids.dedup();

    let found = accounts::get_many_by_ids(&mut cx.tx, &ids).await?;
    let by_id: HashMap<Uuid, Account> = found.into_iter().map(|a| (a.id, a)).collect();

    let lookup = |field: &str, id: Uuid| -> Result<&Account, CommandError> {
        let acct = by_id.get(&id).ok_or_else(|| {
            CommandError::refused(
                "account_not_found",
                format!("{field} account {id} not found in this company"),
            )
        })?;
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("{field} account {} ({}) is inactive", acct.number, acct.name),
            ));
        }
        Ok(acct)
    };

    let liability = lookup("liability_account_id", liability_account_id)?;
    let interest = lookup("interest_account_id", interest_account_id)?;
    let _cash = lookup("cash_account_id", cash_account_id)?;
    if let Some(eid) = escrow_account_id {
        let _escrow = lookup("escrow_account_id", eid)?;
    }

    loan::validate_account_types(
        direction,
        LoanAccountTypes {
            liability_account_type: liability.account_type,
            interest_account_type: interest.account_type,
            has_escrow_account: escrow_account_id.is_some(),
        },
    )
    .map_err(loan_err)?;

    Ok(())
}

#[derive(Serialize)]
struct SerializedLoan<'a> {
    id: Uuid,
    name: &'a str,
    lender_name: Option<&'a str>,
    direction: LoanDirection,
    status: LoanStatus,
    day_count_convention: DayCountConvention,
    principal_minor: Cents,
    annual_rate_millipercent: i32,
    term_months: Option<i32>,
    interest_only_months: i32,
    amortization_months: Option<i32>,
    origination_date: NaiveDate,
    first_payment_date: NaiveDate,
    payment_minor: Option<Cents>,
    original_amount_minor: Option<Cents>,
    stub_interest_minor: Option<Cents>,
    stub_interest_date: Option<NaiveDate>,
    payment_override_minor: Option<Cents>,
    checkpoint_date: Option<NaiveDate>,
    monthly_escrow_minor: Option<Cents>,
    current_monthly_escrow_minor: Cents,
    escrow_checkpoint_minor: Option<Cents>,
    liability_account_id: Uuid,
    interest_account_id: Uuid,
    cash_account_id: Uuid,
    cash_account: String,
    escrow_account_id: Option<Uuid>,
    notes: Option<&'a str>,
    activated_at: Option<DateTime<Utc>>,
    schedule_generated_at: Option<DateTime<Utc>>,
    schedule_version: i32,
    schedule_count: usize,
    payment_count: usize,
    remaining_balance_minor: Cents,
    periods_total: usize,
    periods_paid: usize,
    periods_due_unpaid: usize,
    due_unpaid_minor: Cents,
    next_unpaid: Option<&'a NextUnpaidPeriod>,
    last_payment: Option<&'a LastPaymentSummary>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_loan_with_summary(loan_row: &LoanRow, summary: &LoanSummary, payment_count: usize) -> Value {
    serde_json::to_value(SerializedLoan {
        id: loan_row.id,
        name: &loan_row.name,
        lender_name: loan_row.lender_name.as_deref(),
        direction: loan_row.direction,
        status: loan_row.status,
        day_count_convention: loan_row.day_count_convention,
        principal_minor: loan_row.principal_minor,
        annual_rate_millipercent: loan_row.annual_rate_millipercent,
        term_months: loan_row.term_months,
        interest_only_months: loan_row.interest_only_months,
        amortization_months: loan_row.amortization_months,
        origination_date: loan_row.origination_date,
        first_payment_date: loan_row.first_payment_date,
        payment_minor: loan_row.payment_minor,
        original_amount_minor: loan_row.original_amount_minor,
        stub_interest_minor: loan_row.stub_interest_minor,
        stub_interest_date: loan_row.stub_interest_date,
        payment_override_minor: loan_row.payment_override_minor,
        checkpoint_date: loan_row.checkpoint_date,
        monthly_escrow_minor: loan_row.monthly_escrow_minor,
        current_monthly_escrow_minor: summary.monthly_escrow_minor,
        escrow_checkpoint_minor: loan_row.escrow_checkpoint_minor,
        liability_account_id: loan_row.liability_account_id,
        interest_account_id: loan_row.interest_account_id,
        cash_account_id: loan_row.cash_account_id,
        cash_account: loan_row.cash_account_label(),
        escrow_account_id: loan_row.escrow_account_id,
        notes: loan_row.notes.as_deref(),
        activated_at: loan_row.activated_at,
        schedule_generated_at: loan_row.schedule_generated_at,
        schedule_version: loan_row.schedule_version,
        schedule_count: summary.periods_total,
        payment_count,
        remaining_balance_minor: summary.remaining_balance_minor,
        periods_total: summary.periods_total,
        periods_paid: summary.periods_paid,
        periods_due_unpaid: summary.periods_due_unpaid,
        due_unpaid_minor: summary.due_unpaid_minor,
        next_unpaid: summary.next_unpaid.as_ref(),
        last_payment: summary.last_payment.as_ref(),
        created_at: loan_row.created_at,
        updated_at: loan_row.updated_at,
    })
    .expect("SerializedLoan serialization is infallible")
}

fn serialize_schedule_period(
    sp: &LoanSchedulePeriodRow,
    monthly_escrow_minor: Option<Cents>,
    escrow_changes: &[EscrowChangePoint],
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), json!(sp.id));
    obj.insert("period_number".into(), json!(sp.period_number));
    obj.insert("due_date".into(), json!(sp.due_date));
    obj.insert("beginning_balance_minor".into(), json!(sp.beginning_balance_minor));
    obj.insert("payment_minor".into(), json!(sp.payment_minor));
    obj.insert("interest_minor".into(), json!(sp.interest_minor));
    obj.insert("principal_minor".into(), json!(sp.principal_minor));
    obj.insert("ending_balance_minor".into(), json!(sp.ending_balance_minor));
    let has_escrow = monthly_escrow_minor.is_some_and(Cents::is_positive) || !escrow_changes.is_empty();
    if has_escrow {
        let resolved = if sp.period_number == 0 {
            Cents::ZERO
        } else {
            loan_payment::resolve_escrow_for_date(monthly_escrow_minor, escrow_changes, sp.due_date)
        };
        obj.insert("resolved_escrow_minor".into(), json!(resolved));
    }
    Value::Object(obj)
}

fn compute_summary_for(
    loan_row: &LoanRow,
    periods: &[LoanSchedulePeriodRow],
    active_payments: &[LoanPaymentRow],
    escrow_changes: &[EscrowChangeRow],
    as_of: NaiveDate,
) -> LoanSummary {
    let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
    let payment_refs: Vec<RecordedPaymentRef> = active_payments.iter().map(LoanPaymentRow::to_recorded_ref).collect();
    let escrow_points: Vec<EscrowChangePoint> = escrow_changes.iter().map(EscrowChangeRow::to_point).collect();
    loan_payment::compute_loan_summary_with_escrow(
        loan_row.principal_minor,
        loan_row.monthly_escrow_minor,
        &escrow_points,
        &domain_periods,
        &payment_refs,
        as_of,
    )
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let rows = store_loans::list(&mut cx.tx, input.status).await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut periods_by_loan = store_loans::list_schedule_periods_for_loans(&mut cx.tx, &ids).await?;
    let mut payments_by_loan = store_lp::list_active_payments_for_loans(&mut cx.tx, &ids).await?;
    let mut escrow_by_loan = store_lp::list_escrow_changes_for_loans(&mut cx.tx, &ids).await?;
    let as_of = cx.now.date_naive();

    let loans: Vec<Value> = rows
        .iter()
        .map(|row| {
            let periods = periods_by_loan.remove(&row.id).unwrap_or_default();
            let payments = payments_by_loan.remove(&row.id).unwrap_or_default();
            let escrows = escrow_by_loan.remove(&row.id).unwrap_or_default();
            let summary = compute_summary_for(row, &periods, &payments, &escrows, as_of);
            serialize_loan_with_summary(row, &summary, payments.len())
        })
        .collect();

    Ok(json!({ "loans": loans }))
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = store_loans::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;
    let periods = store_loans::list_schedule_periods(&mut cx.tx, row.id).await?;
    let active_payments = store_lp::list_active_payments(&mut cx.tx, row.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, row.id).await?;
    let as_of = cx.now.date_naive();

    let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
    let payment_refs: Vec<RecordedPaymentRef> = active_payments.iter().map(LoanPaymentRow::to_recorded_ref).collect();
    let escrow_points: Vec<EscrowChangePoint> = escrow_changes.iter().map(EscrowChangeRow::to_point).collect();
    let paid_periods: HashSet<i32> = active_payments.iter().filter_map(|p| p.period_number).collect();

    let summary = loan_payment::compute_loan_summary_with_escrow(
        row.principal_minor,
        row.monthly_escrow_minor,
        &escrow_points,
        &domain_periods,
        &payment_refs,
        as_of,
    );
    let unpaid_periods = loan_payment::compute_unpaid_periods_with_escrow(
        row.monthly_escrow_minor,
        &escrow_points,
        &domain_periods,
        &paid_periods,
        as_of,
        input.until,
    );
    let schedule_periods: Vec<Value> = periods
        .iter()
        .map(|sp| serialize_schedule_period(sp, row.monthly_escrow_minor, &escrow_points))
        .collect();

    let expected_totals: HashSet<Cents> = unpaid_periods.iter().map(|u| u.expected_total_minor).collect();
    let candidate_transactions: Vec<Value> = if expected_totals.is_empty() {
        Vec::new()
    } else {
        store_lp::list_pending_transactions_for_cash_account(&mut cx.tx, row.cash_account_id, row.direction, Some(200))
            .await?
            .into_iter()
            .filter(|t| expected_totals.contains(&t.amount_cents.abs()))
            .map(|t| {
                json!({
                    "id": t.id,
                    "posted_on": t.posted_on,
                    "description": t.description,
                    "amount_minor": t.amount_cents,
                })
            })
            .collect()
    };

    let payments_json: Vec<Value> = active_payments.iter().map(serialize_loan_payment).collect();
    let escrow_changes_json: Vec<Value> = escrow_changes.iter().map(serialize_escrow_change).collect();

    Ok(json!({
        "loan": serialize_loan_with_summary(&row, &summary, active_payments.len()),
        "summary": summary,
        "schedule_periods": schedule_periods,
        "unpaid_periods": unpaid_periods,
        "payments": payments_json,
        "escrow_changes": escrow_changes_json,
        "candidate_transactions": candidate_transactions,
    }))
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = input.name.trim().to_owned();
    let lender_name = normalize_optional_text(input.lender_name.as_deref());
    let notes = normalize_optional_text(input.notes.as_deref());

    let terms = LoanTerms {
        name: name.clone(),
        lender_name: lender_name.clone(),
        direction: input.direction,
        day_count_convention: input.day_count_convention,
        principal_minor: input.principal_minor,
        annual_rate_millipercent: input.annual_rate_millipercent,
        term_months: input.term_months,
        interest_only_months: input.interest_only_months,
        amortization_months: input.amortization_months,
        origination_date: input.origination_date,
        first_payment_date: input.first_payment_date,
        original_amount_minor: input.original_amount_minor,
        stub_interest_minor: input.stub_interest_minor,
        stub_interest_date: input.stub_interest_date,
        payment_override_minor: input.payment_override_minor,
        checkpoint_date: input.checkpoint_date,
        monthly_escrow_minor: input.monthly_escrow_minor,
        escrow_checkpoint_minor: input.escrow_checkpoint_minor,
        has_escrow_account: input.escrow_account_id.is_some(),
        notes: notes.clone(),
    };

    // Validate terms & generate schedule BEFORE touching the database so a
    // failed schedule generation never leaves a partial loan behind.
    loan::validate_terms(&terms).map_err(loan_err)?;
    validate_loan_accounts(
        cx,
        input.direction,
        input.liability_account_id,
        input.interest_account_id,
        input.cash_account_id,
        input.escrow_account_id,
    )
    .await?;
    let schedule = loan::generate_schedule(&terms).map_err(loan_err)?;

    let created = store_loans::create(
        &mut cx.tx,
        cx.company_id,
        NewLoan {
            name: &name,
            lender_name: lender_name.as_deref(),
            direction: input.direction,
            day_count_convention: input.day_count_convention,
            principal_minor: input.principal_minor,
            annual_rate_millipercent: input.annual_rate_millipercent,
            term_months: input.term_months,
            interest_only_months: input.interest_only_months,
            amortization_months: input.amortization_months,
            origination_date: input.origination_date,
            first_payment_date: input.first_payment_date,
            original_amount_minor: input.original_amount_minor,
            stub_interest_minor: input.stub_interest_minor,
            stub_interest_date: input.stub_interest_date,
            payment_override_minor: input.payment_override_minor,
            checkpoint_date: input.checkpoint_date,
            monthly_escrow_minor: input.monthly_escrow_minor,
            escrow_checkpoint_minor: input.escrow_checkpoint_minor,
            liability_account_id: input.liability_account_id,
            interest_account_id: input.interest_account_id,
            cash_account_id: input.cash_account_id,
            escrow_account_id: input.escrow_account_id,
            notes: notes.as_deref(),
        },
        &schedule,
        cx.now,
    )
    .await?;

    cx.emit(
        "loan.created",
        Some(created.id),
        json!({
            "loan_id": created.id,
            "name": created.name,
            "direction": created.direction,
            "principal_minor": created.principal_minor,
            "payment_minor": created.payment_minor,
            "schedule_count": schedule.periods.len(),
        }),
    )
    .await?;

    let periods = store_loans::list_schedule_periods(&mut cx.tx, created.id).await?;
    let summary = compute_summary_for(&created, &periods, &[], &[], cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&created, &summary, 0),
        "schedule_periods": periods
            .iter()
            .map(|sp| serialize_schedule_period(sp, created.monthly_escrow_minor, &[]))
            .collect::<Vec<_>>(),
    }))
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store_loans::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    if before.status.is_locked() {
        return update_live(cx, &before, input).await;
    }

    let name = input
        .name
        .as_deref()
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| before.name.clone());
    let lender_name = match input.lender_name {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.lender_name.clone(),
    };
    let direction = input.direction.unwrap_or(before.direction);
    let day_count_convention = input.day_count_convention.unwrap_or(before.day_count_convention);
    let principal_minor = input.principal_minor.unwrap_or(before.principal_minor);
    let annual_rate_millipercent = input
        .annual_rate_millipercent
        .unwrap_or(before.annual_rate_millipercent);
    let term_months = input.term_months.unwrap_or(before.term_months);
    let interest_only_months = input.interest_only_months.unwrap_or(before.interest_only_months);
    let amortization_months = input.amortization_months.unwrap_or(before.amortization_months);
    let origination_date = input.origination_date.unwrap_or(before.origination_date);
    let first_payment_date = input.first_payment_date.unwrap_or(before.first_payment_date);
    let original_amount_minor = input.original_amount_minor.unwrap_or(before.original_amount_minor);
    let stub_interest_minor = input.stub_interest_minor.unwrap_or(before.stub_interest_minor);
    let stub_interest_date = input.stub_interest_date.unwrap_or(before.stub_interest_date);
    let payment_override_minor = input.payment_override_minor.unwrap_or(before.payment_override_minor);
    let checkpoint_date = input.checkpoint_date.unwrap_or(before.checkpoint_date);
    let monthly_escrow_minor = input.monthly_escrow_minor.unwrap_or(before.monthly_escrow_minor);
    let escrow_checkpoint_minor = input.escrow_checkpoint_minor.unwrap_or(before.escrow_checkpoint_minor);
    let liability_account_id = input.liability_account_id.unwrap_or(before.liability_account_id);
    let interest_account_id = input.interest_account_id.unwrap_or(before.interest_account_id);
    let cash_account_id = input.cash_account_id.unwrap_or(before.cash_account_id);
    let escrow_account_id = input.escrow_account_id.unwrap_or(before.escrow_account_id);
    let notes = match input.notes {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.notes.clone(),
    };

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name);
    record_change(&mut changes, "lender_name", &before.lender_name, &lender_name);
    record_change(&mut changes, "direction", &before.direction, &direction);
    record_change(
        &mut changes,
        "day_count_convention",
        &before.day_count_convention,
        &day_count_convention,
    );
    record_change(
        &mut changes,
        "principal_minor",
        &before.principal_minor,
        &principal_minor,
    );
    record_change(
        &mut changes,
        "annual_rate_millipercent",
        &before.annual_rate_millipercent,
        &annual_rate_millipercent,
    );
    record_change(&mut changes, "term_months", &before.term_months, &term_months);
    record_change(
        &mut changes,
        "interest_only_months",
        &before.interest_only_months,
        &interest_only_months,
    );
    record_change(
        &mut changes,
        "amortization_months",
        &before.amortization_months,
        &amortization_months,
    );
    record_change(
        &mut changes,
        "origination_date",
        &before.origination_date,
        &origination_date,
    );
    record_change(
        &mut changes,
        "first_payment_date",
        &before.first_payment_date,
        &first_payment_date,
    );
    record_change(
        &mut changes,
        "original_amount_minor",
        &before.original_amount_minor,
        &original_amount_minor,
    );
    record_change(
        &mut changes,
        "stub_interest_minor",
        &before.stub_interest_minor,
        &stub_interest_minor,
    );
    record_change(
        &mut changes,
        "stub_interest_date",
        &before.stub_interest_date,
        &stub_interest_date,
    );
    record_change(
        &mut changes,
        "payment_override_minor",
        &before.payment_override_minor,
        &payment_override_minor,
    );
    record_change(
        &mut changes,
        "checkpoint_date",
        &before.checkpoint_date,
        &checkpoint_date,
    );
    record_change(
        &mut changes,
        "monthly_escrow_minor",
        &before.monthly_escrow_minor,
        &monthly_escrow_minor,
    );
    record_change(
        &mut changes,
        "escrow_checkpoint_minor",
        &before.escrow_checkpoint_minor,
        &escrow_checkpoint_minor,
    );
    record_change(
        &mut changes,
        "liability_account_id",
        &before.liability_account_id,
        &liability_account_id,
    );
    record_change(
        &mut changes,
        "interest_account_id",
        &before.interest_account_id,
        &interest_account_id,
    );
    record_change(
        &mut changes,
        "cash_account_id",
        &before.cash_account_id,
        &cash_account_id,
    );
    record_change(
        &mut changes,
        "escrow_account_id",
        &before.escrow_account_id,
        &escrow_account_id,
    );
    record_change(&mut changes, "notes", &before.notes, &notes);

    if changes.is_empty() {
        return Err(CommandError::NoChange("loan.update"));
    }

    let terms = LoanTerms {
        name: name.clone(),
        lender_name: lender_name.clone(),
        direction,
        day_count_convention,
        principal_minor,
        annual_rate_millipercent,
        term_months,
        interest_only_months,
        amortization_months,
        origination_date,
        first_payment_date,
        original_amount_minor,
        stub_interest_minor,
        stub_interest_date,
        payment_override_minor,
        checkpoint_date,
        monthly_escrow_minor,
        escrow_checkpoint_minor,
        has_escrow_account: escrow_account_id.is_some(),
        notes: notes.clone(),
    };

    loan::validate_terms(&terms).map_err(loan_err)?;
    validate_loan_accounts(
        cx,
        direction,
        liability_account_id,
        interest_account_id,
        cash_account_id,
        escrow_account_id,
    )
    .await?;
    let schedule = loan::generate_schedule(&terms).map_err(loan_err)?;

    let updated = store_loans::update_draft(
        &mut cx.tx,
        cx.company_id,
        before.id,
        NewLoan {
            name: &name,
            lender_name: lender_name.as_deref(),
            direction,
            day_count_convention,
            principal_minor,
            annual_rate_millipercent,
            term_months,
            interest_only_months,
            amortization_months,
            origination_date,
            first_payment_date,
            original_amount_minor,
            stub_interest_minor,
            stub_interest_date,
            payment_override_minor,
            checkpoint_date,
            monthly_escrow_minor,
            escrow_checkpoint_minor,
            liability_account_id,
            interest_account_id,
            cash_account_id,
            escrow_account_id,
            notes: notes.as_deref(),
        },
        &schedule,
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("loan"))?;

    cx.emit(
        "loan.updated",
        Some(updated.id),
        json!({
            "loan_id": updated.id,
            "changes": changes,
            "schedule_regenerated": true,
            "schedule_version": updated.schedule_version,
        }),
    )
    .await?;

    let periods = store_loans::list_schedule_periods(&mut cx.tx, updated.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, updated.id).await?;
    let escrow_points: Vec<EscrowChangePoint> = escrow_changes.iter().map(EscrowChangeRow::to_point).collect();
    let summary = compute_summary_for(&updated, &periods, &[], &escrow_changes, cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&updated, &summary, 0),
        "schedule_periods": periods
            .iter()
            .map(|sp| serialize_schedule_period(sp, updated.monthly_escrow_minor, &escrow_points))
            .collect::<Vec<_>>(),
    }))
}

async fn update_live(cx: &mut Cx<'_>, before: &LoanRow, input: UpdateInput) -> Result<Value, CommandError> {
    let locked = input.locked_fields_provided();
    if !locked.is_empty() {
        let mut extra = Map::new();
        extra.insert("locked_fields".into(), json!(locked));
        return Err(CommandError::conflict_with(
            "loan_locked",
            "Only notes and account mappings can be edited on an active or closed loan",
            extra,
        ));
    }

    let notes = match input.notes {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.notes.clone(),
    };
    if let Some(ref n) = notes
        && n.chars().count() > loan::MAX_NOTES_CHARS
    {
        return Err(CommandError::refused(
            "invalid_notes",
            format!("notes must be at most {} characters", loan::MAX_NOTES_CHARS),
        ));
    }

    let liability_account_id = input.liability_account_id.unwrap_or(before.liability_account_id);
    let interest_account_id = input.interest_account_id.unwrap_or(before.interest_account_id);
    let cash_account_id = input.cash_account_id.unwrap_or(before.cash_account_id);
    let escrow_account_id = input.escrow_account_id.unwrap_or(before.escrow_account_id);

    if before.monthly_escrow_minor.is_some() && escrow_account_id.is_none() {
        return Err(CommandError::refused(
            "escrow_account_required",
            "escrow_account_id is required when monthly_escrow_minor is set",
        ));
    }

    let mut changes = Map::new();
    record_change(&mut changes, "notes", &before.notes, &notes);
    record_change(
        &mut changes,
        "liability_account_id",
        &before.liability_account_id,
        &liability_account_id,
    );
    record_change(
        &mut changes,
        "interest_account_id",
        &before.interest_account_id,
        &interest_account_id,
    );
    record_change(
        &mut changes,
        "cash_account_id",
        &before.cash_account_id,
        &cash_account_id,
    );
    record_change(
        &mut changes,
        "escrow_account_id",
        &before.escrow_account_id,
        &escrow_account_id,
    );

    if changes.is_empty() {
        return Err(CommandError::NoChange("loan.update"));
    }

    validate_loan_accounts(
        cx,
        before.direction,
        liability_account_id,
        interest_account_id,
        cash_account_id,
        escrow_account_id,
    )
    .await?;

    let updated = store_loans::update_live(
        &mut cx.tx,
        before.id,
        UpdateLiveLoan {
            notes: notes.as_deref(),
            liability_account_id,
            interest_account_id,
            cash_account_id,
            escrow_account_id,
        },
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("loan"))?;

    cx.emit(
        "loan.updated",
        Some(updated.id),
        json!({
            "loan_id": updated.id,
            "changes": changes,
            "schedule_regenerated": false,
        }),
    )
    .await?;

    let periods = store_loans::list_schedule_periods(&mut cx.tx, updated.id).await?;
    let active_payments = store_lp::list_active_payments(&mut cx.tx, updated.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, updated.id).await?;
    let summary = compute_summary_for(
        &updated,
        &periods,
        &active_payments,
        &escrow_changes,
        cx.now.date_naive(),
    );
    Ok(json!({
        "loan": serialize_loan_with_summary(&updated, &summary, active_payments.len()),
    }))
}

fn serialize_posted_opening_entry(entry: &JournalEntryRow, lines: &[JournalLineRow]) -> Value {
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    for l in lines {
        match l.side {
            visibooks_domain::ledger::Side::Debit => total_debits += l.amount,
            visibooks_domain::ledger::Side::Credit => total_credits += l.amount,
        }
    }
    json!({
        "id": entry.id,
        "period_id": entry.period_id,
        "entry_date": entry.entry_date,
        "memo": entry.memo,
        "status": entry.status,
        "entry_type": entry.entry_type,
        "source": entry.source,
        "kind": entry.kind,
        "posted_at": entry.posted_at,
        "total_debits": total_debits,
        "total_credits": total_credits,
        "lines": lines.iter().map(|l| json!({
            "id": l.id,
            "account_id": l.account_id,
            "account_number": l.account_number,
            "account_name": l.account_name,
            "side": l.side,
            "amount": l.amount,
            "memo": l.memo,
            "position": l.position,
        })).collect::<Vec<_>>(),
    })
}

enum OpeningEntryOutcome {
    NotApplicable,
    SkippedCoveredByOpeningBalance,
    SkippedNoOpenPeriod,
    Posted {
        entry: Box<JournalEntryRow>,
        lines: Vec<JournalLineRow>,
    },
}

impl OpeningEntryOutcome {
    fn status_str(&self) -> &'static str {
        match self {
            OpeningEntryOutcome::NotApplicable => "not_applicable",
            OpeningEntryOutcome::SkippedCoveredByOpeningBalance => "skipped_covered_by_opening_balance",
            OpeningEntryOutcome::SkippedNoOpenPeriod => "skipped_no_open_period",
            OpeningEntryOutcome::Posted { .. } => "posted",
        }
    }
}

async fn maybe_post_activation_opening_entry(
    cx: &mut Cx<'_>,
    loan_row: &LoanRow,
) -> Result<OpeningEntryOutcome, CommandError> {
    if !loan_row.is_existing_loan() {
        return Ok(OpeningEntryOutcome::NotApplicable);
    }

    let checkpoint_date = loan_row
        .checkpoint_date
        .ok_or_else(|| CommandError::refused("checkpoint_date_required", "existing loan is missing checkpoint_date"))?;

    // Skip if the company's current opening-balance entry already includes the
    // loan's liability (or note receivable) account.
    if let Some(opening_entry) = opening_balances::get_opening_entry(&mut cx.tx).await? {
        let opening_lines = store_journal::list_lines(&mut cx.tx, opening_entry.id).await?;
        if opening_lines
            .iter()
            .any(|l| l.account_id == loan_row.liability_account_id)
        {
            return Ok(OpeningEntryOutcome::SkippedCoveredByOpeningBalance);
        }
    }

    // Skip if no open accounting period covers checkpoint_date.
    let Some(covering_period) = periods::find_covering_date(&mut cx.tx, checkpoint_date).await? else {
        return Ok(OpeningEntryOutcome::SkippedNoOpenPeriod);
    };
    if !covering_period.status.accepts_edits() {
        return Ok(OpeningEntryOutcome::SkippedNoOpenPeriod);
    }

    // Lock the target period before creating and posting through the normal
    // journal pipeline.
    let period = periods::get_for_update(&mut cx.tx, covering_period.id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
    if !period.status.accepts_edits() {
        return Ok(OpeningEntryOutcome::SkippedNoOpenPeriod);
    }

    // Resolve the opening-equity offset account ONCE via the ledger core
    // resolver (only when a non-zero plug line is needed).
    let plug = loan::activation_opening_equity_plug(
        loan_row.principal_minor,
        loan_row.escrow_checkpoint_minor,
        loan_row.escrow_account_id,
    );
    let opening_equity_account_id = if plug.is_zero() {
        None
    } else {
        Some(ledger_cmd::resolve_opening_equity_account(cx).await?.id)
    };

    let domain_lines = loan::build_activation_opening_lines(ActivationOpeningInput {
        direction: loan_row.direction,
        principal_minor: loan_row.principal_minor,
        liability_account_id: loan_row.liability_account_id,
        escrow_checkpoint_minor: loan_row.escrow_checkpoint_minor,
        escrow_account_id: loan_row.escrow_account_id,
        opening_equity_account_id,
    })
    .map_err(loan_err)?;

    let line_inputs: Vec<LineInput> = domain_lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo,
            contact_id: None,
            position: Some((i as i32) + 1),
            segments: Vec::new(),
        })
        .collect();

    let created_val = create_entry_in_tx(
        cx,
        CreateEntryParams {
            entry_date: checkpoint_date,
            period_id: Some(period.id),
            memo: Some(format!("Loan opening snapshot: {}", loan_row.name)),
            entry_type: EntryType::Standard,
            contact_id: None,
            lines: line_inputs,
        },
        false,
    )
    .await?;

    let entry_id_str = created_val["journal_entry"]["id"]
        .as_str()
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("created opening journal entry missing id")))?;
    let entry_id = Uuid::parse_str(entry_id_str).map_err(|e| CommandError::Internal(e.into()))?;

    let draft = store_journal::get_for_update(&mut cx.tx, entry_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let (posted, totals) = validate_and_post_draft(cx, &draft, &period).await?;

    cx.emit(
        "journal.posted",
        Some(posted.id),
        json!({
            "journal_entry_id": posted.id,
            "period_id": posted.period_id,
            "entry_date": posted.entry_date,
            "memo": posted.memo,
            "entry_type": posted.entry_type,
            "source": posted.source,
            "kind": posted.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "loan_id": loan_row.id,
        }),
    )
    .await?;

    let posted_lines = store_journal::list_lines(&mut cx.tx, posted.id).await?;
    Ok(OpeningEntryOutcome::Posted {
        entry: Box::new(posted),
        lines: posted_lines,
    })
}

async fn activate(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_loans::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    if before.status != LoanStatus::Draft {
        return Err(CommandError::refused(
            "loan_not_draft",
            format!("loan must be a draft to activate (current status: {})", before.status),
        ));
    }

    let periods = store_loans::list_schedule_periods(&mut cx.tx, before.id).await?;
    if before.schedule_generated_at.is_none() || periods.is_empty() {
        return Err(CommandError::refused(
            "schedule_not_generated",
            "schedule must be generated before activation",
        ));
    }

    let activated = store_loans::activate(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or_else(|| CommandError::refused("loan_not_draft", "loan is no longer a draft"))?;

    let opening_outcome = maybe_post_activation_opening_entry(cx, &activated).await?;
    let opening_entry_status = opening_outcome.status_str();
    let (opening_entry_id, opening_entry_json) = match &opening_outcome {
        OpeningEntryOutcome::Posted { entry, lines } => {
            (Some(entry.id), Some(serialize_posted_opening_entry(entry, lines)))
        }
        _ => (None, None),
    };

    let mut claimed_txn_ids = HashSet::new();
    let (claimed_payments, _skipped) = scan_single_loan_in_tx(cx, &activated, &mut claimed_txn_ids, None).await?;

    let refreshed_loan = store_loans::get(&mut cx.tx, activated.id).await?.unwrap_or(activated);

    cx.emit(
        "loan.activated",
        Some(refreshed_loan.id),
        json!({
            "loan_id": refreshed_loan.id,
            "activated_at": refreshed_loan.activated_at,
            "opening_entry_status": opening_entry_status,
            "opening_entry_id": opening_entry_id,
            "payments_claimed": claimed_payments.len(),
        }),
    )
    .await?;

    let periods = store_loans::list_schedule_periods(&mut cx.tx, refreshed_loan.id).await?;
    let active_payments = store_lp::list_active_payments(&mut cx.tx, refreshed_loan.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, refreshed_loan.id).await?;
    let summary = compute_summary_for(
        &refreshed_loan,
        &periods,
        &active_payments,
        &escrow_changes,
        cx.now.date_naive(),
    );
    Ok(json!({
        "loan": serialize_loan_with_summary(&refreshed_loan, &summary, active_payments.len()),
        "opening_entry_status": opening_entry_status,
        "opening_entry": opening_entry_json,
        "payments_claimed": claimed_payments.len(),
        "claimed_payments": claimed_payments,
    }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_loans::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    if before.status != LoanStatus::Draft {
        return Err(CommandError::refused(
            "loan_not_draft",
            format!("only draft loans can be deleted (current status: {})", before.status),
        ));
    }

    if !store_loans::delete_draft(&mut cx.tx, before.id).await? {
        return Err(CommandError::refused("loan_not_draft", "loan is no longer a draft"));
    }

    cx.emit(
        "loan.deleted",
        Some(before.id),
        json!({
            "loan_id": before.id,
            "name": before.name,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": before.id }))
}

// ── Loan Payments (Issue #116) ────────────────────────────────────────────────

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn map_bank_txn_write_err(e: BankTxnWriteError) -> CommandError {
    match e {
        BankTxnWriteError::DuplicateActivePosting => CommandError::refused(
            "duplicate_active_posting",
            "transaction already has an active posting link",
        ),
        BankTxnWriteError::InvalidStatusTransition => CommandError::refused(
            "invalid_status_transition",
            "invalid imported transaction status transition",
        ),
        BankTxnWriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        BankTxnWriteError::Db(err) => CommandError::Internal(err),
        other => CommandError::refused("bank_transaction_error", other.to_string()),
    }
}

#[derive(Serialize)]
struct SerializedLoanPayment<'a> {
    id: Uuid,
    loan_id: Uuid,
    period_number: Option<i32>,
    principal_only: bool,
    payment_date: NaiveDate,
    total_minor: Cents,
    interest_minor: Cents,
    principal_minor: Cents,
    extra_principal_minor: Cents,
    escrow_minor: Cents,
    journal_entry_id: Option<Uuid>,
    imported_transaction_id: Option<Uuid>,
    escrow_change_id: Option<Uuid>,
    lifecycle_status: LoanPaymentLifecycleStatus,
    ended_at: Option<DateTime<Utc>>,
    end_reason: Option<&'a str>,
    notes: Option<&'a str>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_loan_payment(lp: &LoanPaymentRow) -> Value {
    serde_json::to_value(SerializedLoanPayment {
        id: lp.id,
        loan_id: lp.loan_id,
        period_number: lp.period_number,
        principal_only: lp.is_principal_only(),
        payment_date: lp.payment_date,
        total_minor: lp.total_minor,
        interest_minor: lp.interest_minor,
        principal_minor: lp.principal_minor,
        extra_principal_minor: lp.extra_principal_minor,
        escrow_minor: lp.escrow_minor,
        journal_entry_id: lp.journal_entry_id,
        imported_transaction_id: lp.imported_transaction_id,
        escrow_change_id: lp.escrow_change_id,
        lifecycle_status: lp.lifecycle_status,
        ended_at: lp.ended_at,
        end_reason: lp.end_reason.as_deref(),
        notes: lp.notes.as_deref(),
        created_at: lp.created_at,
        updated_at: lp.updated_at,
    })
    .expect("SerializedLoanPayment serialization is infallible")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordPaymentInput {
    loan_id: Uuid,
    imported_transaction_id: Uuid,
    period_number: Option<i32>,
    #[serde(default)]
    principal_only: bool,
    notes: Option<String>,
}

struct RecordedPaymentOutcome {
    payment: LoanPaymentRow,
    journal_entry: JournalEntryRow,
    journal_lines: Vec<JournalLineRow>,
    split: PaymentSplit,
    due_date: Option<NaiveDate>,
    remaining_balance_minor: Cents,
    recast_periods_updated: usize,
    loan_status: LoanStatus,
}

async fn record_payment_in_tx(
    cx: &mut Cx<'_>,
    loan_id: Uuid,
    imported_transaction_id: Uuid,
    requested_period_number: Option<i32>,
    principal_only: bool,
    notes: Option<&str>,
    lineage_source: &'static str,
) -> Result<RecordedPaymentOutcome, CommandError> {
    if principal_only && requested_period_number.is_some() {
        return Err(CommandError::Invalid(
            "pass either principal_only or period_number, not both".into(),
        ));
    }
    loan_payment::validate_payment_notes(notes).map_err(loan_err)?;

    let loan_row = store_loans::get_for_update(&mut cx.tx, loan_id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    if loan_row.status != LoanStatus::Active {
        return Err(CommandError::refused(
            "loan_not_active",
            format!("loan must be active (current status: {})", loan_row.status),
        ));
    }

    let txn = bank_transactions::get_for_update(&mut cx.tx, imported_transaction_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    if txn.status != TransactionStatus::Pending {
        return Err(CommandError::refused(
            "not_pending",
            format!("transaction must be pending (current status: {})", txn.status),
        ));
    }

    let source_cash_account_id = match txn.feed_account_gl_account_id {
        Some(acct_id) if loan_payment::is_valid_payment_direction(loan_row.direction, txn.amount_cents) => acct_id,
        _ => {
            return Err(CommandError::refused(
                "feed_mismatch",
                format!(
                    "A payment on this loan must be {} one of the company's accounts",
                    loan_payment::payment_direction_label(loan_row.direction)
                ),
            ));
        }
    };

    let periods = store_loans::list_schedule_periods(&mut cx.tx, loan_row.id).await?;
    let active_payments = store_lp::list_active_payments(&mut cx.tx, loan_row.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, loan_row.id).await?;
    let escrow_points: Vec<EscrowChangePoint> = escrow_changes.iter().map(EscrowChangeRow::to_point).collect();

    let paid_periods: HashSet<i32> = active_payments.iter().filter_map(|p| p.period_number).collect();

    let (target_period_number, target_sp): (Option<i32>, Option<SchedulePeriod>) = if principal_only {
        (None, None)
    } else if let Some(pn) = requested_period_number {
        let sp = periods
            .iter()
            .find(|p| p.period_number == pn)
            .ok_or(CommandError::NotFound("schedule_period"))?;
        if pn < 0 {
            return Err(CommandError::refused(
                "invalid_period_number",
                "cannot record a cash payment against a deferral period",
            ));
        }
        if paid_periods.contains(&pn) {
            return Err(CommandError::conflict_with(
                "already_paid",
                format!("Period {pn} already has a payment"),
                Map::new(),
            ));
        }
        (Some(pn), Some(sp.to_domain()))
    } else {
        let next = periods
            .iter()
            .find(|p| p.period_number >= 0 && p.payment_minor.is_positive() && !paid_periods.contains(&p.period_number))
            .ok_or(CommandError::NotFound("schedule_period"))?;
        (Some(next.period_number), Some(next.to_domain()))
    };

    let (escrow_minor, escrow_change_id) = match (&target_sp, target_period_number) {
        (Some(sp), Some(pn)) if pn != 0 => {
            let has_escrow = loan_row.monthly_escrow_minor.is_some_and(Cents::is_positive) || !escrow_points.is_empty();
            if has_escrow {
                loan_payment::resolve_escrow_source_for_date(loan_row.monthly_escrow_minor, &escrow_points, sp.due_date)
            } else {
                (Cents::ZERO, None)
            }
        }
        _ => (Cents::ZERO, None),
    };

    let split = loan_payment::compute_payment_split(PaymentSplitInput {
        amount_minor: txn.amount_cents.abs(),
        period: target_sp.as_ref(),
        interest_only_months: loan_row.interest_only_months,
        escrow_minor,
    })
    .map_err(loan_err)?;

    // Resolve open accounting period for the transaction date using the
    // existing `ensure_open_period_for` helper (auto-creating a calendar-month
    // period when none covers `txn.posted_on`, refusing closed periods).
    let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, txn.posted_on, cx.now)
        .await
        .map_err(|e| match e {
            PeriodError::Closed(_) => CommandError::refused(
                "period_locked",
                format!("Period is closed for {}", txn.posted_on.format("%Y-%m")),
            ),
            PeriodError::Overlap => CommandError::refused("no_period", "No open accounting period for this date"),
            PeriodError::Referenced => CommandError::Internal(e.into()),
            PeriodError::Db(err) => CommandError::Internal(err.into()),
        })?;
    if ensured.created {
        cx.emit(
            "period.created",
            Some(ensured.period.id),
            json!({
                "name": ensured.period.name,
                "start_date": ensured.period.start_date,
                "end_date": ensured.period.end_date,
                "auto_created": true,
            }),
        )
        .await?;
    }
    let period = periods::get_for_update(&mut cx.tx, ensured.period.id)
        .await?
        .ok_or_else(|| CommandError::refused("no_period", "No open accounting period for this date"))?;
    if !period.status.accepts_edits() {
        return Err(CommandError::refused(
            "period_locked",
            format!("Period is closed for {}", txn.posted_on.format("%Y-%m")),
        ));
    }

    let domain_lines = loan_payment::build_payment_journal_lines(PaymentJournalLinesInput {
        direction: loan_row.direction,
        period_number: target_period_number,
        split,
        liability_account_id: loan_row.liability_account_id,
        interest_account_id: loan_row.interest_account_id,
        source_cash_account_id,
        escrow_account_id: loan_row.escrow_account_id,
    })
    .map_err(loan_err)?;

    let line_inputs: Vec<LineInput> = domain_lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo,
            contact_id: None,
            position: Some((i as i32) + 1),
            segments: Vec::new(),
        })
        .collect();

    let memo = loan_payment::payment_journal_memo(&loan_row.name, target_period_number);
    let created_val = create_entry_in_tx(
        cx,
        CreateEntryParams {
            entry_date: txn.posted_on,
            period_id: Some(period.id),
            memo: Some(memo),
            entry_type: EntryType::Standard,
            contact_id: None,
            lines: line_inputs,
        },
        false,
    )
    .await?;

    let entry_id_str = created_val["journal_entry"]["id"]
        .as_str()
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("created payment journal entry missing id")))?;
    let entry_id = Uuid::parse_str(entry_id_str).map_err(|e| CommandError::Internal(e.into()))?;

    let draft = store_journal::get_for_update(&mut cx.tx, entry_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    let (posted, totals) = validate_and_post_draft(cx, &draft, &period).await?;

    cx.emit(
        "journal.posted",
        Some(posted.id),
        json!({
            "journal_entry_id": posted.id,
            "period_id": posted.period_id,
            "entry_date": posted.entry_date,
            "memo": posted.memo,
            "entry_type": posted.entry_type,
            "source": posted.source,
            "kind": posted.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "loan_id": loan_row.id,
        }),
    )
    .await?;

    let (created_by_kind, created_by_id) = actor_identity(cx.actor);
    let evidence = json!({
        "source": lineage_source,
        "loan_id": loan_row.id,
        "period_number": target_period_number,
        "principal_only": principal_only,
    });

    let payment = store_lp::create_payment(
        &mut cx.tx,
        cx.company_id,
        NewLoanPayment {
            loan_id: loan_row.id,
            period_number: target_period_number,
            payment_date: txn.posted_on,
            interest_minor: split.interest_minor,
            principal_minor: split.principal_minor,
            extra_principal_minor: split.extra_principal_minor,
            escrow_minor: split.escrow_minor,
            total_minor: split.total_minor,
            journal_entry_id: Some(posted.id),
            imported_transaction_id: Some(txn.id),
            escrow_change_id,
            created_by_kind,
            created_by_id,
            mutation_decision_id: cx.mutation_decision_id,
            evidence: &evidence,
            notes,
        },
        cx.now,
    )
    .await
    .map_err(|e| match e {
        LpWriteError::DuplicateActivePeriod => {
            CommandError::conflict_with("already_paid", "Payment already recorded for this period", Map::new())
        }
        LpWriteError::Db(err) => CommandError::Internal(err),
        other => CommandError::refused("loan_payment_error", other.to_string()),
    })?;

    bank_transactions::link_to_journal_entry(
        &mut cx.tx,
        cx.company_id,
        txn.id,
        TransactionStatus::Matched,
        posted.id,
        &OpenPostingLink {
            created_by_kind,
            created_by_id,
            mutation_decision_id: cx.mutation_decision_id,
            rule_type: None,
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: &evidence,
        },
        cx.now,
    )
    .await
    .map_err(map_bank_txn_write_err)?;

    let mut all_active_refs: Vec<RecordedPaymentRef> =
        active_payments.iter().map(LoanPaymentRow::to_recorded_ref).collect();
    all_active_refs.push(payment.to_recorded_ref());

    let recast_periods_updated = if split.extra_principal_minor.is_positive() {
        let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
        let recast = loan_payment::recast_schedule(RecastInput {
            principal_minor: loan_row.principal_minor,
            annual_rate_millipercent: loan_row.annual_rate_millipercent,
            day_count_convention: loan_row.day_count_convention,
            interest_only_months: loan_row.interest_only_months,
            level_payment_minor: loan_row.payment_minor.unwrap_or(Cents::ZERO),
            schedule_periods: &domain_periods,
            active_payments: &all_active_refs,
        })
        .map_err(loan_err)?;
        store_lp::apply_recast_periods(&mut cx.tx, loan_row.id, &recast.updated_periods, cx.now).await?
    } else {
        0
    };

    let remaining_balance = loan_payment::remaining_balance_minor(loan_row.principal_minor, &all_active_refs);
    let mut final_status = loan_row.status;
    if remaining_balance <= Cents::ZERO && loan_row.status == LoanStatus::Active {
        store_lp::set_loan_status(&mut cx.tx, loan_row.id, LoanStatus::Closed, cx.now).await?;
        final_status = LoanStatus::Closed;
        cx.emit(
            "loan.closed",
            Some(loan_row.id),
            json!({
                "loan_id": loan_row.id,
                "remaining_balance_minor": remaining_balance,
                "final_payment_id": payment.id,
            }),
        )
        .await?;
    }

    cx.emit(
        "loan.payment_recorded",
        Some(payment.id),
        json!({
            "loan_id": loan_row.id,
            "loan_payment_id": payment.id,
            "period_number": payment.period_number,
            "principal_only": payment.is_principal_only(),
            "payment_date": payment.payment_date,
            "total_minor": payment.total_minor,
            "interest_minor": payment.interest_minor,
            "principal_minor": payment.principal_minor,
            "extra_principal_minor": payment.extra_principal_minor,
            "escrow_minor": payment.escrow_minor,
            "exact": split.exact,
            "imported_transaction_id": txn.id,
            "journal_entry_id": posted.id,
            "recast_periods_updated": recast_periods_updated,
            "remaining_balance_minor": remaining_balance,
        }),
    )
    .await?;

    let journal_lines = store_journal::list_lines(&mut cx.tx, posted.id).await?;
    Ok(RecordedPaymentOutcome {
        payment,
        journal_entry: posted,
        journal_lines,
        split,
        due_date: target_sp.map(|sp| sp.due_date),
        remaining_balance_minor: remaining_balance,
        recast_periods_updated,
        loan_status: final_status,
    })
}

async fn record_payment(cx: &mut Cx<'_>, input: RecordPaymentInput) -> Result<Value, CommandError> {
    let notes = normalize_optional_text(input.notes.as_deref());
    let lineage_source = match cx.actor {
        Actor::Agent { .. } => "agent.record_loan_payment",
        _ => "loan.record_payment",
    };

    let outcome = record_payment_in_tx(
        cx,
        input.loan_id,
        input.imported_transaction_id,
        input.period_number,
        input.principal_only,
        notes.as_deref(),
        lineage_source,
    )
    .await?;

    Ok(json!({
        "loan_payment": serialize_loan_payment(&outcome.payment),
        "journal_entry_id": outcome.journal_entry.id,
        "journal_entry": serialize_posted_opening_entry(&outcome.journal_entry, &outcome.journal_lines),
        "transaction": {
            "id": input.imported_transaction_id,
            "status": TransactionStatus::Matched,
            "journal_entry_id": outcome.journal_entry.id,
        },
        "split": {
            "loan_id": outcome.payment.loan_id,
            "period_number": outcome.payment.period_number,
            "principal_only": outcome.payment.is_principal_only(),
            "due_date": outcome.due_date,
            "payment_date": outcome.payment.payment_date,
            "exact": outcome.split.exact,
            "total_minor": outcome.split.total_minor,
            "interest_minor": outcome.split.interest_minor,
            "principal_minor": outcome.split.principal_minor,
            "extra_principal_minor": outcome.split.extra_principal_minor,
            "escrow_minor": outcome.split.escrow_minor,
        },
        "remaining_balance_minor": outcome.remaining_balance_minor,
        "recast_periods_updated": outcome.recast_periods_updated,
        "loan_status": outcome.loan_status,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidPaymentInput {
    loan_id: Uuid,
    payment_id: Uuid,
    reversal_date: Option<NaiveDate>,
}

async fn void_payment(cx: &mut Cx<'_>, input: VoidPaymentInput) -> Result<Value, CommandError> {
    let loan_row = store_loans::get_for_update(&mut cx.tx, input.loan_id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    let payment = store_lp::get_payment_for_update(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("loan_payment"))?;

    if payment.loan_id != loan_row.id {
        return Err(CommandError::NotFound("loan_payment"));
    }

    if !payment.lifecycle_status.is_active() {
        return Err(CommandError::refused(
            "payment_already_voided",
            "loan payment is already voided",
        ));
    }

    let (ended_by_kind, ended_by_id) = actor_identity(cx.actor);
    let mut reversal_entry_id: Option<Uuid> = None;

    if let Some(je_id) = payment.journal_entry_id {
        let je = store_journal::get_for_update(&mut cx.tx, je_id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;

        match je.status {
            EntryStatus::Posted => {
                let orig_period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
                if orig_period.status.accepts_edits() {
                    let (_orig, rev) = reverse_entry_in_tx(cx, je, &orig_period, None).await?;
                    reversal_entry_id = Some(rev.id);
                } else {
                    let rev_date = input.reversal_date.unwrap_or_else(|| cx.now.date_naive());
                    let Some(covering) = periods::find_covering_date(&mut cx.tx, rev_date).await? else {
                        return Err(CommandError::refused(
                            "no_open_reversal_period",
                            "No open accounting period is available for the reversal",
                        ));
                    };
                    if !covering.status.accepts_edits() {
                        return Err(CommandError::refused(
                            "no_open_reversal_period",
                            "No open accounting period is available for the reversal",
                        ));
                    }
                    let rev_period = periods::get_for_update(&mut cx.tx, covering.id).await?.ok_or_else(|| {
                        CommandError::refused(
                            "no_open_reversal_period",
                            "No open accounting period is available for the reversal",
                        )
                    })?;
                    if !rev_period.status.accepts_edits() {
                        return Err(CommandError::refused(
                            "no_open_reversal_period",
                            "No open accounting period is available for the reversal",
                        ));
                    }
                    let (_orig, rev) = reverse_entry_in_tx(cx, je, &rev_period, Some(rev_date)).await?;
                    reversal_entry_id = Some(rev.id);
                }
            }
            EntryStatus::Draft => {
                let linked = bank_transactions::list_for_journal_entry_for_update(&mut cx.tx, je.id).await?;
                for txn in linked {
                    if txn.status.can_unlink() {
                        bank_transactions::unlink_from_journal_entry(
                            &mut cx.tx,
                            txn.id,
                            &ClosePostingLink {
                                terminal_status: PostingLifecycleStatus::Voided,
                                ended_by_kind,
                                ended_by_id,
                                end_reason: "loan_payment_voided",
                            },
                            cx.now,
                        )
                        .await
                        .map_err(map_bank_txn_write_err)?;
                    }
                }
            }
            EntryStatus::Reversed => {
                reversal_entry_id = je.reversed_by_id;
            }
        }
    }

    let voided = store_lp::void_payment(
        &mut cx.tx,
        payment.id,
        ended_by_kind,
        ended_by_id,
        "loan_payment_voided",
        cx.now,
    )
    .await?
    .ok_or_else(|| CommandError::refused("payment_already_voided", "loan payment is already voided"))?;

    let remaining_active = store_lp::list_active_payments(&mut cx.tx, loan_row.id).await?;
    let active_refs: Vec<RecordedPaymentRef> = remaining_active.iter().map(LoanPaymentRow::to_recorded_ref).collect();
    let remaining_balance = loan_payment::remaining_balance_minor(loan_row.principal_minor, &active_refs);

    let mut final_status = loan_row.status;
    let mut loan_reopened = false;
    if loan_row.status == LoanStatus::Closed && remaining_balance.is_positive() {
        store_lp::set_loan_status(&mut cx.tx, loan_row.id, LoanStatus::Active, cx.now).await?;
        final_status = LoanStatus::Active;
        loan_reopened = true;
        cx.emit(
            "loan.reopened",
            Some(loan_row.id),
            json!({
                "loan_id": loan_row.id,
                "remaining_balance_minor": remaining_balance,
                "voided_payment_id": voided.id,
            }),
        )
        .await?;
    }

    let recast_periods_updated = if voided.extra_principal_minor.is_positive() {
        let periods = store_loans::list_schedule_periods(&mut cx.tx, loan_row.id).await?;
        let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
        let recast = loan_payment::recast_schedule(RecastInput {
            principal_minor: loan_row.principal_minor,
            annual_rate_millipercent: loan_row.annual_rate_millipercent,
            day_count_convention: loan_row.day_count_convention,
            interest_only_months: loan_row.interest_only_months,
            level_payment_minor: loan_row.payment_minor.unwrap_or(Cents::ZERO),
            schedule_periods: &domain_periods,
            active_payments: &active_refs,
        })
        .map_err(loan_err)?;
        store_lp::apply_recast_periods(&mut cx.tx, loan_row.id, &recast.updated_periods, cx.now).await?
    } else {
        0
    };

    cx.emit(
        "loan.payment_voided",
        Some(voided.id),
        json!({
            "loan_id": loan_row.id,
            "loan_payment_id": voided.id,
            "period_number": voided.period_number,
            "journal_entry_id": voided.journal_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "loan_reopened": loan_reopened,
            "recast_periods_updated": recast_periods_updated,
            "remaining_balance_minor": remaining_balance,
        }),
    )
    .await?;

    Ok(json!({
        "loan_payment": serialize_loan_payment(&voided),
        "reversal_entry_id": reversal_entry_id,
        "loan_status": final_status,
        "loan_reopened": loan_reopened,
        "remaining_balance_minor": remaining_balance,
        "recast_periods_updated": recast_periods_updated,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanPaymentsInput {
    loan_id: Option<Uuid>,
    exclude_transaction_ids: Option<Vec<Uuid>>,
}

async fn scan_single_loan_in_tx(
    cx: &mut Cx<'_>,
    loan_row: &LoanRow,
    claimed_or_excluded: &mut HashSet<Uuid>,
    only_ids: Option<&HashSet<Uuid>>,
) -> Result<(Vec<Value>, Vec<Value>), CommandError> {
    let candidates = store_lp::list_pending_transactions_for_cash_account(
        &mut cx.tx,
        loan_row.cash_account_id,
        loan_row.direction,
        None,
    )
    .await?;
    if candidates.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let periods = store_loans::list_schedule_periods(&mut cx.tx, loan_row.id).await?;
    let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
    let active_payments = store_lp::list_active_payments(&mut cx.tx, loan_row.id).await?;
    let escrow_changes = store_lp::list_escrow_changes(&mut cx.tx, loan_row.id).await?;
    let escrow_points: Vec<EscrowChangePoint> = escrow_changes.iter().map(EscrowChangeRow::to_point).collect();

    let mut paid_periods: HashSet<i32> = active_payments.iter().filter_map(|p| p.period_number).collect();
    let mut claims = Vec::new();
    let mut skipped = Vec::new();

    for txn in candidates {
        if claimed_or_excluded.contains(&txn.id) {
            continue;
        }
        if let Some(only) = only_ids
            && !only.contains(&txn.id)
        {
            continue;
        }
        let Some(period_number) = loan_payment::find_auto_match_period(AutoMatchInput {
            direction: loan_row.direction,
            interest_only_months: loan_row.interest_only_months,
            base_monthly_escrow: loan_row.monthly_escrow_minor,
            escrow_changes: &escrow_points,
            schedule_periods: &domain_periods,
            paid_period_numbers: &paid_periods,
            posted_on: txn.posted_on,
            bank_amount_cents: txn.amount_cents,
        }) else {
            continue;
        };

        let loan_id = loan_row.id;
        let txn_id = txn.id;
        let res = cx
            .in_savepoint("loan_scan_claim", move |cx| {
                Box::pin(record_payment_in_tx(
                    cx,
                    loan_id,
                    txn_id,
                    Some(period_number),
                    false,
                    None,
                    "loan_auto_match",
                ))
            })
            .await;

        match res {
            Ok(recorded) => {
                claimed_or_excluded.insert(txn.id);
                paid_periods.insert(period_number);
                claims.push(json!({
                    "transaction_id": txn.id,
                    "posted_on": txn.posted_on,
                    "amount_minor": txn.amount_cents,
                    "loan_id": loan_row.id,
                    "loan_name": loan_row.name,
                    "period_number": period_number,
                    "loan_payment_id": recorded.payment.id,
                    "journal_entry_id": recorded.journal_entry.id,
                }));
                if recorded.loan_status == LoanStatus::Closed {
                    break;
                }
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => {
                skipped.push(json!({
                    "transaction_id": txn.id,
                    "loan_id": loan_row.id,
                    "period_number": period_number,
                    "code": err.code(),
                    "error": err.to_string(),
                }));
            }
        }
    }

    Ok((claims, skipped))
}

async fn scan_payments(cx: &mut Cx<'_>, input: ScanPaymentsInput) -> Result<Value, CommandError> {
    let target_loans = match input.loan_id {
        Some(id) => {
            let loan_row = store_loans::get(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("loan"))?;
            if loan_row.status != LoanStatus::Active {
                return Err(CommandError::refused(
                    "loan_not_active",
                    format!("loan must be active (current status: {})", loan_row.status),
                ));
            }
            vec![loan_row]
        }
        None => {
            let mut active = store_loans::list(&mut cx.tx, Some(LoanStatus::Active)).await?;
            active.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            active
        }
    };

    let mut claimed_or_excluded: HashSet<Uuid> =
        input.exclude_transaction_ids.unwrap_or_default().into_iter().collect();
    let mut all_claims = Vec::new();
    let mut all_skipped = Vec::new();

    for loan_row in &target_loans {
        let (claims, skipped) = scan_single_loan_in_tx(cx, loan_row, &mut claimed_or_excluded, None).await?;
        all_claims.extend(claims);
        all_skipped.extend(skipped);
    }

    let claimed_txn_ids: Vec<&Value> = all_claims.iter().filter_map(|c| c.get("transaction_id")).collect();

    cx.emit(
        "loan.payments_scanned",
        input.loan_id,
        json!({
            "loan_id": input.loan_id,
            "claimed": all_claims.len(),
            "transaction_ids": claimed_txn_ids,
            "skipped_count": all_skipped.len(),
        }),
    )
    .await?;

    Ok(json!({
        "claimed": all_claims.len(),
        "payments": all_claims,
        "skipped": all_skipped,
    }))
}

/// One skipped bank row reported by [`scan_active_loans_in_tx`].
#[derive(Debug, Clone)]
pub(crate) struct LoanScanSkip {
    pub transaction_id: Uuid,
    pub code: &'static str,
    pub error: String,
}

/// Outcome of scanning all active loans in an existing transaction (used by
/// post-import automation step 3).
#[derive(Debug, Clone)]
pub(crate) struct LoanScanOutcome {
    pub claimed_ids: Vec<Uuid>,
    pub skipped: Vec<LoanScanSkip>,
}

/// Sweeps every active loan oldest-first inside `cx.tx`, claiming exact-tie
/// pending bank rows while respecting `exclude_ids` and optional `only_ids`.
pub(crate) async fn scan_active_loans_in_tx(
    cx: &mut Cx<'_>,
    exclude_ids: &HashSet<Uuid>,
    only_ids: Option<&HashSet<Uuid>>,
) -> Result<LoanScanOutcome, CommandError> {
    if let Some(only) = only_ids
        && only.is_empty()
    {
        return Ok(LoanScanOutcome {
            claimed_ids: Vec::new(),
            skipped: Vec::new(),
        });
    }

    let mut active = store_loans::list(&mut cx.tx, Some(LoanStatus::Active)).await?;
    if active.is_empty() {
        return Ok(LoanScanOutcome {
            claimed_ids: Vec::new(),
            skipped: Vec::new(),
        });
    }
    active.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let mut claimed_or_excluded = exclude_ids.clone();
    let mut claimed_ids = Vec::new();
    let mut skipped = Vec::new();

    for loan_row in &active {
        let (claims, loan_skips) = scan_single_loan_in_tx(cx, loan_row, &mut claimed_or_excluded, only_ids).await?;
        for c in claims {
            if let Some(id_str) = c.get("transaction_id").and_then(Value::as_str)
                && let Ok(id) = Uuid::parse_str(id_str)
            {
                claimed_ids.push(id);
            }
        }
        for s in loan_skips {
            if let Some(id_str) = s.get("transaction_id").and_then(Value::as_str)
                && let Ok(transaction_id) = Uuid::parse_str(id_str)
            {
                let code = match s.get("code").and_then(Value::as_str) {
                    Some("period_locked") => "period_locked",
                    Some("ledger_start_date_missing") => "ledger_start_date_missing",
                    Some("already_paid") => "already_paid",
                    Some("account_inactive") => "account_inactive",
                    _ => "loan_scan_skipped",
                };
                let error = s
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("loan payment could not be recorded")
                    .to_owned();
                skipped.push(LoanScanSkip {
                    transaction_id,
                    code,
                    error,
                });
            }
        }
    }

    if !claimed_ids.is_empty() {
        cx.emit(
            "loan.payments_scanned",
            None,
            json!({
                "loan_id": Value::Null,
                "claimed": claimed_ids.len(),
                "transaction_ids": claimed_ids,
                "skipped_count": skipped.len(),
            }),
        )
        .await?;
    }

    Ok(LoanScanOutcome { claimed_ids, skipped })
}
