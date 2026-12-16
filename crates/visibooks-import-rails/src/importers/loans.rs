//! Imports Rails `books_loans` and `books_loan_schedule_periods` (team-owned
//! rows) into VisiBooks `loans` and `loan_schedule_periods`, recording ID
//! mappings in `import_id_map`.
//!
//! Runs after `books_accounts` so `liability_account_id`,
//! `interest_account_id`, `cash_account_id`, and `escrow_account_id` resolve
//! through `import_id_map`. Bad rows are flagged and skipped without aborting
//! the company import.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::loan::{
    self, DayCountConvention, LoanDirection, LoanStatus, LoanTerms, MAX_NAME_CHARS, MAX_NOTES_CHARS,
};
use visibooks_store::loans::{self as store_loans, ImportLoan, ImportSchedulePeriod};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_LOANS: &str = "books_loans";
pub const RAILS_TABLE_LOAN_SCHEDULE_PERIODS: &str = "books_loan_schedule_periods";

pub struct LoansImporter;
pub struct LoanSchedulePeriodsImporter;

fn normalize_opt_trimmed(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl TableImporter for LoansImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_LOANS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_LOANS);
            if !cx.rails_table_exists(RAILS_TABLE_LOANS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, lender_name, direction, status, day_count_convention,
                        principal_minor, annual_rate_bps, term_months, interest_only_months,
                        amortization_months, origination_date, first_payment_date,
                        payment_minor, original_amount_minor, stub_interest_minor,
                        stub_interest_date, payment_override_minor, checkpoint_date,
                        monthly_escrow_minor, escrow_checkpoint_minor,
                        liability_account_id, interest_account_id, cash_account_id,
                        escrow_account_id, notes,
                        activated_at::timestamptz AS activated_at,
                        schedule_generated_at::timestamptz AS schedule_generated_at,
                        schedule_version,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_loans
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_LOANS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let raw_lender: Option<String> = row.get("lender_name");
                let raw_direction: i32 = row.get("direction");
                let raw_status: i32 = row.get("status");
                let raw_convention: i32 = row.get("day_count_convention");
                let principal_minor = Cents(row.get::<i64, _>("principal_minor"));
                let annual_rate_millipercent: i32 = row.get("annual_rate_bps");
                let raw_term_months: Option<i32> = row.get("term_months");
                let interest_only_months: i32 = row.get("interest_only_months");
                let amortization_months: Option<i32> = row.get("amortization_months");
                let origination_date: NaiveDate = row.get("origination_date");
                let first_payment_date: NaiveDate = row.get("first_payment_date");
                let payment_minor = row.get::<Option<i64>, _>("payment_minor").map(Cents);
                let original_amount_minor = row.get::<Option<i64>, _>("original_amount_minor").map(Cents);
                let stub_interest_minor = row.get::<Option<i64>, _>("stub_interest_minor").map(Cents);
                let stub_interest_date: Option<NaiveDate> = row.get("stub_interest_date");
                let payment_override_minor = row.get::<Option<i64>, _>("payment_override_minor").map(Cents);
                let checkpoint_date: Option<NaiveDate> = row.get("checkpoint_date");
                let monthly_escrow_minor = row.get::<Option<i64>, _>("monthly_escrow_minor").map(Cents);
                let raw_escrow_checkpoint = row.get::<Option<i64>, _>("escrow_checkpoint_minor").map(Cents);
                let rails_liability_acct: i64 = row.get("liability_account_id");
                let rails_interest_acct: i64 = row.get("interest_account_id");
                let rails_cash_acct: i64 = row.get("cash_account_id");
                let rails_escrow_acct: Option<i64> = row.get("escrow_account_id");
                let raw_notes: Option<String> = row.get("notes");
                let activated_at: Option<DateTime<Utc>> = row.get("activated_at");
                let schedule_generated_at: Option<DateTime<Utc>> = row.get("schedule_generated_at");
                let schedule_version: i32 = row.get("schedule_version");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.as_deref().unwrap_or("").trim().to_owned();
                if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails loan {rails_id} has invalid name (empty or > {MAX_NAME_CHARS} chars); skipped"),
                    );
                    continue;
                }

                let Some(direction) = LoanDirection::from_rails_enum(raw_direction) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_direction",
                        format!("Rails loan {rails_id} has unknown direction value {raw_direction}; skipped"),
                    );
                    continue;
                };

                let Some(status) = LoanStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails loan {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(day_count_convention) = DayCountConvention::from_rails_enum(raw_convention) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_day_count_convention",
                        format!(
                            "Rails loan {rails_id} has unknown day_count_convention value {raw_convention}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&liability_account_id) = account_map.get(&rails_liability_acct) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_account",
                        format!(
                            "Rails loan {rails_id} references unimported liability_account_id {rails_liability_acct}; skipped"
                        ),
                    );
                    continue;
                };
                let Some(&interest_account_id) = account_map.get(&rails_interest_acct) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_account",
                        format!(
                            "Rails loan {rails_id} references unimported interest_account_id {rails_interest_acct}; skipped"
                        ),
                    );
                    continue;
                };
                let Some(&cash_account_id) = account_map.get(&rails_cash_acct) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_account",
                        format!(
                            "Rails loan {rails_id} references unimported cash_account_id {rails_cash_acct}; skipped"
                        ),
                    );
                    continue;
                };
                let escrow_account_id = match rails_escrow_acct {
                    None => None,
                    Some(eid) => match account_map.get(&eid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_account",
                                format!("Rails loan {rails_id} references unimported escrow_account_id {eid}; skipped"),
                            );
                            continue;
                        }
                    },
                };

                let lender_name = match normalize_opt_trimmed(raw_lender) {
                    Some(s) if s.chars().count() > MAX_NAME_CHARS => {
                        outcome.flag(
                            rails_id,
                            "field_too_long",
                            format!("Rails loan {rails_id} lender_name exceeds {MAX_NAME_CHARS} chars; truncated"),
                        );
                        Some(s.chars().take(MAX_NAME_CHARS).collect())
                    }
                    other => other,
                };

                let notes = match normalize_opt_trimmed(raw_notes) {
                    Some(s) if s.chars().count() > MAX_NOTES_CHARS => {
                        outcome.flag(
                            rails_id,
                            "field_too_long",
                            format!("Rails loan {rails_id} notes exceeds {MAX_NOTES_CHARS} chars; truncated"),
                        );
                        Some(s.chars().take(MAX_NOTES_CHARS).collect())
                    }
                    other => other,
                };

                let escrow_checkpoint_minor = match (direction, raw_escrow_checkpoint) {
                    (LoanDirection::Lent, Some(c)) if c.is_zero() => None,
                    (_, v) => v,
                };

                if let Some(pmt) = payment_minor
                    && !pmt.is_positive()
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_loan_terms",
                        format!(
                            "Rails loan {rails_id} has non-positive payment_minor {}; skipped",
                            pmt.0
                        ),
                    );
                    continue;
                }

                if schedule_version < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_loan_terms",
                        format!("Rails loan {rails_id} has negative schedule_version {schedule_version}; skipped"),
                    );
                    continue;
                }

                let terms = LoanTerms {
                    name: name.clone(),
                    lender_name: lender_name.clone(),
                    direction,
                    day_count_convention,
                    principal_minor,
                    annual_rate_millipercent,
                    term_months: raw_term_months,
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

                if let Err(err) = loan::validate_terms(&terms) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_loan_terms",
                        format!(
                            "Rails loan {rails_id} failed validation ({}): {}; skipped",
                            err.code, err.message
                        ),
                    );
                    continue;
                }

                let existing_id = existing_map.get(&rails_id).copied();
                let (loan_row, upsert) = store_loans::import_upsert_loan(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportLoan {
                        name: &name,
                        lender_name: lender_name.as_deref(),
                        direction,
                        status,
                        day_count_convention,
                        principal_minor,
                        annual_rate_millipercent,
                        term_months: raw_term_months,
                        interest_only_months,
                        amortization_months,
                        origination_date,
                        first_payment_date,
                        payment_minor,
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
                        activated_at,
                        schedule_generated_at,
                        schedule_version,
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_LOANS, rails_id, loan_row.id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for LoanSchedulePeriodsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_LOAN_SCHEDULE_PERIODS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_LOAN_SCHEDULE_PERIODS);
            if !cx.rails_table_exists(RAILS_TABLE_LOAN_SCHEDULE_PERIODS).await?
                || !cx.rails_table_exists(RAILS_TABLE_LOANS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT sp.id, sp.loan_id, sp.period_number, sp.due_date,
                        sp.beginning_balance_minor, sp.payment_minor, sp.interest_minor,
                        sp.principal_minor, sp.ending_balance_minor,
                        sp.created_at::timestamptz AS created_at,
                        sp.updated_at::timestamptz AS updated_at
                 FROM books_loan_schedule_periods sp
                 JOIN books_loans l ON l.id = sp.loan_id
                 WHERE l.owner_type = $1 AND l.owner_id = $2
                 ORDER BY sp.loan_id, sp.period_number, sp.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_LOAN_SCHEDULE_PERIODS).await?;
            let loan_map = cx.load_id_map(RAILS_TABLE_LOANS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_loan_id: i64 = row.get("loan_id");
                let period_number: i32 = row.get("period_number");
                let due_date: NaiveDate = row.get("due_date");
                let beginning_balance_minor = Cents(row.get::<i64, _>("beginning_balance_minor"));
                let payment_minor = Cents(row.get::<i64, _>("payment_minor"));
                let interest_minor = Cents(row.get::<i64, _>("interest_minor"));
                let principal_minor = Cents(row.get::<i64, _>("principal_minor"));
                let ending_balance_minor = Cents(row.get::<i64, _>("ending_balance_minor"));
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&loan_id) = loan_map.get(&rails_loan_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_loan",
                        format!(
                            "Rails loan_schedule_period {rails_id} references unimported loan_id {rails_loan_id}; skipped"
                        ),
                    );
                    continue;
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let (period_id, upsert) = store_loans::import_upsert_schedule_period(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportSchedulePeriod {
                        loan_id,
                        period_number,
                        due_date,
                        beginning_balance_minor,
                        payment_minor,
                        interest_minor,
                        principal_minor,
                        ending_balance_minor,
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_LOAN_SCHEDULE_PERIODS, rails_id, period_id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
