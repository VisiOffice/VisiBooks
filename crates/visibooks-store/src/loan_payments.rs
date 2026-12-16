//! Storage for loan payments, escrow changes, schedule recast updates, and
//! pending bank-row candidate queries for active loans.
//!
//! Every query runs inside a company-scoped [`Tx`] from [`crate::Store::begin`],
//! protected by forced row-level security.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::loan::{LoanDirection, LoanStatus, SchedulePeriod};
use visibooks_domain::loan_payment::{EscrowChangePoint, LoanPaymentLifecycleStatus, RecordedPaymentRef};

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug)]
pub enum WriteError {
    DuplicateActivePeriod,
    EscrowChangeInUse,
    ForeignKeyViolation(String),
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateActivePeriod => f.write_str("a payment is already recorded for this schedule period"),
            WriteError::EscrowChangeInUse => {
                f.write_str("cannot delete an escrow change that a recorded payment relied on")
            }
            WriteError::ForeignKeyViolation(c) => write!(f, "foreign key violation ({c})"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_sqlx_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        match db_err.code().as_deref() {
            Some("23505") if db_err.constraint() == Some("loan_payments_one_active_per_period") => {
                return WriteError::DuplicateActivePeriod;
            }
            Some("23503") => {
                if db_err.constraint() == Some("loan_payments_escrow_change_fk") {
                    return WriteError::EscrowChangeInUse;
                }
                return WriteError::ForeignKeyViolation(db_err.constraint().unwrap_or("unknown").to_owned());
            }
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

// ── Loan Payments ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoanPaymentRow {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub period_number: Option<i32>,
    pub payment_date: NaiveDate,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub extra_principal_minor: Cents,
    pub escrow_minor: Cents,
    pub total_minor: Cents,
    pub journal_entry_id: Option<Uuid>,
    pub imported_transaction_id: Option<Uuid>,
    pub escrow_change_id: Option<Uuid>,
    pub lifecycle_status: LoanPaymentLifecycleStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: Value,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl LoanPaymentRow {
    pub fn is_principal_only(&self) -> bool {
        self.period_number.is_none()
    }

    pub fn to_recorded_ref(&self) -> RecordedPaymentRef {
        RecordedPaymentRef {
            period_number: self.period_number,
            payment_date: self.payment_date,
            interest_minor: self.interest_minor,
            principal_minor: self.principal_minor,
            extra_principal_minor: self.extra_principal_minor,
            escrow_minor: self.escrow_minor,
            total_minor: self.total_minor,
            escrow_change_id: self.escrow_change_id,
        }
    }
}

pub struct NewLoanPayment<'a> {
    pub loan_id: Uuid,
    pub period_number: Option<i32>,
    pub payment_date: NaiveDate,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub extra_principal_minor: Cents,
    pub escrow_minor: Cents,
    pub total_minor: Cents,
    pub journal_entry_id: Option<Uuid>,
    pub imported_transaction_id: Option<Uuid>,
    pub escrow_change_id: Option<Uuid>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
    pub notes: Option<&'a str>,
}

pub struct ImportLoanPayment<'a> {
    pub loan_id: Uuid,
    pub period_number: Option<i32>,
    pub payment_date: NaiveDate,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub extra_principal_minor: Cents,
    pub escrow_minor: Cents,
    pub total_minor: Cents,
    pub journal_entry_id: Option<Uuid>,
    pub imported_transaction_id: Option<Uuid>,
    pub escrow_change_id: Option<Uuid>,
    pub lifecycle_status: LoanPaymentLifecycleStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<&'a str>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
    pub notes: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const PAYMENT_COLS: &str = "id, loan_id, period_number, payment_date,
    interest_cents, principal_cents, extra_principal_cents, escrow_cents, total_cents,
    journal_entry_id, imported_transaction_id, escrow_change_id,
    lifecycle_status, created_by_kind, created_by_id,
    ended_by_kind, ended_by_id, ended_at, end_reason,
    mutation_decision_id, evidence, notes, created_at, updated_at";

fn payment_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<LoanPaymentRow> {
    let raw_status: &str = r.get("lifecycle_status");
    let lifecycle_status = LoanPaymentLifecycleStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid loan_payments.lifecycle_status in db: {raw_status:?}"))?;
    let created_by_kind = parse_actor_kind(r.get::<Option<&str>, _>("created_by_kind"))?;
    let ended_by_kind = parse_actor_kind(r.get::<Option<&str>, _>("ended_by_kind"))?;

    Ok(LoanPaymentRow {
        id: r.get("id"),
        loan_id: r.get("loan_id"),
        period_number: r.get("period_number"),
        payment_date: r.get("payment_date"),
        interest_minor: Cents(r.get("interest_cents")),
        principal_minor: Cents(r.get("principal_cents")),
        extra_principal_minor: Cents(r.get("extra_principal_cents")),
        escrow_minor: Cents(r.get("escrow_cents")),
        total_minor: Cents(r.get("total_cents")),
        journal_entry_id: r.get("journal_entry_id"),
        imported_transaction_id: r.get("imported_transaction_id"),
        escrow_change_id: r.get("escrow_change_id"),
        lifecycle_status,
        created_by_kind,
        created_by_id: r.get("created_by_id"),
        ended_by_kind,
        ended_by_id: r.get("ended_by_id"),
        ended_at: r.get("ended_at"),
        end_reason: r.get("end_reason"),
        mutation_decision_id: r.get("mutation_decision_id"),
        evidence: r.get("evidence"),
        notes: r.get("notes"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub async fn get_payment(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<LoanPaymentRow>> {
    let sql = format!("SELECT {PAYMENT_COLS} FROM loan_payments WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(payment_from_row).transpose()
}

pub async fn get_payment_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<LoanPaymentRow>> {
    let sql = format!("SELECT {PAYMENT_COLS} FROM loan_payments WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(payment_from_row).transpose()
}

pub async fn list_active_payments(tx: &mut Tx, loan_id: Uuid) -> anyhow::Result<Vec<LoanPaymentRow>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS}
         FROM loan_payments
         WHERE loan_id = $1 AND lifecycle_status = 'active'
         ORDER BY payment_date ASC, period_number ASC NULLS LAST, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(loan_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(payment_from_row).collect()
}

pub async fn list_all_payments(tx: &mut Tx, loan_id: Uuid) -> anyhow::Result<Vec<LoanPaymentRow>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS}
         FROM loan_payments
         WHERE loan_id = $1
         ORDER BY payment_date ASC, period_number ASC NULLS LAST, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(loan_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(payment_from_row).collect()
}

pub async fn list_active_payments_for_loans(
    tx: &mut Tx,
    loan_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<LoanPaymentRow>>> {
    let mut out: HashMap<Uuid, Vec<LoanPaymentRow>> = HashMap::new();
    if loan_ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT {PAYMENT_COLS}
         FROM loan_payments
         WHERE loan_id = ANY($1) AND lifecycle_status = 'active'
         ORDER BY loan_id ASC, payment_date ASC, period_number ASC NULLS LAST, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(loan_ids)
        .fetch_all(&mut **tx)
        .await?;
    for row in rows {
        let lp = payment_from_row(&row)?;
        out.entry(lp.loan_id).or_default().push(lp);
    }
    Ok(out)
}

pub async fn create_payment(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewLoanPayment<'_>,
    now: DateTime<Utc>,
) -> Result<LoanPaymentRow, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO loan_payments (
             id, company_id, loan_id, period_number, payment_date,
             interest_cents, principal_cents, extra_principal_cents, escrow_cents, total_cents,
             journal_entry_id, imported_transaction_id, escrow_change_id,
             lifecycle_status, created_by_kind, created_by_id,
             mutation_decision_id, evidence, notes, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             $6, $7, $8, $9, $10,
             $11, $12, $13,
             'active', $14, $15,
             $16, $17, $18, $19, $19
         )
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.loan_id)
        .bind(input.period_number)
        .bind(input.payment_date)
        .bind(input.interest_minor.0)
        .bind(input.principal_minor.0)
        .bind(input.extra_principal_minor.0)
        .bind(input.escrow_minor.0)
        .bind(input.total_minor.0)
        .bind(input.journal_entry_id)
        .bind(input.imported_transaction_id)
        .bind(input.escrow_change_id)
        .bind(input.created_by_kind.map(ActorKind::as_str))
        .bind(input.created_by_id)
        .bind(input.mutation_decision_id)
        .bind(input.evidence)
        .bind(input.notes)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;

    payment_from_row(&row).map_err(WriteError::Db)
}

pub async fn void_payment(
    tx: &mut Tx,
    id: Uuid,
    ended_by_kind: Option<ActorKind>,
    ended_by_id: Option<Uuid>,
    end_reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<LoanPaymentRow>> {
    let sql = format!(
        "UPDATE loan_payments
         SET lifecycle_status = 'voided',
             ended_by_kind = $2,
             ended_by_id = $3,
             ended_at = $4,
             end_reason = $5,
             updated_at = $4
         WHERE id = $1 AND lifecycle_status = 'active'
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ended_by_kind.map(ActorKind::as_str))
        .bind(ended_by_id)
        .bind(now)
        .bind(end_reason)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(payment_from_row).transpose()
}

pub async fn has_referencing_payments(tx: &mut Tx, escrow_change_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (
             SELECT 1 FROM loan_payments
             WHERE escrow_change_id = $1
         ) AS found",
    )
    .bind(escrow_change_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

/// Applies recast updates to changed `loan_schedule_periods` rows and bumps
/// `loans.schedule_version` when at least one period changed.
pub async fn apply_recast_periods(
    tx: &mut Tx,
    loan_id: Uuid,
    updated_periods: &[SchedulePeriod],
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    if updated_periods.is_empty() {
        return Ok(0);
    }
    let mut updated = 0usize;
    for sp in updated_periods {
        let done = sqlx::query(
            "UPDATE loan_schedule_periods
             SET beginning_balance_cents = $3,
                 payment_cents = $4,
                 interest_cents = $5,
                 principal_cents = $6,
                 ending_balance_cents = $7,
                 updated_at = $8
             WHERE loan_id = $1 AND period_number = $2",
        )
        .bind(loan_id)
        .bind(sp.period_number)
        .bind(sp.beginning_balance_minor.0)
        .bind(sp.payment_minor.0)
        .bind(sp.interest_minor.0)
        .bind(sp.principal_minor.0)
        .bind(sp.ending_balance_minor.0)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        updated += done.rows_affected() as usize;
    }

    if updated > 0 {
        sqlx::query(
            "UPDATE loans
             SET schedule_version = schedule_version + 1,
                 updated_at = $2
             WHERE id = $1",
        )
        .bind(loan_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }

    Ok(updated)
}

/// Transitions a live loan's status (`active <-> closed`).
pub async fn set_loan_status(
    tx: &mut Tx,
    loan_id: Uuid,
    status: LoanStatus,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE loans
         SET status = $2, updated_at = $3
         WHERE id = $1 AND status IN ('active', 'closed')",
    )
    .bind(loan_id)
    .bind(status.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

// ── Escrow Changes ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EscrowChangeRow {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub effective_date: NaiveDate,
    pub monthly_escrow_minor: Cents,
    pub notes: Option<String>,
    pub filename: Option<String>,
    pub sha256: Option<String>,
    pub blob_key: Option<String>,
    pub file_size_bytes: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl EscrowChangeRow {
    pub fn to_point(&self) -> EscrowChangePoint {
        EscrowChangePoint {
            id: self.id,
            effective_date: self.effective_date,
            monthly_escrow_minor: self.monthly_escrow_minor,
        }
    }
}

pub struct NewEscrowChange<'a> {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub effective_date: NaiveDate,
    pub monthly_escrow_minor: Cents,
    pub notes: Option<&'a str>,
    pub filename: Option<&'a str>,
    pub sha256: Option<&'a str>,
    pub blob_key: Option<&'a str>,
    pub file_size_bytes: Option<i64>,
}

pub struct ImportEscrowChange<'a> {
    pub id: Uuid,
    pub loan_id: Uuid,
    pub effective_date: NaiveDate,
    pub monthly_escrow_minor: Cents,
    pub notes: Option<&'a str>,
    pub filename: Option<&'a str>,
    pub sha256: Option<&'a str>,
    pub blob_key: Option<&'a str>,
    pub file_size_bytes: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const ESCROW_COLS: &str = "id, loan_id, effective_date, monthly_escrow_cents,
    notes, filename, sha256, blob_key, file_size_bytes, created_at, updated_at";

fn escrow_from_row(r: &sqlx::postgres::PgRow) -> EscrowChangeRow {
    EscrowChangeRow {
        id: r.get("id"),
        loan_id: r.get("loan_id"),
        effective_date: r.get("effective_date"),
        monthly_escrow_minor: Cents(r.get("monthly_escrow_cents")),
        notes: r.get("notes"),
        filename: r.get("filename"),
        sha256: r.get("sha256"),
        blob_key: r.get("blob_key"),
        file_size_bytes: r.get("file_size_bytes"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn list_escrow_changes(tx: &mut Tx, loan_id: Uuid) -> anyhow::Result<Vec<EscrowChangeRow>> {
    let sql = format!(
        "SELECT {ESCROW_COLS}
         FROM escrow_changes
         WHERE loan_id = $1
         ORDER BY effective_date ASC, created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(loan_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(escrow_from_row).collect())
}

pub async fn list_escrow_changes_for_loans(
    tx: &mut Tx,
    loan_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<EscrowChangeRow>>> {
    let mut out: HashMap<Uuid, Vec<EscrowChangeRow>> = HashMap::new();
    if loan_ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT {ESCROW_COLS}
         FROM escrow_changes
         WHERE loan_id = ANY($1)
         ORDER BY loan_id ASC, effective_date ASC, created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(loan_ids)
        .fetch_all(&mut **tx)
        .await?;
    for row in rows {
        let ec = escrow_from_row(&row);
        out.entry(ec.loan_id).or_default().push(ec);
    }
    Ok(out)
}

pub async fn get_escrow_change(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<EscrowChangeRow>> {
    let sql = format!("SELECT {ESCROW_COLS} FROM escrow_changes WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(escrow_from_row))
}

pub async fn get_escrow_change_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<EscrowChangeRow>> {
    let sql = format!("SELECT {ESCROW_COLS} FROM escrow_changes WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(escrow_from_row))
}

pub async fn create_escrow_change(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewEscrowChange<'_>,
    now: DateTime<Utc>,
) -> Result<EscrowChangeRow, WriteError> {
    let sql = format!(
        "INSERT INTO escrow_changes (
             id, company_id, loan_id, effective_date, monthly_escrow_cents,
             notes, filename, sha256, blob_key, file_size_bytes,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
         RETURNING {ESCROW_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(input.id)
        .bind(company_id)
        .bind(input.loan_id)
        .bind(input.effective_date)
        .bind(input.monthly_escrow_minor.0)
        .bind(input.notes)
        .bind(input.filename)
        .bind(input.sha256)
        .bind(input.blob_key)
        .bind(input.file_size_bytes)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(escrow_from_row(&row))
}

pub async fn delete_escrow_change(tx: &mut Tx, id: Uuid) -> Result<Option<EscrowChangeRow>, WriteError> {
    let sql = format!("DELETE FROM escrow_changes WHERE id = $1 RETURNING {ESCROW_COLS}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(row.as_ref().map(escrow_from_row))
}

// ── Pending Bank Transaction Candidates ───────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateBankTransaction {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_gl_account_id: Option<Uuid>,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
}

/// Lists pending imported bank transactions on feed accounts mapped to
/// `cash_account_id`, filtered by the expected cash direction for `direction`,
/// ordered oldest first (`posted_on ASC, created_at ASC, id ASC`).
pub async fn list_pending_transactions_for_cash_account(
    tx: &mut Tx,
    cash_account_id: Uuid,
    direction: LoanDirection,
    limit: Option<i64>,
) -> anyhow::Result<Vec<CandidateBankTransaction>> {
    let want_positive = direction == LoanDirection::Lent;
    let rows = sqlx::query(
        "SELECT t.id,
                t.feed_account_id,
                fa.account_id AS feed_account_gl_account_id,
                t.posted_on,
                t.description,
                t.amount_cents
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         WHERE fa.account_id = $1
           AND t.status = 'pending'
           AND (($2::boolean AND t.amount_cents > 0) OR (NOT $2::boolean AND t.amount_cents < 0))
         ORDER BY t.posted_on ASC, t.created_at ASC, t.id ASC
         LIMIT COALESCE($3::bigint, 100000)",
    )
    .bind(cash_account_id)
    .bind(want_positive)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| CandidateBankTransaction {
            id: r.get("id"),
            feed_account_id: r.get("feed_account_id"),
            feed_account_gl_account_id: r.get("feed_account_gl_account_id"),
            posted_on: r.get("posted_on"),
            description: r.get("description"),
            amount_cents: Cents(r.get("amount_cents")),
        })
        .collect())
}

// ── Rails Import Upserts ──────────────────────────────────────────────────────

/// Upserts an escrow change imported from Rails inside a savepoint so one bad
/// row never aborts the outer company import transaction.
pub async fn import_upsert_escrow_change(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: ImportEscrowChange<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let sql = format!("SELECT {ESCROW_COLS} FROM escrow_changes WHERE id = $1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

        if let Some(row) = existing {
            let cur = escrow_from_row(&row);
            if cur.loan_id == imp.loan_id
                && cur.effective_date == imp.effective_date
                && cur.monthly_escrow_minor == imp.monthly_escrow_minor
                && cur.notes.as_deref() == imp.notes
                && cur.filename.as_deref() == imp.filename
                && cur.sha256.as_deref() == imp.sha256
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Unchanged));
            }

            sqlx::query(
                "UPDATE escrow_changes
                 SET effective_date = $2,
                     monthly_escrow_cents = $3,
                     notes = $4,
                     filename = $5,
                     sha256 = $6,
                     blob_key = COALESCE($7, blob_key),
                     file_size_bytes = COALESCE($8, file_size_bytes),
                     updated_at = $9
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.effective_date)
            .bind(imp.monthly_escrow_minor.0)
            .bind(imp.notes)
            .bind(imp.filename)
            .bind(imp.sha256)
            .bind(imp.blob_key)
            .bind(imp.file_size_bytes)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((id, UpsertOutcome::Updated));
        }
    }

    sqlx::query(
        "INSERT INTO escrow_changes (
             id, company_id, loan_id, effective_date, monthly_escrow_cents,
             notes, filename, sha256, blob_key, file_size_bytes,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(imp.id)
    .bind(company_id)
    .bind(imp.loan_id)
    .bind(imp.effective_date)
    .bind(imp.monthly_escrow_minor.0)
    .bind(imp.notes)
    .bind(imp.filename)
    .bind(imp.sha256)
    .bind(imp.blob_key)
    .bind(imp.file_size_bytes)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((imp.id, UpsertOutcome::Inserted))
}

/// Upserts a loan payment imported from Rails inside a savepoint so one bad row
/// never aborts the outer company import transaction.
pub async fn import_upsert_loan_payment(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: ImportLoanPayment<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let sql = format!("SELECT {PAYMENT_COLS} FROM loan_payments WHERE id = $1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

        if let Some(row) = existing {
            let cur = payment_from_row(&row).map_err(WriteError::Db)?;
            if cur.loan_id == imp.loan_id
                && cur.period_number == imp.period_number
                && cur.payment_date == imp.payment_date
                && cur.interest_minor == imp.interest_minor
                && cur.principal_minor == imp.principal_minor
                && cur.extra_principal_minor == imp.extra_principal_minor
                && cur.escrow_minor == imp.escrow_minor
                && cur.total_minor == imp.total_minor
                && cur.journal_entry_id == imp.journal_entry_id
                && cur.imported_transaction_id == imp.imported_transaction_id
                && cur.escrow_change_id == imp.escrow_change_id
                && cur.lifecycle_status == imp.lifecycle_status
                && cur.ended_at == imp.ended_at
                && cur.end_reason.as_deref() == imp.end_reason
                && cur.notes.as_deref() == imp.notes
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Unchanged));
            }

            sqlx::query(
                "UPDATE loan_payments
                 SET period_number = $2,
                     payment_date = $3,
                     interest_cents = $4,
                     principal_cents = $5,
                     extra_principal_cents = $6,
                     escrow_cents = $7,
                     total_cents = $8,
                     journal_entry_id = $9,
                     imported_transaction_id = $10,
                     escrow_change_id = $11,
                     lifecycle_status = $12,
                     ended_by_kind = $13,
                     ended_by_id = $14,
                     ended_at = $15,
                     end_reason = $16,
                     mutation_decision_id = $17,
                     evidence = $18,
                     notes = $19,
                     updated_at = $20
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.period_number)
            .bind(imp.payment_date)
            .bind(imp.interest_minor.0)
            .bind(imp.principal_minor.0)
            .bind(imp.extra_principal_minor.0)
            .bind(imp.escrow_minor.0)
            .bind(imp.total_minor.0)
            .bind(imp.journal_entry_id)
            .bind(imp.imported_transaction_id)
            .bind(imp.escrow_change_id)
            .bind(imp.lifecycle_status.as_str())
            .bind(imp.ended_by_kind.map(ActorKind::as_str))
            .bind(imp.ended_by_id)
            .bind(imp.ended_at)
            .bind(imp.end_reason)
            .bind(imp.mutation_decision_id)
            .bind(imp.evidence)
            .bind(imp.notes)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((id, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO loan_payments (
             id, company_id, loan_id, period_number, payment_date,
             interest_cents, principal_cents, extra_principal_cents, escrow_cents, total_cents,
             journal_entry_id, imported_transaction_id, escrow_change_id,
             lifecycle_status, created_by_kind, created_by_id,
             ended_by_kind, ended_by_id, ended_at, end_reason,
             mutation_decision_id, evidence, notes, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             $6, $7, $8, $9, $10,
             $11, $12, $13,
             $14, $15, $16,
             $17, $18, $19, $20,
             $21, $22, $23, $24, $25
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.loan_id)
    .bind(imp.period_number)
    .bind(imp.payment_date)
    .bind(imp.interest_minor.0)
    .bind(imp.principal_minor.0)
    .bind(imp.extra_principal_minor.0)
    .bind(imp.escrow_minor.0)
    .bind(imp.total_minor.0)
    .bind(imp.journal_entry_id)
    .bind(imp.imported_transaction_id)
    .bind(imp.escrow_change_id)
    .bind(imp.lifecycle_status.as_str())
    .bind(imp.created_by_kind.map(ActorKind::as_str))
    .bind(imp.created_by_id)
    .bind(imp.ended_by_kind.map(ActorKind::as_str))
    .bind(imp.ended_by_id)
    .bind(imp.ended_at)
    .bind(imp.end_reason)
    .bind(imp.mutation_decision_id)
    .bind(imp.evidence)
    .bind(imp.notes)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}
