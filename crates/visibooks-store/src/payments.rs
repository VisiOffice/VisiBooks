//! Customer payments and append-only payment applications storage. Every query
//! runs inside a company-scoped [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, CashFlowCategory, NormalBalance};
use visibooks_domain::payment::{
    ApplicationStatus, GlStatus, PaymentMethod, PaymentStatus, ReceiptMode, RefundStatus, UnappliedApplicationRecord,
};

use crate::accounts::Account;
use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored customer payment row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payment {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub received_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub refunded_cents: Cents,
    pub currency: String,
    pub method: PaymentMethod,
    pub status: PaymentStatus,
    pub receipt_mode: ReceiptMode,
    pub payment_reference: Option<String>,
    pub notes: Option<String>,
    pub gross_amount_cents: Option<Cents>,
    pub fee_cents: Cents,
    pub fee_account_id: Option<Uuid>,
    pub fee_description: Option<String>,
    pub processor: Option<String>,
    pub processor_id: Option<String>,
    pub journal_entry_id: Option<Uuid>,
    pub reversal_entry_id: Option<Uuid>,
    pub gl_status: Option<GlStatus>,
    pub gl_error: Option<String>,
    pub originated_from: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored payment paired with its contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentWithContact {
    pub payment: Payment,
    pub contact_name: String,
}

/// Stored append-only payment application row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentApplication {
    pub id: Uuid,
    pub payment_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub status: ApplicationStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub voided_at: Option<DateTime<Utc>>,
    pub voided_on: Option<NaiveDate>,
    pub voided_by_kind: Option<ActorKind>,
    pub voided_by_id: Option<Uuid>,
    pub void_reason: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Payment application joined with its invoice's display number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentApplicationWithInvoice {
    pub application: PaymentApplication,
    pub invoice_number: Option<String>,
}

/// Active payment application row projected for cash-basis reporting (#39).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashBasisApplicationRow {
    pub application_id: Uuid,
    pub payment_id: Uuid,
    pub invoice_id: Uuid,
    pub contact_id: Uuid,
    pub applied_on: NaiveDate,
    pub amount_cents: Cents,
    pub invoice_total_cents: Cents,
    pub invoice_subtotal_cents: Cents,
    pub invoice_discount_cents: Cents,
    pub invoice_tax_cents: Cents,
    pub invoice_journal_entry_id: Option<Uuid>,
    pub payment_journal_entry_id: Option<Uuid>,
    pub payment_receipt_mode: ReceiptMode,
}

/// Aggregated summary of non-void payments whose clearing GL posting failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailedGlSummary {
    pub count: i64,
    pub total_cents: Cents,
    pub oldest_at: Option<DateTime<Utc>>,
    pub reasons: Vec<String>,
}

const PAYMENT_COLS: &str = "id, contact_id, received_at, amount_cents, refunded_cents, currency, method, status, \
    receipt_mode, payment_reference, notes, gross_amount_cents, fee_cents, fee_account_id, \
    fee_description, processor, processor_id, journal_entry_id, reversal_entry_id, gl_status, \
    gl_error, originated_from, external_source, external_id, external_created_at, \
    external_updated_at, created_at, updated_at";

const PAYMENT_COLS_ALIASED: &str = "p.id, p.contact_id, p.received_at, p.amount_cents, p.refunded_cents, p.currency, \
    p.method, p.status, p.receipt_mode, p.payment_reference, p.notes, p.gross_amount_cents, \
    p.fee_cents, p.fee_account_id, p.fee_description, p.processor, p.processor_id, \
    p.journal_entry_id, p.reversal_entry_id, p.gl_status, p.gl_error, p.originated_from, \
    p.external_source, p.external_id, p.external_created_at, p.external_updated_at, \
    p.created_at, p.updated_at";

const APP_COLS: &str = "id, payment_id, invoice_id, amount_cents, applied_on, status, \
    created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, voided_by_id, void_reason, \
    mutation_decision_id, evidence, created_at, updated_at";

