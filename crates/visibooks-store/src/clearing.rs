//! Payment clearing (undeposited funds) settlements storage. Every query runs
//! inside a company-scoped [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::clearing::{AwaitingPayment, BankRowContext, PaymentKind};
use visibooks_domain::ledger::EntryStatus;
use visibooks_domain::payment::{GlStatus, PaymentStatus};
use visibooks_domain::vendor_payment::VendorPaymentStatus;

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored clearing settlement row linking one bank transaction to one payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClearingSettlement {
    pub id: Uuid,
    pub imported_transaction_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_id: Option<Uuid>,
    pub vendor_payment_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Parameters for inserting one new clearing settlement row.
#[derive(Debug, Clone, Copy)]
pub struct NewClearingSettlement {
    pub imported_transaction_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_id: Option<Uuid>,
    pub vendor_payment_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
}

/// Parameters for importing one Rails `books_clearing_settlements` row.
#[derive(Debug, Clone, Copy)]
pub struct ImportClearingSettlement {
    pub imported_transaction_id: Uuid,
    pub payment_kind: PaymentKind,
    pub payment_id: Option<Uuid>,
    pub vendor_payment_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Customer payment locked `FOR UPDATE` with its clearing amount and settlement
/// status for `clearing.settle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedCustomerPaymentForSettle {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub contact_archived: bool,
    pub status: PaymentStatus,
    pub gl_status: Option<GlStatus>,
    pub journal_entry_id: Option<Uuid>,
    pub journal_entry_status: Option<EntryStatus>,
    pub clearing_amount_cents: Cents,
    pub already_settled: bool,
}

/// Vendor payment locked `FOR UPDATE` with its clearing amount and settlement
/// status for `clearing.settle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedVendorPaymentForSettle {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub contact_archived: bool,
    pub status: VendorPaymentStatus,
    pub gl_status: Option<GlStatus>,
    pub journal_entry_id: Option<Uuid>,
    pub journal_entry_status: Option<EntryStatus>,
    pub clearing_amount_cents: Cents,
    pub already_settled: bool,
}

/// Aggregated summary of awaiting payments for `clearing_comes_back_to_zero`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AwaitingInvariantSummary {
    pub customer_count: i64,
    pub vendor_count: i64,
    pub oldest_at: Option<DateTime<Utc>>,
}

