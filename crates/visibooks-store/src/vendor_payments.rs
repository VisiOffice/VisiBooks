//! Vendor payments and append-only bill applications storage. Every query runs
//! inside a company-scoped [`Tx`] protected by forced row-level security.

use std::collections::HashSet;
use std::fmt;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, CashFlowCategory, NormalBalance};
use visibooks_domain::payment::{ApplicationStatus, GlStatus};
use visibooks_domain::vendor_payment::{VendorPaymentMethod, VendorPaymentStatus};

use crate::accounts::Account;
use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::payments::FailedGlSummary;
use crate::{Tx, new_id};

/// Stored vendor payment row. `unapplied_cents` is derived from active
/// `bill_applications`, never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPayment {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub paid_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: String,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<String>,
    pub notes: Option<String>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub reversal_entry_id: Option<Uuid>,
    pub gl_status: Option<GlStatus>,
    pub gl_error: Option<String>,
    pub originated_from: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored vendor payment paired with its vendor contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPaymentWithContact {
    pub payment: VendorPayment,
    pub contact_name: String,
}

/// Stored append-only bill application row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillApplication {
    pub id: Uuid,
    pub vendor_payment_id: Uuid,
    pub bill_id: Uuid,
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

/// Bill application joined with its bill's display numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillApplicationWithBill {
    pub application: BillApplication,
    pub bill_number: Option<String>,
    pub vendor_invoice_number: Option<String>,
}

const VP_COLS: &str = "id, contact_id, paid_at, amount_cents, currency, method, status, \
    payment_reference, notes, duplicate_of_vendor_payment_id, journal_entry_id, \
    reversal_entry_id, gl_status, gl_error, originated_from, external_source, \
    external_id, created_at, updated_at";

const VP_COLS_ALIASED: &str = "vp.id, vp.contact_id, vp.paid_at, vp.amount_cents, vp.currency, \
    vp.method, vp.status, vp.payment_reference, vp.notes, vp.duplicate_of_vendor_payment_id, \
    vp.journal_entry_id, vp.reversal_entry_id, vp.gl_status, vp.gl_error, vp.originated_from, \
    vp.external_source, vp.external_id, vp.created_at, vp.updated_at";

const APP_COLS: &str = "id, vendor_payment_id, bill_id, amount_cents, applied_on, status, \
    created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, voided_by_id, void_reason, \
    mutation_decision_id, evidence, created_at, updated_at";