const APP_COLS_ALIASED: &str = "pa.id, pa.payment_id, pa.invoice_id, pa.amount_cents, pa.applied_on, \
    pa.status, pa.created_by_kind, pa.created_by_id, pa.voided_at, pa.voided_on, pa.voided_by_kind, \
    pa.voided_by_id, pa.void_reason, pa.mutation_decision_id, pa.evidence, \
    pa.created_at, pa.updated_at";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn payment_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Payment> {
    let raw_method: &str = r.get("method");
    let method = PaymentMethod::parse(raw_method)
        .ok_or_else(|| anyhow::anyhow!("invalid payment method in db: {raw_method}"))?;
    let raw_status: &str = r.get("status");
    let status = PaymentStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid payment status in db: {raw_status}"))?;
    let raw_mode: &str = r.get("receipt_mode");
    let receipt_mode = ReceiptMode::parse(raw_mode)
        .ok_or_else(|| anyhow::anyhow!("invalid payment receipt_mode in db: {raw_mode}"))?;
    let gl_status = match r.get::<Option<&str>, _>("gl_status") {
        Some(s) => Some(GlStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid gl_status in db: {s}"))?),
        None => None,
    };

    Ok(Payment {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        received_at: r.get("received_at"),
        amount_cents: Cents(r.get("amount_cents")),
        refunded_cents: Cents(r.get("refunded_cents")),
        currency: r.get("currency"),
        method,
        status,
        receipt_mode,
        payment_reference: r.get("payment_reference"),
        notes: r.get("notes"),
        gross_amount_cents: r.get::<Option<i64>, _>("gross_amount_cents").map(Cents),
        fee_cents: Cents(r.get("fee_cents")),
        fee_account_id: r.get("fee_account_id"),
        fee_description: r.get("fee_description"),
        processor: r.get("processor"),
        processor_id: r.get("processor_id"),
        journal_entry_id: r.get("journal_entry_id"),
        reversal_entry_id: r.get("reversal_entry_id"),
        gl_status,
        gl_error: r.get("gl_error"),
        originated_from: r.get("originated_from"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn application_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<PaymentApplication> {
    let raw_status: &str = r.get("status");
    let status = ApplicationStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid payment_application status in db: {raw_status}"))?;
    Ok(PaymentApplication {
        id: r.get("id"),
        payment_id: r.get("payment_id"),
        invoice_id: r.get("invoice_id"),
        amount_cents: Cents(r.get("amount_cents")),
        applied_on: r.get("applied_on"),
        status,
        created_by_kind: parse_actor_kind(r.get("created_by_kind"))?,
        created_by_id: r.get("created_by_id"),
        voided_at: r.get("voided_at"),
        voided_on: r.get("voided_on"),
        voided_by_kind: parse_actor_kind(r.get("voided_by_kind"))?,
        voided_by_id: r.get("voided_by_id"),
        void_reason: r.get("void_reason"),
        mutation_decision_id: r.get("mutation_decision_id"),
        evidence: r.get("evidence"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateExternalId,
    DuplicateProcessorId,
    DuplicateActiveApplication,
    ImmutableApplication,
    ImmutableRefund,
    /// Active payment plus credit-note applications would exceed the
    /// invoice total (`invoice_applications_exceed_total` trigger).
    ExceedsInvoiceTotal,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and external_source"),
            WriteError::DuplicateProcessorId => f.write_str("duplicate processor_id for company and processor"),
            WriteError::DuplicateActiveApplication => {
                f.write_str("payment already has an active application to this invoice")
            }
            WriteError::ImmutableApplication => f.write_str("payment application cannot be deleted or modified"),
            WriteError::ImmutableRefund => f.write_str("payment refund cannot be deleted or modified"),
            WriteError::ExceedsInvoiceTotal => {
                f.write_str("active payment and credit applications would exceed the invoice total")
            }
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some(
                    "payments_company_external_source_id_unique" | "payments_company_external_id_no_source_unique",
                ) => {
                    return WriteError::DuplicateExternalId;
                }
                Some("payments_company_processor_id_unique") => {
                    return WriteError::DuplicateProcessorId;
                }
                Some("payment_applications_active_payment_invoice") => {
                    return WriteError::DuplicateActiveApplication;
                }
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some(
                    "payment_applications_never_deleted"
                        | "payment_applications_immutable_fields"
                        | "payment_applications_immutable_when_voided"
                        | "payment_applications_invalid_transition"
                )
            )
        {
            return WriteError::ImmutableApplication;
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some(
                    "payment_refunds_never_deleted"
                        | "payment_refunds_immutable_fields"
                        | "payment_refunds_immutable_when_voided"
                        | "payment_refunds_invalid_transition"
                )
            )
        {
            return WriteError::ImmutableRefund;
        }
        if db_err.code().as_deref() == Some("23514") && db_err.constraint() == Some("invoice_applications_exceed_total")
        {
            return WriteError::ExceedsInvoiceTotal;
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct PaymentFilter {
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub status: Option<PaymentStatus>,
    pub receipt_mode: Option<ReceiptMode>,
    pub limit: i64,
}

pub struct NewPayment<'a> {
    pub contact_id: Uuid,
    pub received_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: PaymentMethod,
    pub status: PaymentStatus,
    pub receipt_mode: ReceiptMode,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub gross_amount_cents: Option<Cents>,
    pub fee_cents: Cents,
    pub fee_account_id: Option<Uuid>,
    pub fee_description: Option<&'a str>,
    pub processor: Option<&'a str>,
    pub processor_id: Option<&'a str>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdatePayment<'a> {
    pub contact_id: Uuid,
    pub received_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: PaymentMethod,
    pub status: PaymentStatus,
    pub receipt_mode: ReceiptMode,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub gross_amount_cents: Option<Cents>,
    pub fee_cents: Cents,
    pub fee_account_id: Option<Uuid>,
    pub fee_description: Option<&'a str>,
    pub processor: Option<&'a str>,
    pub processor_id: Option<&'a str>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct NewPaymentApplication<'a> {
    pub payment_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
}

pub async fn list(tx: &mut Tx, filter: PaymentFilter) -> anyhow::Result<Vec<PaymentWithContact>> {
    let from_ts: Option<DateTime<Utc>> = filter
        .from
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));
    let to_exclusive_ts: Option<DateTime<Utc>> = filter
        .to
        .and_then(|d| d.succ_opt())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));
    let limit = filter.limit.clamp(1, 500);

    let sql = format!(
        "SELECT {PAYMENT_COLS_ALIASED}, c.name AS contact_name \
         FROM payments p \
         JOIN contacts c ON c.id = p.contact_id \
         WHERE ($1::uuid IS NULL OR p.contact_id = $1) \
           AND ($2::timestamptz IS NULL OR p.received_at >= $2) \
           AND ($3::timestamptz IS NULL OR p.received_at < $3) \
           AND ($4::text IS NULL OR p.status = $4) \
           AND ($5::text IS NULL OR p.receipt_mode = $5) \
         ORDER BY p.received_at DESC, p.created_at DESC, p.id DESC \
         LIMIT $6"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.contact_id)
        .bind(from_ts)
        .bind(to_exclusive_ts)
        .bind(filter.status.map(PaymentStatus::as_str))
        .bind(filter.receipt_mode.map(ReceiptMode::as_str))
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(PaymentWithContact {
                payment: payment_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentWithContact>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS_ALIASED}, c.name AS contact_name \
         FROM payments p \
         JOIN contacts c ON c.id = p.contact_id \
         WHERE p.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(PaymentWithContact {
                payment: payment_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Payment>> {
    let sql = format!("SELECT {PAYMENT_COLS} FROM payments WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(payment_from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewPayment<'_>,
    now: DateTime<Utc>,
) -> Result<Payment, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO payments ( \
             id, company_id, contact_id, received_at, amount_cents, currency, method, \
             status, receipt_mode, payment_reference, notes, gross_amount_cents, \
             fee_cents, fee_account_id, fee_description, processor, processor_id, \
             originated_from, external_source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, $17, \
             $18, $19, $20, $21, $21 \
         ) RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.received_at)
        .bind(new.amount_cents.0)
        .bind(new.currency)
        .bind(new.method.as_str())
        .bind(new.status.as_str())
        .bind(new.receipt_mode.as_str())
        .bind(new.payment_reference)
        .bind(new.notes)
        .bind(new.gross_amount_cents.map(|c| c.0))
        .bind(new.fee_cents.0)
        .bind(new.fee_account_id)
        .bind(new.fee_description)
        .bind(new.processor)
        .bind(new.processor_id)
        .bind(new.originated_from)
        .bind(new.external_source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    payment_from_row(&row).map_err(WriteError::Db)
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdatePayment<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET contact_id = $2, \
             received_at = $3, \
             amount_cents = $4, \
             currency = $5, \
             method = $6, \
             status = $7, \
             receipt_mode = $8, \
             payment_reference = $9, \
             notes = $10, \
             gross_amount_cents = $11, \
             fee_cents = $12, \
             fee_account_id = $13, \
             fee_description = $14, \
             processor = $15, \
             processor_id = $16, \
             originated_from = $17, \
             external_source = $18, \
             external_id = $19, \
             updated_at = $20 \
         WHERE id = $1 AND status <> 'void' \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.received_at)
        .bind(upd.amount_cents.0)
        .bind(upd.currency)
        .bind(upd.method.as_str())
        .bind(upd.status.as_str())
        .bind(upd.receipt_mode.as_str())
        .bind(upd.payment_reference)
        .bind(upd.notes)
        .bind(upd.gross_amount_cents.map(|c| c.0))
        .bind(upd.fee_cents.0)
        .bind(upd.fee_account_id)
        .bind(upd.fee_description)
        .bind(upd.processor)
        .bind(upd.processor_id)
        .bind(upd.originated_from)
        .bind(upd.external_source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

pub async fn record_gl_posted(
    tx: &mut Tx,
    id: Uuid,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET journal_entry_id = $2, \
             gl_status = 'posted', \
             gl_error = NULL, \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

pub async fn record_gl_failure(
    tx: &mut Tx,
    id: Uuid,
    gl_error: &str,
    now: DateTime<Utc>,
) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET gl_status = 'failed', \
             gl_error = $2, \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(gl_error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

pub async fn clear_gl_failure(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET gl_status = NULL, \
             gl_error = NULL, \
             updated_at = $2 \
         WHERE id = $1 AND gl_status = 'failed' \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

pub async fn mark_void(
    tx: &mut Tx,
    id: Uuid,
    reversal_entry_id: Option<Uuid>,
    gl_status: Option<GlStatus>,
    now: DateTime<Utc>,
) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET status = 'void', \
             reversal_entry_id = COALESCE($2, reversal_entry_id), \
             gl_status = $3, \
             gl_error = NULL, \
             updated_at = $4 \
         WHERE id = $1 AND status IN ('pending', 'confirmed') \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reversal_entry_id)
        .bind(gl_status.map(GlStatus::as_str))
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

// ── Payment applications ──────────────────────────────────────────────────────

pub async fn get_application_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentApplication>> {
    let sql = format!("SELECT {APP_COLS} FROM payment_applications WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(application_from_row).transpose()
}

pub async fn list_applications_for_payment(
    tx: &mut Tx,
    payment_id: Uuid,
) -> anyhow::Result<Vec<PaymentApplicationWithInvoice>> {
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, i.invoice_number \
         FROM payment_applications pa \
         JOIN invoices i ON i.id = pa.invoice_id \
         WHERE pa.payment_id = $1 \
         ORDER BY pa.created_at ASC, pa.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(PaymentApplicationWithInvoice {
                application: application_from_row(r)?,
                invoice_number: r.get("invoice_number"),
            })
        })
        .collect()
}

pub async fn list_active_applications_for_payment(
    tx: &mut Tx,
    payment_id: Uuid,
) -> anyhow::Result<Vec<PaymentApplication>> {
    let sql = format!(
        "SELECT {APP_COLS} \
         FROM payment_applications \
         WHERE payment_id = $1 AND status = 'active' \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(application_from_row).collect()
}

pub async fn list_active_applications_for_payments(
    tx: &mut Tx,
    payment_ids: &[Uuid],
) -> anyhow::Result<Vec<PaymentApplicationWithInvoice>> {
    if payment_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, i.invoice_number \
         FROM payment_applications pa \
         JOIN invoices i ON i.id = pa.invoice_id \
         WHERE pa.payment_id = ANY($1) AND pa.status = 'active' \
         ORDER BY pa.created_at ASC, pa.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(PaymentApplicationWithInvoice {
                application: application_from_row(r)?,
                invoice_number: r.get("invoice_number"),
            })
        })
        .collect()
}

pub async fn create_application(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewPaymentApplication<'_>,
    now: DateTime<Utc>,
) -> Result<PaymentApplication, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO payment_applications ( \
             id, company_id, payment_id, invoice_id, amount_cents, applied_on, \
             status, created_by_kind, created_by_id, mutation_decision_id, \
             evidence, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             'active', $7, $8, $9, \
             $10, $11, $11 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.payment_id)
        .bind(new.invoice_id)
        .bind(new.amount_cents.0)
        .bind(new.applied_on)
        .bind(new.created_by_kind.map(ActorKind::as_str))
        .bind(new.created_by_id)
        .bind(new.mutation_decision_id)
        .bind(new.evidence)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    application_from_row(&row).map_err(WriteError::Db)
}

pub async fn void_application(
    tx: &mut Tx,
    id: Uuid,
    voided_by_kind: Option<ActorKind>,
    voided_by_id: Option<Uuid>,
    void_reason: &str,
    voided_on: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Option<PaymentApplication>, WriteError> {
    let sql = format!(
        "UPDATE payment_applications \
         SET status = 'voided', \
             voided_at = $2, \
             voided_on = $6, \
             voided_by_kind = $3, \
             voided_by_id = $4, \
             void_reason = $5, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'active' \
         RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .bind(voided_by_kind.map(ActorKind::as_str))
        .bind(voided_by_id)
        .bind(void_reason)
        .bind(voided_on)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(application_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn active_applied_sum_for_payment(tx: &mut Tx, payment_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint \
         FROM payment_applications \
         WHERE payment_id = $1 AND status = 'active'",
    )
    .bind(payment_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

pub async fn active_applied_sum_for_invoice(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint \
         FROM payment_applications \
         WHERE invoice_id = $1 AND status = 'active'",
    )
    .bind(invoice_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

/// Returns all payment applications active as of `as_of`:
/// `applied_on <= as_of AND (voided_on IS NULL OR voided_on > as_of)`,
/// ordered deterministically by `(applied_on, id)`.
pub async fn list_active_applications_through(
    tx: &mut Tx,
    as_of: NaiveDate,
) -> anyhow::Result<Vec<CashBasisApplicationRow>> {
    let rows = sqlx::query(
        "SELECT
             pa.id AS application_id,
             pa.payment_id,
             pa.invoice_id,
             p.contact_id,
             pa.applied_on,
             pa.amount_cents,
             i.total_cents AS invoice_total_cents,
             i.subtotal_cents AS invoice_subtotal_cents,
             i.discount_cents AS invoice_discount_cents,
             i.tax_cents AS invoice_tax_cents,
             i.journal_entry_id AS invoice_journal_entry_id,
             p.journal_entry_id AS payment_journal_entry_id,
             p.receipt_mode AS payment_receipt_mode
         FROM payment_applications pa
         JOIN payments p ON p.id = pa.payment_id
         JOIN invoices i ON i.id = pa.invoice_id
         WHERE pa.applied_on <= $1
           AND (pa.voided_on IS NULL OR pa.voided_on > $1)
         ORDER BY pa.applied_on ASC, pa.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_mode: &str = r.get("payment_receipt_mode");
            let payment_receipt_mode = ReceiptMode::parse(raw_mode)
                .ok_or_else(|| anyhow::anyhow!("invalid payment receipt_mode in db: {raw_mode}"))?;
            Ok(CashBasisApplicationRow {
                application_id: r.get("application_id"),
                payment_id: r.get("payment_id"),
                invoice_id: r.get("invoice_id"),
                contact_id: r.get("contact_id"),
                applied_on: r.get("applied_on"),
                amount_cents: Cents(r.get("amount_cents")),
                invoice_total_cents: Cents(r.get("invoice_total_cents")),
                invoice_subtotal_cents: Cents(r.get("invoice_subtotal_cents")),
                invoice_discount_cents: Cents(r.get("invoice_discount_cents")),
                invoice_tax_cents: Cents(r.get("invoice_tax_cents")),
                invoice_journal_entry_id: r.get("invoice_journal_entry_id"),
                payment_journal_entry_id: r.get("payment_journal_entry_id"),
                payment_receipt_mode,
            })
        })
        .collect()
}

/// Summarizes non-void customer payments whose clearing GL posting failed,
/// powering `applied_payments_reached_the_ledger`.
pub async fn failed_gl_summary(tx: &mut Tx) -> anyhow::Result<FailedGlSummary> {
    let row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS n,
             COALESCE(SUM(amount_cents), 0)::bigint AS total_cents,
             MIN(created_at) AS oldest_at,
             COALESCE(ARRAY_AGG(DISTINCT gl_error) FILTER (WHERE gl_error IS NOT NULL), ARRAY[]::text[]) AS reasons
         FROM payments
         WHERE gl_status = 'failed'
           AND status <> 'void'",
    )
    .fetch_one(&mut **tx)
    .await?;

    let mut reasons: Vec<String> = row.get("reasons");
    reasons.sort();
    Ok(FailedGlSummary {
        count: row.get("n"),
        total_cents: Cents(row.get("total_cents")),
        oldest_at: row.get("oldest_at"),
        reasons,
    })
}

// ── Account lookup helpers for clearing & A/R resolution ──────────────────────

fn account_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Account> {
    let raw_type: &str = r.get("account_type");
    let account_type =
        AccountType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid account_type in db: {raw_type}"))?;
    let sub_type = match r.get::<Option<&str>, _>("sub_type") {
        Some(s) => Some(AccountSubType::parse(s).ok_or_else(|| anyhow::anyhow!("invalid sub_type in db: {s}"))?),
        None => None,
    };
    let raw_nb: &str = r.get("normal_balance");
    let normal_balance =
        NormalBalance::parse(raw_nb).ok_or_else(|| anyhow::anyhow!("invalid normal_balance in db: {raw_nb}"))?;
    let cash_flow_category = match r.get::<Option<&str>, _>("cash_flow_category") {
        Some(s) => {
            Some(CashFlowCategory::parse(s).ok_or_else(|| anyhow::anyhow!("invalid cash_flow_category in db: {s}"))?)
        }
        None => None,
    };
    Ok(Account {
        id: r.get("id"),
        number: r.get("number"),
        name: r.get("name"),
        account_type,
        sub_type,
        normal_balance,
        active: r.get("active"),
        cash_flow_category,
        is_1099_reportable: r.get("is_1099_reportable"),
        parent_id: r.get("parent_id"),
        counterparty_company_id: r.get("counterparty_company_id"),
        faces_owner: r.get("faces_owner"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Finds the first active asset account whose name begins with `"Undeposited"`
/// (case-insensitive), matching Rails `Books::Clearing.account_for`.
pub async fn find_undeposited_asset_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    let row = sqlx::query(
        "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                cash_flow_category, is_1099_reportable, parent_id,
                counterparty_company_id, faces_owner, created_at, updated_at
         FROM accounts
         WHERE account_type = 'asset'
           AND active = true
           AND name ILIKE 'undeposited%'
         ORDER BY number ASC, id ASC
         LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(account_from_row).transpose()
}

/// Finds the first active asset account with `sub_type = 'accounts_receivable'`.
pub async fn find_default_ar_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    let row = sqlx::query(
        "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                cash_flow_category, is_1099_reportable, parent_id,
                counterparty_company_id, faces_owner, created_at, updated_at
         FROM accounts
         WHERE account_type = 'asset'
           AND sub_type = 'accounts_receivable'
           AND active = true
         ORDER BY number ASC, id ASC
         LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(account_from_row).transpose()
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportPayment<'a> {
    pub contact_id: Uuid,
    pub received_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: PaymentMethod,
    pub status: PaymentStatus,
    pub receipt_mode: ReceiptMode,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub gross_amount_cents: Option<Cents>,
    pub fee_cents: Cents,
    pub fee_account_id: Option<Uuid>,
    pub fee_description: Option<&'a str>,
    pub processor: Option<&'a str>,
    pub processor_id: Option<&'a str>,
    pub journal_entry_id: Option<Uuid>,
    pub gl_status: Option<GlStatus>,
    pub gl_error: Option<&'a str>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn payment_matches_import(cur: &Payment, imp: &ImportPayment<'_>) -> bool {
    cur.contact_id == imp.contact_id
        && cur.received_at == imp.received_at
        && cur.amount_cents == imp.amount_cents
        && cur.currency == imp.currency
        && cur.method == imp.method
        && cur.status == imp.status
        && cur.receipt_mode == imp.receipt_mode
        && cur.payment_reference.as_deref() == imp.payment_reference
        && cur.notes.as_deref() == imp.notes
        && cur.gross_amount_cents == imp.gross_amount_cents
        && cur.fee_cents == imp.fee_cents
        && cur.fee_account_id == imp.fee_account_id
        && cur.fee_description.as_deref() == imp.fee_description
        && cur.processor.as_deref() == imp.processor
        && cur.processor_id.as_deref() == imp.processor_id
        && cur.journal_entry_id == imp.journal_entry_id
        && cur.gl_status == imp.gl_status
        && cur.gl_error.as_deref() == imp.gl_error
        && cur.originated_from.as_deref() == imp.originated_from
        && cur.external_source.as_deref() == imp.external_source
        && cur.external_id.as_deref() == imp.external_id
        && cur.external_created_at == imp.external_created_at
        && cur.external_updated_at == imp.external_updated_at
}

async fn import_upsert_payment_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportPayment<'_>,
) -> Result<(Payment, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {PAYMENT_COLS} FROM payments WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = payment_from_row(&row).map_err(WriteError::Db)?;
            if payment_matches_import(&cur, imp) {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE payments \
                 SET contact_id = $2, received_at = $3, amount_cents = $4, currency = $5, \
                     method = $6, status = $7, receipt_mode = $8, payment_reference = $9, \
                     notes = $10, gross_amount_cents = $11, fee_cents = $12, \
                     fee_account_id = $13, fee_description = $14, processor = $15, \
                     processor_id = $16, journal_entry_id = $17, gl_status = $18, \
                     gl_error = $19, originated_from = $20, external_source = $21, \
                     external_id = $22, external_created_at = $23, external_updated_at = $24, \
                     updated_at = $25 \
                 WHERE id = $1 \
                 RETURNING {PAYMENT_COLS}"
            );
            let updated_row = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.contact_id)
                .bind(imp.received_at)
                .bind(imp.amount_cents.0)
                .bind(imp.currency)
                .bind(imp.method.as_str())
                .bind(imp.status.as_str())
                .bind(imp.receipt_mode.as_str())
                .bind(imp.payment_reference)
                .bind(imp.notes)
                .bind(imp.gross_amount_cents.map(|c| c.0))
                .bind(imp.fee_cents.0)
                .bind(imp.fee_account_id)
                .bind(imp.fee_description)
                .bind(imp.processor)
                .bind(imp.processor_id)
                .bind(imp.journal_entry_id)
                .bind(imp.gl_status.map(GlStatus::as_str))
                .bind(imp.gl_error)
                .bind(imp.originated_from)
                .bind(imp.external_source)
                .bind(imp.external_id)
                .bind(imp.external_created_at)
                .bind(imp.external_updated_at)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            return Ok((
                payment_from_row(&updated_row).map_err(WriteError::Db)?,
                UpsertOutcome::Updated,
            ));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO payments ( \
             id, company_id, contact_id, received_at, amount_cents, currency, method, \
             status, receipt_mode, payment_reference, notes, gross_amount_cents, \
             fee_cents, fee_account_id, fee_description, processor, processor_id, \
             journal_entry_id, gl_status, gl_error, originated_from, external_source, \
             external_id, external_created_at, external_updated_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, $17, \
             $18, $19, $20, $21, $22, \
             $23, $24, $25, $26, $27 \
         ) RETURNING {PAYMENT_COLS}"
    );
    let inserted = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.received_at)
        .bind(imp.amount_cents.0)
        .bind(imp.currency)
        .bind(imp.method.as_str())
        .bind(imp.status.as_str())
        .bind(imp.receipt_mode.as_str())
        .bind(imp.payment_reference)
        .bind(imp.notes)
        .bind(imp.gross_amount_cents.map(|c| c.0))
        .bind(imp.fee_cents.0)
        .bind(imp.fee_account_id)
        .bind(imp.fee_description)
        .bind(imp.processor)
        .bind(imp.processor_id)
        .bind(imp.journal_entry_id)
        .bind(imp.gl_status.map(GlStatus::as_str))
        .bind(imp.gl_error)
        .bind(imp.originated_from)
        .bind(imp.external_source)
        .bind(imp.external_id)
        .bind(imp.external_created_at)
        .bind(imp.external_updated_at)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((
        payment_from_row(&inserted).map_err(WriteError::Db)?,
        UpsertOutcome::Inserted,
    ))
}

pub async fn import_upsert_payment_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportPayment<'_>,
) -> Result<(Payment, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_payment_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_payment_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

pub struct ImportPaymentApplication<'a> {
    pub payment_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub status: ApplicationStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub voided_at: Option<DateTime<Utc>>,
    pub voided_on: Option<NaiveDate>,
    pub voided_by_kind: Option<ActorKind>,
    pub voided_by_id: Option<Uuid>,
    pub void_reason: Option<&'a str>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn app_matches_import(cur: &PaymentApplication, imp: &ImportPaymentApplication<'_>) -> bool {
    cur.payment_id == imp.payment_id
        && cur.invoice_id == imp.invoice_id
        && cur.amount_cents == imp.amount_cents
        && cur.applied_on == imp.applied_on
        && cur.status == imp.status
        && cur.created_by_kind == imp.created_by_kind
        && cur.created_by_id == imp.created_by_id
        && cur.voided_at == imp.voided_at
        && cur.voided_on == imp.voided_on
        && cur.voided_by_kind == imp.voided_by_kind
        && cur.voided_by_id == imp.voided_by_id
        && cur.void_reason.as_deref() == imp.void_reason
        && cur.mutation_decision_id == imp.mutation_decision_id
        && cur.evidence == *imp.evidence
}

async fn import_upsert_application_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportPaymentApplication<'_>,
) -> Result<(PaymentApplication, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {APP_COLS} FROM payment_applications WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = application_from_row(&row).map_err(WriteError::Db)?;
            if app_matches_import(&cur, imp) {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            if cur.status == ApplicationStatus::Active && imp.status == ApplicationStatus::Voided {
                let upd = format!(
                    "UPDATE payment_applications \
                     SET status = 'voided', \
                         voided_at = $2, \
                         voided_on = $3, \
                         voided_by_kind = $4, \
                         voided_by_id = $5, \
                         void_reason = $6, \
                         updated_at = $7 \
                     WHERE id = $1 \
                     RETURNING {APP_COLS}"
                );
                let updated_row = sqlx::query(sqlx::AssertSqlSafe(upd))
                    .bind(id)
                    .bind(imp.voided_at)
                    .bind(imp.voided_on)
                    .bind(imp.voided_by_kind.map(ActorKind::as_str))
                    .bind(imp.voided_by_id)
                    .bind(imp.void_reason)
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                return Ok((
                    application_from_row(&updated_row).map_err(WriteError::Db)?,
                    UpsertOutcome::Updated,
                ));
            }
            return Err(WriteError::ImmutableApplication);
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO payment_applications ( \
             id, company_id, payment_id, invoice_id, amount_cents, applied_on, \
             status, created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, \
             voided_by_id, void_reason, mutation_decision_id, evidence, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, \
             $17, $18 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.payment_id)
        .bind(imp.invoice_id)
        .bind(imp.amount_cents.0)
        .bind(imp.applied_on)
        .bind(imp.status.as_str())
        .bind(imp.created_by_kind.map(ActorKind::as_str))
        .bind(imp.created_by_id)
        .bind(imp.voided_at)
        .bind(imp.voided_on)
        .bind(imp.voided_by_kind.map(ActorKind::as_str))
        .bind(imp.voided_by_id)
        .bind(imp.void_reason)
        .bind(imp.mutation_decision_id)
        .bind(imp.evidence)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((
        application_from_row(&row).map_err(WriteError::Db)?,
        UpsertOutcome::Inserted,
    ))
}

pub async fn import_upsert_application_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportPaymentApplication<'_>,
) -> Result<(PaymentApplication, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_payment_app_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_application_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_payment_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_payment_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_payment_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

// ── Payment refunds (issue #75) ───────────────────────────────────────────────

/// Stored append-only customer payment refund row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRefund {
    pub id: Uuid,
    pub payment_id: Uuid,
    pub amount_cents: Cents,
    pub refund_date: NaiveDate,
    pub reason: Option<String>,
    pub concession: bool,
    pub cash_account_id: Uuid,
    pub journal_entry_id: Uuid,
    pub credit_note_id: Option<Uuid>,
    pub unapplied_applications: Vec<UnappliedApplicationRecord>,
    pub status: RefundStatus,
    pub reversal_entry_id: Option<Uuid>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub voided_at: Option<DateTime<Utc>>,
    pub voided_by_kind: Option<ActorKind>,
    pub voided_by_id: Option<Uuid>,
    pub void_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewPaymentRefund<'a> {
    pub payment_id: Uuid,
    pub amount_cents: Cents,
    pub refund_date: NaiveDate,
    pub reason: Option<&'a str>,
    pub concession: bool,
    pub cash_account_id: Uuid,
    pub journal_entry_id: Uuid,
    pub credit_note_id: Option<Uuid>,
    pub unapplied_applications: &'a [UnappliedApplicationRecord],
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
}

const REFUND_COLS: &str = "id, payment_id, amount_cents, refund_date, reason, concession, \
    cash_account_id, journal_entry_id, credit_note_id, unapplied_applications, status, \
    reversal_entry_id, created_by_kind, created_by_id, voided_at, voided_by_kind, \
    voided_by_id, void_reason, created_at, updated_at";

fn refund_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<PaymentRefund> {
    let raw_status: &str = r.get("status");
    let status = RefundStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid payment_refund status in db: {raw_status}"))?;
    let raw_unapplied: Value = r.get("unapplied_applications");
    let unapplied_applications: Vec<UnappliedApplicationRecord> = serde_json::from_value(raw_unapplied)
        .map_err(|e| anyhow::anyhow!("invalid payment_refunds.unapplied_applications json: {e}"))?;
    Ok(PaymentRefund {
        id: r.get("id"),
        payment_id: r.get("payment_id"),
        amount_cents: Cents(r.get("amount_cents")),
        refund_date: r.get("refund_date"),
        reason: r.get("reason"),
        concession: r.get("concession"),
        cash_account_id: r.get("cash_account_id"),
        journal_entry_id: r.get("journal_entry_id"),
        credit_note_id: r.get("credit_note_id"),
        unapplied_applications,
        status,
        reversal_entry_id: r.get("reversal_entry_id"),
        created_by_kind: parse_actor_kind(r.get("created_by_kind"))?,
        created_by_id: r.get("created_by_id"),
        voided_at: r.get("voided_at"),
        voided_by_kind: parse_actor_kind(r.get("voided_by_kind"))?,
        voided_by_id: r.get("voided_by_id"),
        void_reason: r.get("void_reason"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub async fn update_refund_totals(
    tx: &mut Tx,
    payment_id: Uuid,
    refunded_cents: Cents,
    status: PaymentStatus,
    now: DateTime<Utc>,
) -> Result<Option<Payment>, WriteError> {
    let sql = format!(
        "UPDATE payments \
         SET refunded_cents = $2, \
             status = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status <> 'void' \
         RETURNING {PAYMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .bind(refunded_cents.0)
        .bind(status.as_str())
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(payment_from_row).transpose().map_err(WriteError::Db)
}

pub async fn create_refund(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewPaymentRefund<'_>,
    now: DateTime<Utc>,
) -> Result<PaymentRefund, WriteError> {
    let id = new_id();
    let unapplied_json = serde_json::to_value(new.unapplied_applications).map_err(|e| WriteError::Db(e.into()))?;
    let sql = format!(
        "INSERT INTO payment_refunds ( \
             id, company_id, payment_id, amount_cents, refund_date, reason, concession, \
             cash_account_id, journal_entry_id, credit_note_id, unapplied_applications, \
             status, created_by_kind, created_by_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, \
             'posted', $12, $13, $14, $14 \
         ) RETURNING {REFUND_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.payment_id)
        .bind(new.amount_cents.0)
        .bind(new.refund_date)
        .bind(new.reason)
        .bind(new.concession)
        .bind(new.cash_account_id)
        .bind(new.journal_entry_id)
        .bind(new.credit_note_id)
        .bind(unapplied_json)
        .bind(new.created_by_kind.map(ActorKind::as_str))
        .bind(new.created_by_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    refund_from_row(&row).map_err(WriteError::Db)
}

pub async fn get_refund_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentRefund>> {
    let sql = format!("SELECT {REFUND_COLS} FROM payment_refunds WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(refund_from_row).transpose()
}

pub async fn get_refund_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentRefund>> {
    let sql = format!("SELECT {REFUND_COLS} FROM payment_refunds WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(refund_from_row).transpose()
}

pub async fn list_refunds_for_payment(tx: &mut Tx, payment_id: Uuid) -> anyhow::Result<Vec<PaymentRefund>> {
    let sql = format!(
        "SELECT {REFUND_COLS} \
         FROM payment_refunds \
         WHERE payment_id = $1 \
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(refund_from_row).collect()
}

pub async fn mark_refund_void(
    tx: &mut Tx,
    id: Uuid,
    reversal_entry_id: Uuid,
    voided_by_kind: Option<ActorKind>,
    voided_by_id: Option<Uuid>,
    void_reason: &str,
    now: DateTime<Utc>,
) -> Result<Option<PaymentRefund>, WriteError> {
    let sql = format!(
        "UPDATE payment_refunds \
         SET status = 'voided', \
             reversal_entry_id = $2, \
             voided_at = $3, \
             voided_by_kind = $4, \
             voided_by_id = $5, \
             void_reason = $6, \
             updated_at = $3 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {REFUND_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reversal_entry_id)
        .bind(now)
        .bind(voided_by_kind.map(ActorKind::as_str))
        .bind(voided_by_id)
        .bind(void_reason)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(refund_from_row).transpose().map_err(WriteError::Db)
}

pub async fn has_active_refunds(tx: &mut Tx, payment_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM payment_refunds \
             WHERE payment_id = $1 AND status = 'posted' \
         )",
    )
    .bind(payment_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Finds the default active bank or cash asset account for refunding a
/// `bank_deposit` payment when no explicit `cash_account_id` or linked bank
/// transaction is available. Prefers `sub_type = 'bank'`, then `sub_type = 'cash'`
/// excluding `clearing_account_id` and accounts named `"Undeposited%"`.
pub async fn find_default_bank_cash_account(
    tx: &mut Tx,
    clearing_account_id: Option<Uuid>,
) -> anyhow::Result<Option<Account>> {
    let row = sqlx::query(
        "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                cash_flow_category, is_1099_reportable, parent_id,
                counterparty_company_id, faces_owner, created_at, updated_at
         FROM accounts
         WHERE account_type = 'asset'
           AND active = true
           AND sub_type IN ('bank', 'cash')
           AND ($1::uuid IS NULL OR id <> $1)
           AND name NOT ILIKE 'undeposited%'
         ORDER BY CASE WHEN sub_type = 'bank' THEN 0 ELSE 1 END ASC, number ASC, id ASC
         LIMIT 1",
    )
    .bind(clearing_account_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(account_from_row).transpose()
}

/// Finds a payment in the current company by `(processor, processor_id)`
/// (e.g. `("stripe_connect", "cs_...")`). Used for checkout webhook
/// idempotency and async ACH settlement/failure updates.
pub async fn find_by_processor_id(tx: &mut Tx, processor: &str, processor_id: &str) -> anyhow::Result<Option<Payment>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS} \
         FROM payments \
         WHERE processor = $1 AND processor_id = $2 \
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(processor)
        .bind(processor_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(payment_from_row).transpose()
}

/// Finds the first active expense account whose name contains
/// `"processing fee"` (case-insensitive), matching Rails' fallback when
/// `company_settings.processing_fee_account_id` is unset.
pub async fn find_processing_fee_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    let row = sqlx::query(
        "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                cash_flow_category, is_1099_reportable, parent_id,
                counterparty_company_id, faces_owner, created_at, updated_at
         FROM accounts
         WHERE account_type = 'expense'
           AND active = true
           AND name ILIKE '%processing fee%'
         ORDER BY number ASC, id ASC
         LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(account_from_row).transpose()
}

// ── Public v1 API pagination, external lookup & enrichment helpers (#84) ──────

/// Stored payment paired with its contact's display name and external id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentWithContactExt {
    pub payment: Payment,
    pub contact_name: String,
    pub contact_external_id: Option<String>,
}

/// Active payment application joined with payment metadata (for invoice detail views).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePaymentApplicationSummary {
    pub id: Uuid,
    pub payment_id: Uuid,
    pub payment_external_id: Option<String>,
    pub amount_cents: Cents,
    pub payment_received_at: DateTime<Utc>,
}

/// Active payment application joined with invoice number and external id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentApplicationWithInvoiceExt {
    pub application: PaymentApplication,
    pub invoice_number: Option<String>,
    pub invoice_external_id: Option<String>,
}

/// Filter parameters for cursor-paged v1 payment lists.
#[derive(Debug, Default)]
pub struct PaymentPageFilter<'a> {
    pub contact_id: Option<Uuid>,
    pub status: Option<PaymentStatus>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub query: Option<&'a str>,
}

/// Lists one cursor page of payments ordered strictly by `id ASC`. Fetches up
/// to `limit + 1` rows so the caller can determine `has_more`.
pub async fn list_page_by_id(
    tx: &mut Tx,
    filter: PaymentPageFilter<'_>,
    after: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<PaymentWithContactExt>> {
    let from_ts: Option<DateTime<Utc>> = filter
        .from
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));
    let to_exclusive_ts: Option<DateTime<Utc>> = filter
        .to
        .and_then(|d| d.succ_opt())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));
    let query_pattern = filter
        .query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(visibooks_domain::search::like_substring_pattern);
    let fetch_limit = limit.clamp(1, 100) + 1;

    let sql = format!(
        "SELECT {PAYMENT_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM payments p \
         JOIN contacts c ON c.id = p.contact_id \
         WHERE ($1::uuid IS NULL OR p.contact_id = $1) \
           AND ($2::text IS NULL OR p.status = $2) \
           AND ($3::timestamptz IS NULL OR p.received_at >= $3) \
           AND ($4::timestamptz IS NULL OR p.received_at < $4) \
           AND ($5::text IS NULL OR COALESCE(p.payment_reference, '') ILIKE $5 ESCAPE '\\' OR c.name ILIKE $5 ESCAPE '\\') \
           AND ($6::uuid IS NULL OR p.id > $6) \
         ORDER BY p.id ASC \
         LIMIT $7"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.contact_id)
        .bind(filter.status.map(PaymentStatus::as_str))
        .bind(from_ts)
        .bind(to_exclusive_ts)
        .bind(query_pattern)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(PaymentWithContactExt {
                payment: payment_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .collect()
}

pub async fn get_by_id_with_contact_ext(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentWithContactExt>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM payments p \
         JOIN contacts c ON c.id = p.contact_id \
         WHERE p.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(PaymentWithContactExt {
                payment: payment_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .transpose()
}

pub async fn get_by_external_id_with_contact_ext(
    tx: &mut Tx,
    external_id: &str,
) -> anyhow::Result<Option<PaymentWithContactExt>> {
    let sql = format!(
        "SELECT {PAYMENT_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM payments p \
         JOIN contacts c ON c.id = p.contact_id \
         WHERE p.external_id = $1 \
         ORDER BY p.id ASC \
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(PaymentWithContactExt {
                payment: payment_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .transpose()
}

pub async fn list_active_applications_for_invoice(
    tx: &mut Tx,
    invoice_id: Uuid,
) -> anyhow::Result<Vec<InvoicePaymentApplicationSummary>> {
    let rows = sqlx::query(
        "SELECT pa.id, pa.payment_id, p.external_id AS payment_external_id, \
                pa.amount_cents, p.received_at AS payment_received_at \
         FROM payment_applications pa \
         JOIN payments p ON p.id = pa.payment_id \
         WHERE pa.invoice_id = $1 AND pa.status = 'active' \
         ORDER BY pa.created_at ASC, pa.id ASC",
    )
    .bind(invoice_id)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| InvoicePaymentApplicationSummary {
            id: r.get("id"),
            payment_id: r.get("payment_id"),
            payment_external_id: r.get("payment_external_id"),
            amount_cents: Cents(r.get("amount_cents")),
            payment_received_at: r.get("payment_received_at"),
        })
        .collect())
}

pub async fn list_active_applications_with_invoice_external_for_payment(
    tx: &mut Tx,
    payment_id: Uuid,
) -> anyhow::Result<Vec<PaymentApplicationWithInvoiceExt>> {
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, i.invoice_number, i.external_id AS invoice_external_id \
         FROM payment_applications pa \
         JOIN invoices i ON i.id = pa.invoice_id \
         WHERE pa.payment_id = $1 AND pa.status = 'active' \
         ORDER BY pa.created_at ASC, pa.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(PaymentApplicationWithInvoiceExt {
                application: application_from_row(r)?,
                invoice_number: r.get("invoice_number"),
                invoice_external_id: r.get("invoice_external_id"),
            })
        })
        .collect()
}

pub async fn pending_stripe_payment_cents_for_contacts(
    tx: &mut Tx,
    contact_ids: &[Uuid],
) -> anyhow::Result<std::collections::HashMap<Uuid, Cents>> {
    if contact_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT contact_id, COALESCE(SUM(amount_cents), 0)::bigint AS pending_cents \
         FROM payments \
         WHERE contact_id = ANY($1) \
           AND status = 'pending' \
           AND processor = 'stripe_connect' \
         GROUP BY contact_id",
    )
    .bind(contact_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        out.insert(r.get("contact_id"), Cents(r.get("pending_cents")));
    }
    Ok(out)
}
