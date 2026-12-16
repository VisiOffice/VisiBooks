//! Loans and amortization schedule periods storage.
//!
//! Every query runs inside a company-scoped [`Tx`] from [`crate::Store::begin`],
//! protected by forced row-level security.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::loan::{DayCountConvention, GeneratedSchedule, LoanDirection, LoanStatus, SchedulePeriod};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoanRow {
    pub id: Uuid,
    pub name: String,
    pub lender_name: Option<String>,
    pub direction: LoanDirection,
    pub status: LoanStatus,
    pub day_count_convention: DayCountConvention,
    pub principal_minor: Cents,
    pub annual_rate_millipercent: i32,
    pub term_months: Option<i32>,
    pub interest_only_months: i32,
    pub amortization_months: Option<i32>,
    pub origination_date: NaiveDate,
    pub first_payment_date: NaiveDate,
    pub payment_minor: Option<Cents>,
    pub original_amount_minor: Option<Cents>,
    pub stub_interest_minor: Option<Cents>,
    pub stub_interest_date: Option<NaiveDate>,
    pub payment_override_minor: Option<Cents>,
    pub checkpoint_date: Option<NaiveDate>,
    pub monthly_escrow_minor: Option<Cents>,
    pub escrow_checkpoint_minor: Option<Cents>,
    pub liability_account_id: Uuid,
    pub interest_account_id: Uuid,
    pub cash_account_id: Uuid,
    pub cash_account_number: String,
    pub cash_account_name: String,
    pub escrow_account_id: Option<Uuid>,
    pub notes: Option<String>,
    pub activated_at: Option<DateTime<Utc>>,
    pub schedule_generated_at: Option<DateTime<Utc>>,
    pub schedule_version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl LoanRow {
    pub fn is_existing_loan(&self) -> bool {
        self.payment_override_minor.is_some()
    }

    pub fn cash_account_label(&self) -> String {
        format!("{} {}", self.cash_account_number, self.cash_account_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoanSchedulePeriodRow {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub period_number: i32,
    pub due_date: NaiveDate,
    pub beginning_balance_minor: Cents,
    pub payment_minor: Cents,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub ending_balance_minor: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl LoanSchedulePeriodRow {
    pub fn to_domain(&self) -> SchedulePeriod {
        SchedulePeriod {
            period_number: self.period_number,
            due_date: self.due_date,
            beginning_balance_minor: self.beginning_balance_minor,
            payment_minor: self.payment_minor,
            interest_minor: self.interest_minor,
            principal_minor: self.principal_minor,
            ending_balance_minor: self.ending_balance_minor,
        }
    }
}

pub struct NewLoan<'a> {
    pub name: &'a str,
    pub lender_name: Option<&'a str>,
    pub direction: LoanDirection,
    pub day_count_convention: DayCountConvention,
    pub principal_minor: Cents,
    pub annual_rate_millipercent: i32,
    pub term_months: Option<i32>,
    pub interest_only_months: i32,
    pub amortization_months: Option<i32>,
    pub origination_date: NaiveDate,
    pub first_payment_date: NaiveDate,
    pub original_amount_minor: Option<Cents>,
    pub stub_interest_minor: Option<Cents>,
    pub stub_interest_date: Option<NaiveDate>,
    pub payment_override_minor: Option<Cents>,
    pub checkpoint_date: Option<NaiveDate>,
    pub monthly_escrow_minor: Option<Cents>,
    pub escrow_checkpoint_minor: Option<Cents>,
    pub liability_account_id: Uuid,
    pub interest_account_id: Uuid,
    pub cash_account_id: Uuid,
    pub escrow_account_id: Option<Uuid>,
    pub notes: Option<&'a str>,
}

pub struct UpdateLiveLoan<'a> {
    pub notes: Option<&'a str>,
    pub liability_account_id: Uuid,
    pub interest_account_id: Uuid,
    pub cash_account_id: Uuid,
    pub escrow_account_id: Option<Uuid>,
}

pub struct ImportLoan<'a> {
    pub name: &'a str,
    pub lender_name: Option<&'a str>,
    pub direction: LoanDirection,
    pub status: LoanStatus,
    pub day_count_convention: DayCountConvention,
    pub principal_minor: Cents,
    pub annual_rate_millipercent: i32,
    pub term_months: Option<i32>,
    pub interest_only_months: i32,
    pub amortization_months: Option<i32>,
    pub origination_date: NaiveDate,
    pub first_payment_date: NaiveDate,
    pub payment_minor: Option<Cents>,
    pub original_amount_minor: Option<Cents>,
    pub stub_interest_minor: Option<Cents>,
    pub stub_interest_date: Option<NaiveDate>,
    pub payment_override_minor: Option<Cents>,
    pub checkpoint_date: Option<NaiveDate>,
    pub monthly_escrow_minor: Option<Cents>,
    pub escrow_checkpoint_minor: Option<Cents>,
    pub liability_account_id: Uuid,
    pub interest_account_id: Uuid,
    pub cash_account_id: Uuid,
    pub escrow_account_id: Option<Uuid>,
    pub notes: Option<&'a str>,
    pub activated_at: Option<DateTime<Utc>>,
    pub schedule_generated_at: Option<DateTime<Utc>>,
    pub schedule_version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportSchedulePeriod {
    pub loan_id: Uuid,
    pub period_number: i32,
    pub due_date: NaiveDate,
    pub beginning_balance_minor: Cents,
    pub payment_minor: Cents,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub ending_balance_minor: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SELECT_LOAN_SQL: &str = "
    SELECT l.id,
           l.name,
           l.lender_name,
           l.direction,
           l.status,
           l.day_count_convention,
           l.principal_cents,
           l.annual_rate_millipercent,
           l.term_months,
           l.interest_only_months,
           l.amortization_months,
           l.origination_date,
           l.first_payment_date,
           l.payment_cents,
           l.original_amount_cents,
           l.stub_interest_cents,
           l.stub_interest_date,
           l.payment_override_cents,
           l.checkpoint_date,
           l.monthly_escrow_cents,
           l.escrow_checkpoint_cents,
           l.liability_account_id,
           l.interest_account_id,
           l.cash_account_id,
           ca.number AS cash_account_number,
           ca.name AS cash_account_name,
           l.escrow_account_id,
           l.notes,
           l.activated_at,
           l.schedule_generated_at,
           l.schedule_version,
           l.created_at,
           l.updated_at
    FROM loans l
    JOIN accounts ca ON ca.company_id = l.company_id AND ca.id = l.cash_account_id
";

fn loan_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<LoanRow> {
    let raw_dir: &str = r.get("direction");
    let direction =
        LoanDirection::parse(raw_dir).ok_or_else(|| anyhow::anyhow!("invalid loans.direction in db: {raw_dir:?}"))?;
    let raw_status: &str = r.get("status");
    let status =
        LoanStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid loans.status in db: {raw_status:?}"))?;
    let raw_conv: &str = r.get("day_count_convention");
    let day_count_convention = DayCountConvention::parse(raw_conv)
        .ok_or_else(|| anyhow::anyhow!("invalid loans.day_count_convention in db: {raw_conv:?}"))?;

    Ok(LoanRow {
        id: r.get("id"),
        name: r.get("name"),
        lender_name: r.get("lender_name"),
        direction,
        status,
        day_count_convention,
        principal_minor: Cents(r.get("principal_cents")),
        annual_rate_millipercent: r.get("annual_rate_millipercent"),
        term_months: r.get("term_months"),
        interest_only_months: r.get("interest_only_months"),
        amortization_months: r.get("amortization_months"),
        origination_date: r.get("origination_date"),
        first_payment_date: r.get("first_payment_date"),
        payment_minor: r.get::<Option<i64>, _>("payment_cents").map(Cents),
        original_amount_minor: r.get::<Option<i64>, _>("original_amount_cents").map(Cents),
        stub_interest_minor: r.get::<Option<i64>, _>("stub_interest_cents").map(Cents),
        stub_interest_date: r.get("stub_interest_date"),
        payment_override_minor: r.get::<Option<i64>, _>("payment_override_cents").map(Cents),
        checkpoint_date: r.get("checkpoint_date"),
        monthly_escrow_minor: r.get::<Option<i64>, _>("monthly_escrow_cents").map(Cents),
        escrow_checkpoint_minor: r.get::<Option<i64>, _>("escrow_checkpoint_cents").map(Cents),
        liability_account_id: r.get("liability_account_id"),
        interest_account_id: r.get("interest_account_id"),
        cash_account_id: r.get("cash_account_id"),
        cash_account_number: r.get("cash_account_number"),
        cash_account_name: r.get("cash_account_name"),
        escrow_account_id: r.get("escrow_account_id"),
        notes: r.get("notes"),
        activated_at: r.get("activated_at"),
        schedule_generated_at: r.get("schedule_generated_at"),
        schedule_version: r.get("schedule_version"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn period_from_row(r: &sqlx::postgres::PgRow) -> LoanSchedulePeriodRow {
    LoanSchedulePeriodRow {
        id: r.get("id"),
        loan_id: r.get("loan_id"),
        period_number: r.get("period_number"),
        due_date: r.get("due_date"),
        beginning_balance_minor: Cents(r.get("beginning_balance_cents")),
        payment_minor: Cents(r.get("payment_cents")),
        interest_minor: Cents(r.get("interest_cents")),
        principal_minor: Cents(r.get("principal_cents")),
        ending_balance_minor: Cents(r.get("ending_balance_cents")),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// Lists all loans for the current company newest first, optionally filtered by status.
pub async fn list(tx: &mut Tx, status: Option<LoanStatus>) -> anyhow::Result<Vec<LoanRow>> {
    let sql = format!(
        "{SELECT_LOAN_SQL}
         WHERE ($1::text IS NULL OR l.status = $1)
         ORDER BY l.created_at DESC, l.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(LoanStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(loan_from_row).collect()
}

/// Fetches a single loan by ID.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<LoanRow>> {
    let sql = format!("{SELECT_LOAN_SQL} WHERE l.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(loan_from_row).transpose()
}

/// Locks (`FOR UPDATE` on `loans`) and fetches a single loan by ID.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<LoanRow>> {
    let sql = format!("{SELECT_LOAN_SQL} WHERE l.id = $1 FOR UPDATE OF l");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(loan_from_row).transpose()
}

/// Lists schedule periods for one loan ordered by `period_number` ascending.
pub async fn list_schedule_periods(tx: &mut Tx, loan_id: Uuid) -> anyhow::Result<Vec<LoanSchedulePeriodRow>> {
    let rows = sqlx::query(
        "SELECT id, loan_id, period_number, due_date,
                beginning_balance_cents, payment_cents, interest_cents,
                principal_cents, ending_balance_cents, created_at, updated_at
         FROM loan_schedule_periods
         WHERE loan_id = $1
         ORDER BY period_number ASC",
    )
    .bind(loan_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(period_from_row).collect())
}

/// Batch-loads schedule periods for multiple loans, keyed by `loan_id` and
/// ordered by `period_number` ascending.
pub async fn list_schedule_periods_for_loans(
    tx: &mut Tx,
    loan_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<LoanSchedulePeriodRow>>> {
    let mut out: HashMap<Uuid, Vec<LoanSchedulePeriodRow>> = HashMap::new();
    if loan_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT id, loan_id, period_number, due_date,
                beginning_balance_cents, payment_cents, interest_cents,
                principal_cents, ending_balance_cents, created_at, updated_at
         FROM loan_schedule_periods
         WHERE loan_id = ANY($1)
         ORDER BY loan_id ASC, period_number ASC",
    )
    .bind(loan_ids)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let sp = period_from_row(&row);
        out.entry(sp.loan_id).or_default().push(sp);
    }
    Ok(out)
}

async fn insert_schedule_periods(
    tx: &mut Tx,
    company_id: Uuid,
    loan_id: Uuid,
    periods: &[SchedulePeriod],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    for sp in periods {
        sqlx::query(
            "INSERT INTO loan_schedule_periods (
                 id, company_id, loan_id, period_number, due_date,
                 beginning_balance_cents, payment_cents, interest_cents,
                 principal_cents, ending_balance_cents, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
        )
        .bind(new_id())
        .bind(company_id)
        .bind(loan_id)
        .bind(sp.period_number)
        .bind(sp.due_date)
        .bind(sp.beginning_balance_minor.0)
        .bind(sp.payment_minor.0)
        .bind(sp.interest_minor.0)
        .bind(sp.principal_minor.0)
        .bind(sp.ending_balance_minor.0)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Inserts a new draft loan and its generated schedule in the same transaction.
pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewLoan<'_>,
    schedule: &GeneratedSchedule,
    now: DateTime<Utc>,
) -> anyhow::Result<LoanRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO loans (
             id, company_id, name, lender_name, direction, status, day_count_convention,
             principal_cents, annual_rate_millipercent, term_months, interest_only_months,
             amortization_months, origination_date, first_payment_date, payment_cents,
             original_amount_cents, stub_interest_cents, stub_interest_date,
             payment_override_cents, checkpoint_date, monthly_escrow_cents,
             escrow_checkpoint_cents, liability_account_id, interest_account_id,
             cash_account_id, escrow_account_id, notes,
             activated_at, schedule_generated_at, schedule_version,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, 'draft', $6,
             $7, $8, $9, $10,
             $11, $12, $13, $14,
             $15, $16, $17,
             $18, $19, $20,
             $21, $22, $23,
             $24, $25, $26,
             NULL, $27, 1,
             $27, $27
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.name)
    .bind(input.lender_name)
    .bind(input.direction.as_str())
    .bind(input.day_count_convention.as_str())
    .bind(input.principal_minor.0)
    .bind(input.annual_rate_millipercent)
    .bind(input.term_months)
    .bind(input.interest_only_months)
    .bind(input.amortization_months)
    .bind(input.origination_date)
    .bind(input.first_payment_date)
    .bind(schedule.payment_minor.0)
    .bind(input.original_amount_minor.map(|c| c.0))
    .bind(input.stub_interest_minor.map(|c| c.0))
    .bind(input.stub_interest_date)
    .bind(input.payment_override_minor.map(|c| c.0))
    .bind(input.checkpoint_date)
    .bind(input.monthly_escrow_minor.map(|c| c.0))
    .bind(input.escrow_checkpoint_minor.map(|c| c.0))
    .bind(input.liability_account_id)
    .bind(input.interest_account_id)
    .bind(input.cash_account_id)
    .bind(input.escrow_account_id)
    .bind(input.notes)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    insert_schedule_periods(tx, company_id, id, &schedule.periods, now).await?;

    get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly inserted loan {id} vanished"))
}

/// Updates a draft loan and replaces its schedule in the same transaction,
/// bumping `schedule_version`.
pub async fn update_draft(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    input: NewLoan<'_>,
    schedule: &GeneratedSchedule,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<LoanRow>> {
    let done = sqlx::query(
        "UPDATE loans
         SET name = $2,
             lender_name = $3,
             direction = $4,
             day_count_convention = $5,
             principal_cents = $6,
             annual_rate_millipercent = $7,
             term_months = $8,
             interest_only_months = $9,
             amortization_months = $10,
             origination_date = $11,
             first_payment_date = $12,
             payment_cents = $13,
             original_amount_cents = $14,
             stub_interest_cents = $15,
             stub_interest_date = $16,
             payment_override_cents = $17,
             checkpoint_date = $18,
             monthly_escrow_cents = $19,
             escrow_checkpoint_cents = $20,
             liability_account_id = $21,
             interest_account_id = $22,
             cash_account_id = $23,
             escrow_account_id = $24,
             notes = $25,
             schedule_generated_at = $26,
             schedule_version = schedule_version + 1,
             updated_at = $26
         WHERE id = $1 AND status = 'draft'",
    )
    .bind(id)
    .bind(input.name)
    .bind(input.lender_name)
    .bind(input.direction.as_str())
    .bind(input.day_count_convention.as_str())
    .bind(input.principal_minor.0)
    .bind(input.annual_rate_millipercent)
    .bind(input.term_months)
    .bind(input.interest_only_months)
    .bind(input.amortization_months)
    .bind(input.origination_date)
    .bind(input.first_payment_date)
    .bind(schedule.payment_minor.0)
    .bind(input.original_amount_minor.map(|c| c.0))
    .bind(input.stub_interest_minor.map(|c| c.0))
    .bind(input.stub_interest_date)
    .bind(input.payment_override_minor.map(|c| c.0))
    .bind(input.checkpoint_date)
    .bind(input.monthly_escrow_minor.map(|c| c.0))
    .bind(input.escrow_checkpoint_minor.map(|c| c.0))
    .bind(input.liability_account_id)
    .bind(input.interest_account_id)
    .bind(input.cash_account_id)
    .bind(input.escrow_account_id)
    .bind(input.notes)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }

    sqlx::query("DELETE FROM loan_schedule_periods WHERE loan_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    insert_schedule_periods(tx, company_id, id, &schedule.periods, now).await?;

    get(tx, id).await
}

/// Updates only notes and GL account mappings on an active or closed loan,
/// leaving its amortization schedule untouched.
pub async fn update_live(
    tx: &mut Tx,
    id: Uuid,
    input: UpdateLiveLoan<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<LoanRow>> {
    let done = sqlx::query(
        "UPDATE loans
         SET notes = $2,
             liability_account_id = $3,
             interest_account_id = $4,
             cash_account_id = $5,
             escrow_account_id = $6,
             updated_at = $7
         WHERE id = $1 AND status IN ('active', 'closed')",
    )
    .bind(id)
    .bind(input.notes)
    .bind(input.liability_account_id)
    .bind(input.interest_account_id)
    .bind(input.cash_account_id)
    .bind(input.escrow_account_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Transitions a draft loan to `active`, stamping `activated_at`.
pub async fn activate(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<LoanRow>> {
    let done = sqlx::query(
        "UPDATE loans
         SET status = 'active', activated_at = $2, updated_at = $2
         WHERE id = $1 AND status = 'draft'",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Deletes a draft loan (cascading its schedule periods). Returns `false` if
/// the loan does not exist or is not a draft.
pub async fn delete_draft(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let done = sqlx::query("DELETE FROM loans WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Inserts or updates a loan imported from Rails inside a savepoint so a single
/// bad row never aborts the outer import transaction.
pub async fn import_upsert_loan(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportLoan<'_>,
) -> anyhow::Result<(LoanRow, UpsertOutcome)> {
    if let Some(id) = existing_id
        && let Some(before) = get(tx, id).await?
    {
        let unchanged = before.name == row.name
            && before.lender_name.as_deref() == row.lender_name
            && before.direction == row.direction
            && before.status == row.status
            && before.day_count_convention == row.day_count_convention
            && before.principal_minor == row.principal_minor
            && before.annual_rate_millipercent == row.annual_rate_millipercent
            && before.term_months == row.term_months
            && before.interest_only_months == row.interest_only_months
            && before.amortization_months == row.amortization_months
            && before.origination_date == row.origination_date
            && before.first_payment_date == row.first_payment_date
            && before.payment_minor == row.payment_minor
            && before.original_amount_minor == row.original_amount_minor
            && before.stub_interest_minor == row.stub_interest_minor
            && before.stub_interest_date == row.stub_interest_date
            && before.payment_override_minor == row.payment_override_minor
            && before.checkpoint_date == row.checkpoint_date
            && before.monthly_escrow_minor == row.monthly_escrow_minor
            && before.escrow_checkpoint_minor == row.escrow_checkpoint_minor
            && before.liability_account_id == row.liability_account_id
            && before.interest_account_id == row.interest_account_id
            && before.cash_account_id == row.cash_account_id
            && before.escrow_account_id == row.escrow_account_id
            && before.notes.as_deref() == row.notes
            && before.activated_at == row.activated_at
            && before.schedule_generated_at == row.schedule_generated_at
            && before.schedule_version == row.schedule_version;

        if unchanged {
            return Ok((before, UpsertOutcome::Unchanged));
        }

        let mut sp = tx.begin().await?;
        sqlx::query(
            "UPDATE loans
             SET name = $2,
                 lender_name = $3,
                 direction = $4,
                 status = $5,
                 day_count_convention = $6,
                 principal_cents = $7,
                 annual_rate_millipercent = $8,
                 term_months = $9,
                 interest_only_months = $10,
                 amortization_months = $11,
                 origination_date = $12,
                 first_payment_date = $13,
                 payment_cents = $14,
                 original_amount_cents = $15,
                 stub_interest_cents = $16,
                 stub_interest_date = $17,
                 payment_override_cents = $18,
                 checkpoint_date = $19,
                 monthly_escrow_cents = $20,
                 escrow_checkpoint_cents = $21,
                 liability_account_id = $22,
                 interest_account_id = $23,
                 cash_account_id = $24,
                 escrow_account_id = $25,
                 notes = $26,
                 activated_at = $27,
                 schedule_generated_at = $28,
                 schedule_version = $29,
                 updated_at = $30
             WHERE id = $1",
        )
        .bind(id)
        .bind(row.name)
        .bind(row.lender_name)
        .bind(row.direction.as_str())
        .bind(row.status.as_str())
        .bind(row.day_count_convention.as_str())
        .bind(row.principal_minor.0)
        .bind(row.annual_rate_millipercent)
        .bind(row.term_months)
        .bind(row.interest_only_months)
        .bind(row.amortization_months)
        .bind(row.origination_date)
        .bind(row.first_payment_date)
        .bind(row.payment_minor.map(|c| c.0))
        .bind(row.original_amount_minor.map(|c| c.0))
        .bind(row.stub_interest_minor.map(|c| c.0))
        .bind(row.stub_interest_date)
        .bind(row.payment_override_minor.map(|c| c.0))
        .bind(row.checkpoint_date)
        .bind(row.monthly_escrow_minor.map(|c| c.0))
        .bind(row.escrow_checkpoint_minor.map(|c| c.0))
        .bind(row.liability_account_id)
        .bind(row.interest_account_id)
        .bind(row.cash_account_id)
        .bind(row.escrow_account_id)
        .bind(row.notes)
        .bind(row.activated_at)
        .bind(row.schedule_generated_at)
        .bind(row.schedule_version)
        .bind(row.updated_at)
        .execute(&mut *sp)
        .await?;
        sp.commit().await?;

        let updated = get(tx, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("updated loan {id} vanished"))?;
        return Ok((updated, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let mut sp = tx.begin().await?;
    sqlx::query(
        "INSERT INTO loans (
             id, company_id, name, lender_name, direction, status, day_count_convention,
             principal_cents, annual_rate_millipercent, term_months, interest_only_months,
             amortization_months, origination_date, first_payment_date, payment_cents,
             original_amount_cents, stub_interest_cents, stub_interest_date,
             payment_override_cents, checkpoint_date, monthly_escrow_cents,
             escrow_checkpoint_cents, liability_account_id, interest_account_id,
             cash_account_id, escrow_account_id, notes,
             activated_at, schedule_generated_at, schedule_version,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7,
             $8, $9, $10, $11,
             $12, $13, $14, $15,
             $16, $17, $18,
             $19, $20, $21,
             $22, $23, $24,
             $25, $26, $27,
             $28, $29, $30,
             $31, $32
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.name)
    .bind(row.lender_name)
    .bind(row.direction.as_str())
    .bind(row.status.as_str())
    .bind(row.day_count_convention.as_str())
    .bind(row.principal_minor.0)
    .bind(row.annual_rate_millipercent)
    .bind(row.term_months)
    .bind(row.interest_only_months)
    .bind(row.amortization_months)
    .bind(row.origination_date)
    .bind(row.first_payment_date)
    .bind(row.payment_minor.map(|c| c.0))
    .bind(row.original_amount_minor.map(|c| c.0))
    .bind(row.stub_interest_minor.map(|c| c.0))
    .bind(row.stub_interest_date)
    .bind(row.payment_override_minor.map(|c| c.0))
    .bind(row.checkpoint_date)
    .bind(row.monthly_escrow_minor.map(|c| c.0))
    .bind(row.escrow_checkpoint_minor.map(|c| c.0))
    .bind(row.liability_account_id)
    .bind(row.interest_account_id)
    .bind(row.cash_account_id)
    .bind(row.escrow_account_id)
    .bind(row.notes)
    .bind(row.activated_at)
    .bind(row.schedule_generated_at)
    .bind(row.schedule_version)
    .bind(row.created_at)
    .bind(row.updated_at)
    .execute(&mut *sp)
    .await?;
    sp.commit().await?;

    let inserted = get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("imported loan {id} vanished"))?;
    Ok((inserted, UpsertOutcome::Inserted))
}

/// Inserts or updates a schedule period imported from Rails. Matches first by
/// `existing_id`, then by `(loan_id, period_number)` for idempotency.
pub async fn import_upsert_schedule_period(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportSchedulePeriod,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let existing = if let Some(id) = existing_id {
        sqlx::query(
            "SELECT id, loan_id, period_number, due_date,
                    beginning_balance_cents, payment_cents, interest_cents,
                    principal_cents, ending_balance_cents, created_at, updated_at
             FROM loan_schedule_periods
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .as_ref()
        .map(period_from_row)
    } else {
        sqlx::query(
            "SELECT id, loan_id, period_number, due_date,
                    beginning_balance_cents, payment_cents, interest_cents,
                    principal_cents, ending_balance_cents, created_at, updated_at
             FROM loan_schedule_periods
             WHERE loan_id = $1 AND period_number = $2",
        )
        .bind(row.loan_id)
        .bind(row.period_number)
        .fetch_optional(&mut **tx)
        .await?
        .as_ref()
        .map(period_from_row)
    };

    if let Some(before) = existing {
        let unchanged = before.loan_id == row.loan_id
            && before.period_number == row.period_number
            && before.due_date == row.due_date
            && before.beginning_balance_minor == row.beginning_balance_minor
            && before.payment_minor == row.payment_minor
            && before.interest_minor == row.interest_minor
            && before.principal_minor == row.principal_minor
            && before.ending_balance_minor == row.ending_balance_minor;

        if unchanged {
            return Ok((before.id, UpsertOutcome::Unchanged));
        }

        let mut sp = tx.begin().await?;
        sqlx::query(
            "UPDATE loan_schedule_periods
             SET due_date = $2,
                 beginning_balance_cents = $3,
                 payment_cents = $4,
                 interest_cents = $5,
                 principal_cents = $6,
                 ending_balance_cents = $7,
                 updated_at = $8
             WHERE id = $1",
        )
        .bind(before.id)
        .bind(row.due_date)
        .bind(row.beginning_balance_minor.0)
        .bind(row.payment_minor.0)
        .bind(row.interest_minor.0)
        .bind(row.principal_minor.0)
        .bind(row.ending_balance_minor.0)
        .bind(row.updated_at)
        .execute(&mut *sp)
        .await?;
        sp.commit().await?;

        return Ok((before.id, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let mut sp = tx.begin().await?;
    sqlx::query(
        "INSERT INTO loan_schedule_periods (
             id, company_id, loan_id, period_number, due_date,
             beginning_balance_cents, payment_cents, interest_cents,
             principal_cents, ending_balance_cents, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.loan_id)
    .bind(row.period_number)
    .bind(row.due_date)
    .bind(row.beginning_balance_minor.0)
    .bind(row.payment_minor.0)
    .bind(row.interest_minor.0)
    .bind(row.principal_minor.0)
    .bind(row.ending_balance_minor.0)
    .bind(row.created_at)
    .bind(row.updated_at)
    .execute(&mut *sp)
    .await?;
    sp.commit().await?;

    Ok((id, UpsertOutcome::Inserted))
}
