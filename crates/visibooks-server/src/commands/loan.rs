use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::EntryType;
use visibooks_domain::loan::{
    self, ActivationOpeningInput, DayCountConvention, LastPaymentSummary, LoanAccountTypes, LoanDirection, LoanError,
    LoanStatus, LoanSummary, LoanTerms, NextUnpaidPeriod, SchedulePeriod,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::journal::{self as store_journal, JournalEntryRow, JournalLineRow};
use visibooks_store::loans::{self as store_loans, LoanRow, LoanSchedulePeriodRow, NewLoan, UpdateLiveLoan};
use visibooks_store::opening_balances;
use visibooks_store::periods;

use super::journal::{CreateEntryParams, LineInput, create_entry_in_tx, validate_and_post_draft};
use super::{CommandError, Cx, ledger as ledger_cmd, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "loan.list" => list(cx, parse(input)?).await,
        "loan.get" => get(cx, parse(input)?).await,
        "loan.create" => create(cx, parse(input)?).await,
        "loan.update" => update(cx, parse(input)?).await,
        "loan.activate" => activate(cx, parse(input)?).await,
        "loan.delete" => delete(cx, parse(input)?).await,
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

fn serialize_loan_with_summary(loan_row: &LoanRow, summary: &LoanSummary) -> Value {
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
        payment_count: summary.periods_paid,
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

fn serialize_schedule_period(sp: &LoanSchedulePeriodRow, monthly_escrow_minor: Option<Cents>) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), json!(sp.id));
    obj.insert("period_number".into(), json!(sp.period_number));
    obj.insert("due_date".into(), json!(sp.due_date));
    obj.insert("beginning_balance_minor".into(), json!(sp.beginning_balance_minor));
    obj.insert("payment_minor".into(), json!(sp.payment_minor));
    obj.insert("interest_minor".into(), json!(sp.interest_minor));
    obj.insert("principal_minor".into(), json!(sp.principal_minor));
    obj.insert("ending_balance_minor".into(), json!(sp.ending_balance_minor));
    if let Some(escrow) = monthly_escrow_minor
        && escrow.is_positive()
    {
        let resolved = if sp.period_number == 0 { Cents::ZERO } else { escrow };
        obj.insert("resolved_escrow_minor".into(), json!(resolved));
    }
    Value::Object(obj)
}

fn compute_summary_for(loan_row: &LoanRow, periods: &[LoanSchedulePeriodRow], as_of: NaiveDate) -> LoanSummary {
    let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
    let paid = HashSet::new();
    loan::compute_loan_summary(
        loan_row.principal_minor,
        loan_row.monthly_escrow_minor,
        &domain_periods,
        &paid,
        Cents::ZERO,
        None,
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
    let as_of = cx.now.date_naive();

    let loans: Vec<Value> = rows
        .iter()
        .map(|row| {
            let periods = periods_by_loan.remove(&row.id).unwrap_or_default();
            let summary = compute_summary_for(row, &periods, as_of);
            serialize_loan_with_summary(row, &summary)
        })
        .collect();

    Ok(json!({ "loans": loans }))
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = store_loans::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;
    let periods = store_loans::list_schedule_periods(&mut cx.tx, row.id).await?;
    let as_of = cx.now.date_naive();
    let domain_periods: Vec<SchedulePeriod> = periods.iter().map(LoanSchedulePeriodRow::to_domain).collect();
    let paid = HashSet::new();

    let summary = loan::compute_loan_summary(
        row.principal_minor,
        row.monthly_escrow_minor,
        &domain_periods,
        &paid,
        Cents::ZERO,
        None,
        as_of,
    );
    let unpaid_periods =
        loan::compute_unpaid_periods(row.monthly_escrow_minor, &domain_periods, &paid, as_of, input.until);
    let schedule_periods: Vec<Value> = periods
        .iter()
        .map(|sp| serialize_schedule_period(sp, row.monthly_escrow_minor))
        .collect();

    Ok(json!({
        "loan": serialize_loan_with_summary(&row, &summary),
        "summary": summary,
        "schedule_periods": schedule_periods,
        "unpaid_periods": unpaid_periods,
        "payments": [],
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
    let summary = compute_summary_for(&created, &periods, cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&created, &summary),
        "schedule_periods": periods
            .iter()
            .map(|sp| serialize_schedule_period(sp, created.monthly_escrow_minor))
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
    let summary = compute_summary_for(&updated, &periods, cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&updated, &summary),
        "schedule_periods": periods
            .iter()
            .map(|sp| serialize_schedule_period(sp, updated.monthly_escrow_minor))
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
    let summary = compute_summary_for(&updated, &periods, cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&updated, &summary),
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

    cx.emit(
        "loan.activated",
        Some(activated.id),
        json!({
            "loan_id": activated.id,
            "activated_at": activated.activated_at,
            "opening_entry_status": opening_entry_status,
            "opening_entry_id": opening_entry_id,
        }),
    )
    .await?;

    let summary = compute_summary_for(&activated, &periods, cx.now.date_naive());
    Ok(json!({
        "loan": serialize_loan_with_summary(&activated, &summary),
        "opening_entry_status": opening_entry_status,
        "opening_entry": opening_entry_json,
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