#[derive(Debug)]
pub enum WriteError {
    AlreadySettled,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::AlreadySettled => f.write_str("payment has already been settled"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e
        && db_err.code().as_deref() == Some("23505")
        && matches!(
            db_err.constraint(),
            Some(
                "clearing_settlements_company_customer_payment_unique"
                    | "clearing_settlements_company_vendor_payment_unique"
            )
        )
    {
        return WriteError::AlreadySettled;
    }
    WriteError::Db(e.into())
}

const SETTLEMENT_COLS: &str = "id, imported_transaction_id, payment_kind, payment_id, vendor_payment_id, \
    amount_cents, created_by_kind, created_by_id, mutation_decision_id, created_at, updated_at";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn settlement_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ClearingSettlement> {
    let raw_kind: &str = r.get("payment_kind");
    let payment_kind = PaymentKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid clearing payment_kind in db: {raw_kind}"))?;
    Ok(ClearingSettlement {
        id: r.get("id"),
        imported_transaction_id: r.get("imported_transaction_id"),
        payment_kind,
        payment_id: r.get("payment_id"),
        vendor_payment_id: r.get("vendor_payment_id"),
        amount_cents: Cents(r.get("amount_cents")),
        created_by_kind: parse_actor_kind(r.get("created_by_kind"))?,
        created_by_id: r.get("created_by_id"),
        mutation_decision_id: r.get("mutation_decision_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub async fn insert(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewClearingSettlement,
    now: DateTime<Utc>,
) -> Result<ClearingSettlement, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO clearing_settlements ( \
             id, company_id, imported_transaction_id, payment_kind, payment_id, vendor_payment_id, \
             amount_cents, created_by_kind, created_by_id, mutation_decision_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, $9, $10, $11, $11 \
         ) RETURNING {SETTLEMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.imported_transaction_id)
        .bind(new.payment_kind.as_str())
        .bind(new.payment_id)
        .bind(new.vendor_payment_id)
        .bind(new.amount_cents.0)
        .bind(new.created_by_kind.map(ActorKind::as_str))
        .bind(new.created_by_id)
        .bind(new.mutation_decision_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    settlement_from_row(&row).map_err(WriteError::Db)
}

pub async fn list_for_transaction(
    tx: &mut Tx,
    imported_transaction_id: Uuid,
) -> anyhow::Result<Vec<ClearingSettlement>> {
    let sql = format!(
        "SELECT {SETTLEMENT_COLS} \
         FROM clearing_settlements \
         WHERE imported_transaction_id = $1 \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(imported_transaction_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(settlement_from_row).collect()
}

pub async fn find_by_customer_payment(tx: &mut Tx, payment_id: Uuid) -> anyhow::Result<Option<ClearingSettlement>> {
    let sql = format!(
        "SELECT {SETTLEMENT_COLS} \
         FROM clearing_settlements \
         WHERE payment_kind = 'customer' AND payment_id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(settlement_from_row).transpose()
}

pub async fn find_by_vendor_payment(
    tx: &mut Tx,
    vendor_payment_id: Uuid,
) -> anyhow::Result<Option<ClearingSettlement>> {
    let sql = format!(
        "SELECT {SETTLEMENT_COLS} \
         FROM clearing_settlements \
         WHERE payment_kind = 'vendor' AND vendor_payment_id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(vendor_payment_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(settlement_from_row).transpose()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ClearingSettlement>> {
    let sql = format!("SELECT {SETTLEMENT_COLS} FROM clearing_settlements WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(settlement_from_row).transpose()
}

/// Lists all confirmed customer payments whose posted journal entry touches
/// `clearing_account_id` and that have no row in `clearing_settlements`.
///
/// The clearing amount is read directly from the journal entry's lines on
/// `clearing_account_id` (so it automatically reflects net-of-fee postings).
pub async fn list_awaiting_customer_payments(
    tx: &mut Tx,
    clearing_account_id: Uuid,
    date_range: Option<(NaiveDate, NaiveDate)>,
) -> anyhow::Result<Vec<AwaitingPayment>> {
    let from = date_range.map(|(f, _)| f);
    let to = date_range.map(|(_, t)| t);

    let rows = sqlx::query(
        "SELECT
             p.id,
             p.contact_id,
             c.name AS contact_name,
             (p.received_at AT TIME ZONE 'UTC')::date AS dated_on,
             p.external_source,
             p.payment_reference,
             -- Refund entries crediting clearing (#75) reduce what is left to settle.
             (COALESCE(SUM(jl.amount_cents), 0) - COALESCE((
                 SELECT SUM(rl.amount_cents)
                 FROM payment_refunds r
                 JOIN journal_lines rl ON rl.journal_entry_id = r.journal_entry_id AND rl.account_id = $1
                 WHERE r.payment_id = p.id
                   AND r.status = 'posted'
             ), 0))::bigint AS clearing_amount_cents
         FROM payments p
         JOIN contacts c ON c.id = p.contact_id
         JOIN journal_entries je ON je.id = p.journal_entry_id AND je.status = 'posted'
         JOIN journal_lines jl ON jl.journal_entry_id = je.id AND jl.account_id = $1
         WHERE p.status IN ('confirmed', 'partially_refunded')
           AND p.gl_status = 'posted'
           AND p.journal_entry_id IS NOT NULL
           AND NOT EXISTS (
               SELECT 1
               FROM clearing_settlements cs
               WHERE cs.payment_kind = 'customer'
                 AND cs.payment_id = p.id
           )
           AND ($2::date IS NULL OR (p.received_at AT TIME ZONE 'UTC')::date >= $2)
           AND ($3::date IS NULL OR (p.received_at AT TIME ZONE 'UTC')::date <= $3)
         GROUP BY p.id, p.contact_id, c.name, p.received_at, p.external_source, p.payment_reference
         HAVING COALESCE(SUM(jl.amount_cents), 0) - COALESCE((
                 SELECT SUM(rl.amount_cents)
                 FROM payment_refunds r
                 JOIN journal_lines rl ON rl.journal_entry_id = r.journal_entry_id AND rl.account_id = $1
                 WHERE r.payment_id = p.id
                   AND r.status = 'posted'
             ), 0) > 0
         ORDER BY (p.received_at AT TIME ZONE 'UTC')::date ASC, p.id ASC",
    )
    .bind(clearing_account_id)
    .bind(from)
    .bind(to)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| AwaitingPayment {
            id: r.get("id"),
            payment_kind: PaymentKind::Customer,
            contact_id: r.get("contact_id"),
            contact_name: Some(r.get("contact_name")),
            dated_on: r.get("dated_on"),
            clearing_amount_cents: Cents(r.get("clearing_amount_cents")),
            external_source: r.get("external_source"),
            reference: r.get("payment_reference"),
        })
        .collect())
}

/// Lists all confirmed vendor payments whose posted journal entry touches
/// `clearing_account_id` and that have no row in `clearing_settlements`.
///
/// The clearing amount is read directly from the journal entry's lines on
/// `clearing_account_id` (matching Rails `Clearing.amount_in_clearing`).
pub async fn list_awaiting_vendor_payments(
    tx: &mut Tx,
    clearing_account_id: Uuid,
    date_range: Option<(NaiveDate, NaiveDate)>,
) -> anyhow::Result<Vec<AwaitingPayment>> {
    let from = date_range.map(|(f, _)| f);
    let to = date_range.map(|(_, t)| t);

    let rows = sqlx::query(
        "SELECT
             vp.id,
             vp.contact_id,
             c.name AS contact_name,
             (vp.paid_at AT TIME ZONE 'UTC')::date AS dated_on,
             vp.external_source,
             vp.payment_reference,
             COALESCE(SUM(jl.amount_cents), 0)::bigint AS clearing_amount_cents
         FROM vendor_payments vp
         JOIN contacts c ON c.id = vp.contact_id
         JOIN journal_entries je ON je.id = vp.journal_entry_id AND je.status = 'posted'
         JOIN journal_lines jl ON jl.journal_entry_id = je.id AND jl.account_id = $1
         WHERE vp.status = 'confirmed'
           AND vp.gl_status = 'posted'
           AND vp.journal_entry_id IS NOT NULL
           AND NOT EXISTS (
               SELECT 1
               FROM clearing_settlements cs
               WHERE cs.payment_kind = 'vendor'
                 AND cs.vendor_payment_id = vp.id
           )
           AND ($2::date IS NULL OR (vp.paid_at AT TIME ZONE 'UTC')::date >= $2)
           AND ($3::date IS NULL OR (vp.paid_at AT TIME ZONE 'UTC')::date <= $3)
         GROUP BY vp.id, vp.contact_id, c.name, vp.paid_at, vp.external_source, vp.payment_reference
         HAVING COALESCE(SUM(jl.amount_cents), 0) > 0
         ORDER BY (vp.paid_at AT TIME ZONE 'UTC')::date ASC, vp.id ASC",
    )
    .bind(clearing_account_id)
    .bind(from)
    .bind(to)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| AwaitingPayment {
            id: r.get("id"),
            payment_kind: PaymentKind::Vendor,
            contact_id: r.get("contact_id"),
            contact_name: Some(r.get("contact_name")),
            dated_on: r.get("dated_on"),
            clearing_amount_cents: Cents(r.get("clearing_amount_cents")),
            external_source: r.get("external_source"),
            reference: r.get("payment_reference"),
        })
        .collect())
}

/// Locks the requested customer payments in deterministic UUID order (`FOR UPDATE`)
/// and loads their clearing amount and settlement state.
pub async fn lock_customer_payments_for_settle(
    tx: &mut Tx,
    payment_ids: &[Uuid],
    clearing_account_id: Uuid,
) -> anyhow::Result<Vec<LockedCustomerPaymentForSettle>> {
    if payment_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Acquire row locks in deterministic UUID order to prevent deadlocks under
    // concurrent settlement requests.
    let _locked: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM payments WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(payment_ids)
        .fetch_all(&mut **tx)
        .await?;

    let rows = sqlx::query(
        "SELECT
             p.id,
             p.contact_id,
             c.name AS contact_name,
             (c.archived_at IS NOT NULL) AS contact_archived,
             p.status,
             p.gl_status,
             p.journal_entry_id,
             je.status AS journal_entry_status,
             (COALESCE((
                 SELECT SUM(jl.amount_cents)
                 FROM journal_lines jl
                 WHERE jl.journal_entry_id = je.id
                   AND je.status = 'posted'
                   AND jl.account_id = $2
             ), 0) - COALESCE((
                 SELECT SUM(rl.amount_cents)
                 FROM payment_refunds r
                 JOIN journal_lines rl ON rl.journal_entry_id = r.journal_entry_id AND rl.account_id = $2
                 WHERE r.payment_id = p.id
                   AND r.status = 'posted'
             ), 0))::bigint AS clearing_amount_cents,
             EXISTS (
                 SELECT 1
                 FROM clearing_settlements cs
                 WHERE cs.payment_kind = 'customer'
                   AND cs.payment_id = p.id
             ) AS already_settled
         FROM payments p
         JOIN contacts c ON c.id = p.contact_id
         LEFT JOIN journal_entries je ON je.id = p.journal_entry_id
         WHERE p.id = ANY($1)
         ORDER BY p.id ASC",
    )
    .bind(payment_ids)
    .bind(clearing_account_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_status: &str = r.get("status");
        let status =
            PaymentStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid payment status: {raw_status}"))?;
        let gl_status = match r.get::<Option<&str>, _>("gl_status") {
            Some(s) => Some(GlStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid gl_status: {s}"))?),
            None => None,
        };
        let journal_entry_status = match r.get::<Option<&str>, _>("journal_entry_status") {
            Some(s) => Some(EntryStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid entry status: {s}"))?),
            None => None,
        };
        out.push(LockedCustomerPaymentForSettle {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            contact_archived: r.get("contact_archived"),
            status,
            gl_status,
            journal_entry_id: r.get("journal_entry_id"),
            journal_entry_status,
            clearing_amount_cents: Cents(r.get("clearing_amount_cents")),
            already_settled: r.get("already_settled"),
        });
    }
    Ok(out)
}

/// Returns `true` if any of `ids` exists in the company's `payments` table
/// (used to report `wrong_payment_direction` when customer payments are passed
/// against an outflow).
pub async fn any_customer_payment_exists(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<bool> {
    if ids.is_empty() {
        return Ok(false);
    }
    let found: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM payments WHERE id = ANY($1))")
        .bind(ids)
        .fetch_one(&mut **tx)
        .await?;
    Ok(found)
}

/// Locks the requested vendor payments in deterministic UUID order (`FOR UPDATE`)
/// and loads their clearing amount and settlement state.
pub async fn lock_vendor_payments_for_settle(
    tx: &mut Tx,
    vendor_payment_ids: &[Uuid],
    clearing_account_id: Uuid,
) -> anyhow::Result<Vec<LockedVendorPaymentForSettle>> {
    if vendor_payment_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Acquire row locks in deterministic UUID order to prevent deadlocks under
    // concurrent settlement requests.
    let _locked: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM vendor_payments WHERE id = ANY($1) ORDER BY id FOR UPDATE")
            .bind(vendor_payment_ids)
            .fetch_all(&mut **tx)
            .await?;

    let rows = sqlx::query(
        "SELECT
             vp.id,
             vp.contact_id,
             c.name AS contact_name,
             (c.archived_at IS NOT NULL) AS contact_archived,
             vp.status,
             vp.gl_status,
             vp.journal_entry_id,
             je.status AS journal_entry_status,
             COALESCE((
                 SELECT SUM(jl.amount_cents)
                 FROM journal_lines jl
                 WHERE jl.journal_entry_id = je.id
                   AND je.status = 'posted'
                   AND jl.account_id = $2
             ), 0)::bigint AS clearing_amount_cents,
             EXISTS (
                 SELECT 1
                 FROM clearing_settlements cs
                 WHERE cs.payment_kind = 'vendor'
                   AND cs.vendor_payment_id = vp.id
             ) AS already_settled
         FROM vendor_payments vp
         JOIN contacts c ON c.id = vp.contact_id
         LEFT JOIN journal_entries je ON je.id = vp.journal_entry_id
         WHERE vp.id = ANY($1)
         ORDER BY vp.id ASC",
    )
    .bind(vendor_payment_ids)
    .bind(clearing_account_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_status: &str = r.get("status");
        let status = VendorPaymentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status: {raw_status}"))?;
        let gl_status = match r.get::<Option<&str>, _>("gl_status") {
            Some(s) => Some(GlStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid gl_status: {s}"))?),
            None => None,
        };
        let journal_entry_status = match r.get::<Option<&str>, _>("journal_entry_status") {
            Some(s) => Some(EntryStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid entry status: {s}"))?),
            None => None,
        };
        out.push(LockedVendorPaymentForSettle {
            id: r.get("id"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            contact_archived: r.get("contact_archived"),
            status,
            gl_status,
            journal_entry_id: r.get("journal_entry_id"),
            journal_entry_status,
            clearing_amount_cents: Cents(r.get("clearing_amount_cents")),
            already_settled: r.get("already_settled"),
        });
    }
    Ok(out)
}

/// Returns `true` if any of `ids` exists in the company's `vendor_payments`
/// table (used to report `wrong_payment_direction` when vendor payments are
/// passed against an inflow).
pub async fn any_vendor_payment_exists(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<bool> {
    if ids.is_empty() {
        return Ok(false);
    }
    let found: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM vendor_payments WHERE id = ANY($1))")
        .bind(ids)
        .fetch_one(&mut **tx)
        .await?;
    Ok(found)
}

/// Lists pending unlinked imported bank transactions eligible for nightly
/// autopilot clearing settlement, excluding any IDs in `exclude_ids`.
pub async fn list_pending_rows_for_autopilot(tx: &mut Tx, exclude_ids: &[Uuid]) -> anyhow::Result<Vec<BankRowContext>> {
    let rows = sqlx::query(
        "SELECT id, posted_on, amount_cents, contact_id
         FROM imported_transactions
         WHERE status = 'pending'
           AND journal_entry_id IS NULL
           AND NOT (id = ANY($1))
         ORDER BY posted_on ASC, id ASC",
    )
    .bind(exclude_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| BankRowContext {
            id: r.get("id"),
            posted_on: r.get("posted_on"),
            amount_cents: Cents(r.get("amount_cents")),
            contact_id: r.get("contact_id"),
        })
        .collect())
}

/// Summarizes awaiting clearing payments (both customer and vendor) for
/// `clearing_comes_back_to_zero`.
pub async fn awaiting_invariant_summary(
    tx: &mut Tx,
    clearing_account_id: Uuid,
) -> anyhow::Result<AwaitingInvariantSummary> {
    let customer_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS n,
             MIN(sub.received_at) AS oldest_at
         FROM (
             SELECT p.id, p.received_at
             FROM payments p
             JOIN journal_entries je ON je.id = p.journal_entry_id AND je.status = 'posted'
             JOIN journal_lines jl ON jl.journal_entry_id = je.id AND jl.account_id = $1
             WHERE p.status IN ('confirmed', 'partially_refunded')
               AND p.gl_status = 'posted'
               AND p.journal_entry_id IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1
                   FROM clearing_settlements cs
                   WHERE cs.payment_kind = 'customer'
                     AND cs.payment_id = p.id
               )
             GROUP BY p.id, p.received_at
             HAVING COALESCE(SUM(jl.amount_cents), 0) - COALESCE((
                     SELECT SUM(rl.amount_cents)
                     FROM payment_refunds r
                     JOIN journal_lines rl ON rl.journal_entry_id = r.journal_entry_id AND rl.account_id = $1
                     WHERE r.payment_id = p.id
                       AND r.status = 'posted'
                 ), 0) > 0
         ) sub",
    )
    .bind(clearing_account_id)
    .fetch_one(&mut **tx)
    .await?;

    let vendor_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS n,
             MIN(sub.paid_at) AS oldest_at
         FROM (
             SELECT vp.id, vp.paid_at
             FROM vendor_payments vp
             JOIN journal_entries je ON je.id = vp.journal_entry_id AND je.status = 'posted'
             JOIN journal_lines jl ON jl.journal_entry_id = je.id AND jl.account_id = $1
             WHERE vp.status = 'confirmed'
               AND vp.gl_status = 'posted'
               AND vp.journal_entry_id IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1
                   FROM clearing_settlements cs
                   WHERE cs.payment_kind = 'vendor'
                     AND cs.vendor_payment_id = vp.id
               )
             GROUP BY vp.id, vp.paid_at
             HAVING COALESCE(SUM(jl.amount_cents), 0) > 0
         ) sub",
    )
    .bind(clearing_account_id)
    .fetch_one(&mut **tx)
    .await?;

    let customer_oldest: Option<DateTime<Utc>> = customer_row.get("oldest_at");
    let vendor_oldest: Option<DateTime<Utc>> = vendor_row.get("oldest_at");
    let oldest_at = match (customer_oldest, vendor_oldest) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    Ok(AwaitingInvariantSummary {
        customer_count: customer_row.get("n"),
        vendor_count: vendor_row.get("n"),
        oldest_at,
    })
}

/// Idempotently upserts one clearing settlement during Rails import.
/// Runs inside a savepoint so a unique-constraint conflict never aborts the
/// surrounding import transaction.
pub async fn upsert_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportClearingSettlement,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id
        && let Some(row) = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SETTLEMENT_COLS} FROM clearing_settlements WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&mut *sp)
        .await
        .map_err(|e| WriteError::Db(e.into()))?
    {
        let cur = settlement_from_row(&row).map_err(WriteError::Db)?;
        if cur.imported_transaction_id == imp.imported_transaction_id
            && cur.payment_kind == imp.payment_kind
            && cur.payment_id == imp.payment_id
            && cur.vendor_payment_id == imp.vendor_payment_id
            && cur.amount_cents == imp.amount_cents
        {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((id, UpsertOutcome::Unchanged));
        }

        sqlx::query(
            "UPDATE clearing_settlements
             SET imported_transaction_id = $2,
                 payment_kind = $3,
                 payment_id = $4,
                 vendor_payment_id = $5,
                 amount_cents = $6,
                 updated_at = $7
             WHERE id = $1",
        )
        .bind(id)
        .bind(imp.imported_transaction_id)
        .bind(imp.payment_kind.as_str())
        .bind(imp.payment_id)
        .bind(imp.vendor_payment_id)
        .bind(imp.amount_cents.0)
        .bind(imp.updated_at)
        .execute(&mut *sp)
        .await
        .map_err(map_write_err)?;

        sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
        return Ok((id, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO clearing_settlements (
             id, company_id, imported_transaction_id, payment_kind, payment_id, vendor_payment_id,
             amount_cents, created_by_kind, created_by_id, mutation_decision_id, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, NULL, NULL, NULL, $8, $9
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.imported_transaction_id)
    .bind(imp.payment_kind.as_str())
    .bind(imp.payment_id)
    .bind(imp.vendor_payment_id)
    .bind(imp.amount_cents.0)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_write_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}

/// Releases every settlement recorded against `imported_transaction_id` and
/// returns the released rows. Called when the bank row stops carrying the
/// clearing entry (unlinked, or its entry reversed), so the payments are
/// awaiting settlement again instead of staying settled against a row that no
/// longer moves clearing.
pub async fn release_for_transaction(
    tx: &mut Tx,
    imported_transaction_id: Uuid,
) -> anyhow::Result<Vec<ClearingSettlement>> {
    let sql = format!(
        "DELETE FROM clearing_settlements \
         WHERE imported_transaction_id = $1 \
         RETURNING {SETTLEMENT_COLS}"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(imported_transaction_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(settlement_from_row).collect()
}