const APP_COLS_ALIASED: &str = "ba.id, ba.vendor_payment_id, ba.bill_id, ba.amount_cents, \
    ba.applied_on, ba.status, ba.created_by_kind, ba.created_by_id, ba.voided_at, ba.voided_on, \
    ba.voided_by_kind, ba.voided_by_id, ba.void_reason, ba.mutation_decision_id, \
    ba.evidence, ba.created_at, ba.updated_at";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn vendor_payment_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<VendorPayment> {
    let raw_method: &str = r.get("method");
    let method = VendorPaymentMethod::parse(raw_method)
        .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment method in db: {raw_method}"))?;
    let raw_status: &str = r.get("status");
    let status = VendorPaymentStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid vendor_payment status in db: {raw_status}"))?;
    let gl_status = match r.get::<Option<&str>, _>("gl_status") {
        Some(s) => Some(GlStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid gl_status in db: {s}"))?),
        None => None,
    };

    Ok(VendorPayment {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        paid_at: r.get("paid_at"),
        amount_cents: Cents(r.get("amount_cents")),
        currency: r.get("currency"),
        method,
        status,
        payment_reference: r.get("payment_reference"),
        notes: r.get("notes"),
        duplicate_of_vendor_payment_id: r.get("duplicate_of_vendor_payment_id"),
        journal_entry_id: r.get("journal_entry_id"),
        reversal_entry_id: r.get("reversal_entry_id"),
        gl_status,
        gl_error: r.get("gl_error"),
        originated_from: r.get("originated_from"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn application_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<BillApplication> {
    let raw_status: &str = r.get("status");
    let status = ApplicationStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid bill_application status in db: {raw_status}"))?;
    Ok(BillApplication {
        id: r.get("id"),
        vendor_payment_id: r.get("vendor_payment_id"),
        bill_id: r.get("bill_id"),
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
    DuplicateActiveApplication,
    ImmutableApplication,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and external_source"),
            WriteError::DuplicateActiveApplication => {
                f.write_str("vendor payment already has an active application to this bill")
            }
            WriteError::ImmutableApplication => f.write_str("bill application cannot be deleted or modified"),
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
                    "vendor_payments_company_external_source_id_unique"
                    | "vendor_payments_company_external_id_no_source_unique",
                ) => {
                    return WriteError::DuplicateExternalId;
                }
                Some("bill_applications_active_payment_bill") => {
                    return WriteError::DuplicateActiveApplication;
                }
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some(
                    "bill_applications_never_deleted"
                        | "bill_applications_immutable_fields"
                        | "bill_applications_immutable_when_voided"
                        | "bill_applications_invalid_transition"
                )
            )
        {
            return WriteError::ImmutableApplication;
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct VendorPaymentFilter {
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub status: Option<VendorPaymentStatus>,
    pub limit: i64,
}

pub struct NewVendorPayment<'a> {
    pub contact_id: Uuid,
    pub paid_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateVendorPayment<'a> {
    pub contact_id: Uuid,
    pub paid_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct NewBillApplication<'a> {
    pub vendor_payment_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
}

pub async fn list(tx: &mut Tx, filter: VendorPaymentFilter) -> anyhow::Result<Vec<VendorPaymentWithContact>> {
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
        "SELECT {VP_COLS_ALIASED}, c.name AS contact_name \
         FROM vendor_payments vp \
         JOIN contacts c ON c.id = vp.contact_id \
         WHERE ($1::uuid IS NULL OR vp.contact_id = $1) \
           AND ($2::timestamptz IS NULL OR vp.paid_at >= $2) \
           AND ($3::timestamptz IS NULL OR vp.paid_at < $3) \
           AND ($4::text IS NULL OR vp.status = $4) \
         ORDER BY vp.paid_at DESC, vp.created_at DESC, vp.id DESC \
         LIMIT $5"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.contact_id)
        .bind(from_ts)
        .bind(to_exclusive_ts)
        .bind(filter.status.map(VendorPaymentStatus::as_str))
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(VendorPaymentWithContact {
                payment: vendor_payment_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorPaymentWithContact>> {
    let sql = format!(
        "SELECT {VP_COLS_ALIASED}, c.name AS contact_name \
         FROM vendor_payments vp \
         JOIN contacts c ON c.id = vp.contact_id \
         WHERE vp.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(VendorPaymentWithContact {
                payment: vendor_payment_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorPayment>> {
    let sql = format!("SELECT {VP_COLS} FROM vendor_payments WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(vendor_payment_from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewVendorPayment<'_>,
    now: DateTime<Utc>,
) -> Result<VendorPayment, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO vendor_payments ( \
             id, company_id, contact_id, paid_at, amount_cents, currency, method, \
             status, payment_reference, notes, duplicate_of_vendor_payment_id, \
             originated_from, external_source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, \
             $12, $13, $14, $15, $15 \
         ) RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.paid_at)
        .bind(new.amount_cents.0)
        .bind(new.currency)
        .bind(new.method.as_str())
        .bind(new.status.as_str())
        .bind(new.payment_reference)
        .bind(new.notes)
        .bind(new.duplicate_of_vendor_payment_id)
        .bind(new.originated_from)
        .bind(new.external_source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    vendor_payment_from_row(&row).map_err(WriteError::Db)
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateVendorPayment<'_>,
    now: DateTime<Utc>,
) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET contact_id = $2, \
             paid_at = $3, \
             amount_cents = $4, \
             currency = $5, \
             method = $6, \
             status = $7, \
             payment_reference = $8, \
             notes = $9, \
             duplicate_of_vendor_payment_id = $10, \
             originated_from = $11, \
             external_source = $12, \
             external_id = $13, \
             updated_at = $14 \
         WHERE id = $1 AND status <> 'void' \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.paid_at)
        .bind(upd.amount_cents.0)
        .bind(upd.currency)
        .bind(upd.method.as_str())
        .bind(upd.status.as_str())
        .bind(upd.payment_reference)
        .bind(upd.notes)
        .bind(upd.duplicate_of_vendor_payment_id)
        .bind(upd.originated_from)
        .bind(upd.external_source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn mark_confirmed(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET status = 'confirmed', \
             updated_at = $2 \
         WHERE id = $1 AND status = 'pending' \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn record_gl_posted(
    tx: &mut Tx,
    id: Uuid,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET journal_entry_id = $2, \
             gl_status = 'posted', \
             gl_error = NULL, \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn record_gl_failure(
    tx: &mut Tx,
    id: Uuid,
    gl_error: &str,
    now: DateTime<Utc>,
) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET gl_status = 'failed', \
             gl_error = $2, \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(gl_error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn clear_gl_failure(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET gl_status = NULL, \
             gl_error = NULL, \
             updated_at = $2 \
         WHERE id = $1 AND gl_status = 'failed' \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn mark_void(
    tx: &mut Tx,
    id: Uuid,
    reversal_entry_id: Option<Uuid>,
    gl_status: Option<GlStatus>,
    now: DateTime<Utc>,
) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET status = 'void', \
             reversal_entry_id = COALESCE($2, reversal_entry_id), \
             gl_status = $3, \
             gl_error = NULL, \
             updated_at = $4 \
         WHERE id = $1 AND status IN ('pending', 'confirmed') \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reversal_entry_id)
        .bind(gl_status.map(GlStatus::as_str))
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

// ── Bill applications ─────────────────────────────────────────────────────────

pub async fn get_application_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BillApplication>> {
    let sql = format!("SELECT {APP_COLS} FROM bill_applications WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(application_from_row).transpose()
}

pub async fn list_applications_for_payment(
    tx: &mut Tx,
    vendor_payment_id: Uuid,
) -> anyhow::Result<Vec<BillApplicationWithBill>> {
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, b.bill_number, b.vendor_invoice_number \
         FROM bill_applications ba \
         JOIN bills b ON b.id = ba.bill_id \
         WHERE ba.vendor_payment_id = $1 \
         ORDER BY ba.created_at ASC, ba.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(vendor_payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(BillApplicationWithBill {
                application: application_from_row(r)?,
                bill_number: r.get("bill_number"),
                vendor_invoice_number: r.get("vendor_invoice_number"),
            })
        })
        .collect()
}

pub async fn list_active_applications_for_payment(
    tx: &mut Tx,
    vendor_payment_id: Uuid,
) -> anyhow::Result<Vec<BillApplication>> {
    let sql = format!(
        "SELECT {APP_COLS} \
         FROM bill_applications \
         WHERE vendor_payment_id = $1 AND status = 'active' \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(vendor_payment_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(application_from_row).collect()
}

pub async fn list_active_applications_for_payments(
    tx: &mut Tx,
    vendor_payment_ids: &[Uuid],
) -> anyhow::Result<Vec<BillApplicationWithBill>> {
    if vendor_payment_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, b.bill_number, b.vendor_invoice_number \
         FROM bill_applications ba \
         JOIN bills b ON b.id = ba.bill_id \
         WHERE ba.vendor_payment_id = ANY($1) AND ba.status = 'active' \
         ORDER BY ba.created_at ASC, ba.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(vendor_payment_ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(BillApplicationWithBill {
                application: application_from_row(r)?,
                bill_number: r.get("bill_number"),
                vendor_invoice_number: r.get("vendor_invoice_number"),
            })
        })
        .collect()
}

pub async fn create_application(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewBillApplication<'_>,
    now: DateTime<Utc>,
) -> Result<BillApplication, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO bill_applications ( \
             id, company_id, vendor_payment_id, bill_id, amount_cents, applied_on, \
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
        .bind(new.vendor_payment_id)
        .bind(new.bill_id)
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
) -> Result<Option<BillApplication>, WriteError> {
    let sql = format!(
        "UPDATE bill_applications \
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

pub async fn active_applied_sum_for_payment(tx: &mut Tx, vendor_payment_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint \
         FROM bill_applications \
         WHERE vendor_payment_id = $1 AND status = 'active'",
    )
    .bind(vendor_payment_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

pub async fn active_applied_sum_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint \
         FROM bill_applications \
         WHERE bill_id = $1 AND status = 'active'",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

/// True when `bill_id` has at least one active application whose vendor payment
/// is still `pending` (the bill stays awaiting confirmation / `payment_queued`).
pub async fn bill_has_pending_payment(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<bool> {
    let has_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 \
             FROM bill_applications ba \
             JOIN vendor_payments vp ON vp.id = ba.vendor_payment_id \
             WHERE ba.bill_id = $1 \
               AND ba.status = 'active' \
               AND vp.status = 'pending' \
         )",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(has_pending)
}

/// Batch version of [`bill_has_pending_payment`] returning the subset of
/// `bill_ids` that have at least one active application from a `pending`
/// vendor payment.
pub async fn bill_ids_with_pending_payment(tx: &mut Tx, bill_ids: &[Uuid]) -> anyhow::Result<HashSet<Uuid>> {
    if bill_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT ba.bill_id \
         FROM bill_applications ba \
         JOIN vendor_payments vp ON vp.id = ba.vendor_payment_id \
         WHERE ba.bill_id = ANY($1) \
           AND ba.status = 'active' \
           AND vp.status = 'pending'",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Summarizes non-void vendor payments whose clearing GL posting failed,
/// powering the vendor payments bucket in `applied_payments_reached_the_ledger`.
pub async fn failed_gl_summary(tx: &mut Tx) -> anyhow::Result<FailedGlSummary> {
    let row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS n,
             COALESCE(SUM(amount_cents), 0)::bigint AS total_cents,
             MIN(created_at) AS oldest_at,
             COALESCE(ARRAY_AGG(DISTINCT gl_error) FILTER (WHERE gl_error IS NOT NULL), ARRAY[]::text[]) AS reasons
         FROM vendor_payments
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

// ── Account lookup helper for A/P resolution ──────────────────────────────────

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

/// Finds the first active liability account with `sub_type = 'accounts_payable'`.
pub async fn find_default_ap_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    let row = sqlx::query(
        "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                cash_flow_category, is_1099_reportable, parent_id,
                counterparty_company_id, faces_owner, created_at, updated_at
         FROM accounts
         WHERE account_type = 'liability'
           AND sub_type = 'accounts_payable'
           AND active = true
         ORDER BY number ASC, id ASC
         LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(account_from_row).transpose()
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportVendorPayment<'a> {
    pub contact_id: Uuid,
    pub paid_at: DateTime<Utc>,
    pub amount_cents: Cents,
    pub currency: &'a str,
    pub method: VendorPaymentMethod,
    pub status: VendorPaymentStatus,
    pub payment_reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub duplicate_of_vendor_payment_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub gl_status: Option<GlStatus>,
    pub gl_error: Option<&'a str>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn vendor_payment_matches_import(cur: &VendorPayment, imp: &ImportVendorPayment<'_>) -> bool {
    cur.contact_id == imp.contact_id
        && cur.paid_at == imp.paid_at
        && cur.amount_cents == imp.amount_cents
        && cur.currency == imp.currency
        && cur.method == imp.method
        && cur.status == imp.status
        && cur.payment_reference.as_deref() == imp.payment_reference
        && cur.notes.as_deref() == imp.notes
        && cur.duplicate_of_vendor_payment_id == imp.duplicate_of_vendor_payment_id
        && cur.journal_entry_id == imp.journal_entry_id
        && cur.gl_status == imp.gl_status
        && cur.gl_error.as_deref() == imp.gl_error
        && cur.originated_from.as_deref() == imp.originated_from
        && cur.external_source.as_deref() == imp.external_source
        && cur.external_id.as_deref() == imp.external_id
}

async fn import_upsert_vendor_payment_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportVendorPayment<'_>,
) -> Result<(VendorPayment, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {VP_COLS} FROM vendor_payments WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = vendor_payment_from_row(&row).map_err(WriteError::Db)?;
            if vendor_payment_matches_import(&cur, imp) {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE vendor_payments \
                 SET contact_id = $2, paid_at = $3, amount_cents = $4, currency = $5, \
                     method = $6, status = $7, payment_reference = $8, notes = $9, \
                     duplicate_of_vendor_payment_id = $10, journal_entry_id = $11, \
                     gl_status = $12, gl_error = $13, originated_from = $14, \
                     external_source = $15, external_id = $16, updated_at = $17 \
                 WHERE id = $1 \
                 RETURNING {VP_COLS}"
            );
            let updated_row = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.contact_id)
                .bind(imp.paid_at)
                .bind(imp.amount_cents.0)
                .bind(imp.currency)
                .bind(imp.method.as_str())
                .bind(imp.status.as_str())
                .bind(imp.payment_reference)
                .bind(imp.notes)
                .bind(imp.duplicate_of_vendor_payment_id)
                .bind(imp.journal_entry_id)
                .bind(imp.gl_status.map(GlStatus::as_str))
                .bind(imp.gl_error)
                .bind(imp.originated_from)
                .bind(imp.external_source)
                .bind(imp.external_id)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            return Ok((
                vendor_payment_from_row(&updated_row).map_err(WriteError::Db)?,
                UpsertOutcome::Updated,
            ));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO vendor_payments ( \
             id, company_id, contact_id, paid_at, amount_cents, currency, method, \
             status, payment_reference, notes, duplicate_of_vendor_payment_id, \
             journal_entry_id, gl_status, gl_error, originated_from, external_source, \
             external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, \
             $12, $13, $14, $15, $16, \
             $17, $18, $19 \
         ) RETURNING {VP_COLS}"
    );
    let inserted = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.paid_at)
        .bind(imp.amount_cents.0)
        .bind(imp.currency)
        .bind(imp.method.as_str())
        .bind(imp.status.as_str())
        .bind(imp.payment_reference)
        .bind(imp.notes)
        .bind(imp.duplicate_of_vendor_payment_id)
        .bind(imp.journal_entry_id)
        .bind(imp.gl_status.map(GlStatus::as_str))
        .bind(imp.gl_error)
        .bind(imp.originated_from)
        .bind(imp.external_source)
        .bind(imp.external_id)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    Ok((
        vendor_payment_from_row(&inserted).map_err(WriteError::Db)?,
        UpsertOutcome::Inserted,
    ))
}

pub async fn import_upsert_vendor_payment_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportVendorPayment<'_>,
) -> Result<(VendorPayment, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_vendor_payment_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_vendor_payment_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_vendor_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_vendor_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_vendor_payment_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

/// Second-pass helper for Rails import: sets `duplicate_of_vendor_payment_id`
/// once all vendor payments in the company have been inserted. Returns `true`
/// if the row changed.
pub async fn import_set_duplicate_of(
    tx: &mut Tx,
    id: Uuid,
    duplicate_of_id: Option<Uuid>,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE vendor_payments \
         SET duplicate_of_vendor_payment_id = $2, \
             updated_at = $3 \
         WHERE id = $1 \
           AND duplicate_of_vendor_payment_id IS DISTINCT FROM $2",
    )
    .bind(id)
    .bind(duplicate_of_id)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub struct ImportBillApplication<'a> {
    pub vendor_payment_id: Uuid,
    pub bill_id: Uuid,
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

fn app_matches_import(cur: &BillApplication, imp: &ImportBillApplication<'_>) -> bool {
    cur.vendor_payment_id == imp.vendor_payment_id
        && cur.bill_id == imp.bill_id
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
    imp: &ImportBillApplication<'_>,
) -> Result<(BillApplication, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let sel = format!("SELECT {APP_COLS} FROM bill_applications WHERE id = $1");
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
                    "UPDATE bill_applications \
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
        "INSERT INTO bill_applications ( \
             id, company_id, vendor_payment_id, bill_id, amount_cents, applied_on, \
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
        .bind(imp.vendor_payment_id)
        .bind(imp.bill_id)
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

pub async fn import_upsert_bill_application_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportBillApplication<'_>,
) -> Result<(BillApplication, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_bill_app_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_application_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_bill_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_bill_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_bill_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

/// Lists recent non-void vendor payments for one contact, ordered newest first
/// (`paid_at DESC, id DESC`), powering `vendor.get` (#98).
pub async fn list_recent_non_void_for_contact(
    tx: &mut Tx,
    contact_id: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<VendorPayment>> {
    let limit = limit.clamp(1, 50);
    let sql = format!(
        "SELECT {VP_COLS} \
         FROM vendor_payments \
         WHERE contact_id = $1 \
           AND status <> 'void' \
         ORDER BY paid_at DESC, id DESC \
         LIMIT $2"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(contact_id)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(vendor_payment_from_row).collect()
}

/// Returns `true` when the current company already has a vendor payment keyed
/// by `(external_source, external_id)`. Used by Payvy recording to refuse
/// adopting an externally-keyed record that lacks a receipt.
pub async fn exists_by_external(tx: &mut Tx, external_source: &str, external_id: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM vendor_payments \
             WHERE external_source = $1 AND external_id = $2 \
         )",
    )
    .bind(external_source)
    .bind(external_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Sets `payment_reference` on a vendor payment when it is currently absent
/// (or blank). Never replaces a different existing non-empty reference.
pub async fn set_payment_reference_if_blank(
    tx: &mut Tx,
    id: Uuid,
    payment_reference: &str,
    now: DateTime<Utc>,
) -> Result<Option<VendorPayment>, WriteError> {
    let sql = format!(
        "UPDATE vendor_payments \
         SET payment_reference = $2, \
             updated_at = $3 \
         WHERE id = $1 \
           AND (payment_reference IS NULL OR btrim(payment_reference) = '') \
         RETURNING {VP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(payment_reference)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(vendor_payment_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

/// Returns `true` if `contact_id` has any pending vendor payment in the
/// current company.
pub async fn has_pending_for_contact(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM vendor_payments
             WHERE contact_id = $1
               AND status = 'pending'
         )",
    )
    .bind(contact_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Returns `true` if `contact_id` has any non-void Payvy-recorded vendor
/// payment that does not yet have a `clearing_settlements` row.
pub async fn has_uncleared_payvy_payments_for_contact(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM vendor_payments vp
             WHERE vp.contact_id = $1
               AND vp.external_source = 'payvy'
               AND vp.status <> 'void'
               AND NOT EXISTS (
                   SELECT 1
                   FROM clearing_settlements cs
                   WHERE cs.payment_kind = 'vendor'
                     AND cs.vendor_payment_id = vp.id
               )
         )",
    )
    .bind(contact_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}
