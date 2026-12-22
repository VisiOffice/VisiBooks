//! Customer credit notes, credit note lines, and append-only credit note
//! applications storage. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::credit_note::CreditNoteStatus;
use visibooks_domain::invoice::{self, Quantity};
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::search::like_substring_pattern;

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored customer credit note row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNote {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub credit_note_number: Option<String>,
    pub status: CreditNoteStatus,
    pub issue_date: NaiveDate,
    pub currency: String,
    pub reason: Option<String>,
    pub notes: Option<String>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_applied_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub journal_entry_id: Option<Uuid>,
    pub refunded_payment_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub originated_from: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored credit note paired with its contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNoteWithContact {
    pub credit_note: CreditNote,
    pub contact_name: String,
}

/// Stored credit note line row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNoteLine {
    pub id: Uuid,
    pub credit_note_id: Uuid,
    pub position: i32,
    pub description: String,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub revenue_account_id: Option<Uuid>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored append-only credit note application row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNoteApplication {
    pub id: Uuid,
    pub credit_note_id: Uuid,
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Credit note application joined with its invoice's display number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNoteApplicationWithInvoice {
    pub application: CreditNoteApplication,
    pub invoice_number: Option<String>,
}

const CN_COLS: &str = "id, contact_id, credit_note_number, status, issue_date, currency, reason, notes, \
    subtotal_cents, tax_cents, total_cents, amount_applied_cents, balance_remaining_cents, \
    journal_entry_id, refunded_payment_id, posted_at, voided_at, last_sent_at, \
    originated_from, external_source, external_id, external_created_at, external_updated_at, \
    created_at, updated_at";

const CN_COLS_ALIASED: &str = "cn.id, cn.contact_id, cn.credit_note_number, cn.status, cn.issue_date, \
    cn.currency, cn.reason, cn.notes, cn.subtotal_cents, cn.tax_cents, cn.total_cents, \
    cn.amount_applied_cents, cn.balance_remaining_cents, cn.journal_entry_id, \
    cn.refunded_payment_id, cn.posted_at, cn.voided_at, cn.last_sent_at, \
    cn.originated_from, cn.external_source, cn.external_id, cn.external_created_at, \
    cn.external_updated_at, cn.created_at, cn.updated_at";

const LINE_COLS: &str = "id, credit_note_id, position, description, quantity::text AS quantity, \
    unit_price_cents, amount_cents, tax_rate_id, tax_rate_millipercent_snapshot, \
    tax_amount_cents, revenue_account_id, external_source, external_id, \
    external_created_at, external_updated_at, created_at, updated_at";

const APP_COLS: &str = "id, credit_note_id, invoice_id, amount_cents, applied_on, status, \
    created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, voided_by_id, void_reason, \
    mutation_decision_id, created_at, updated_at";

const APP_COLS_ALIASED: &str = "cna.id, cna.credit_note_id, cna.invoice_id, cna.amount_cents, \
    cna.applied_on, cna.status, cna.created_by_kind, cna.created_by_id, cna.voided_at, cna.voided_on, \
    cna.voided_by_kind, cna.voided_by_id, cna.void_reason, cna.mutation_decision_id, \
    cna.created_at, cna.updated_at";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn credit_note_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CreditNote> {
    let raw_status: &str = r.get("status");
    let status = CreditNoteStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid credit_note status in db: {raw_status}"))?;
    Ok(CreditNote {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        credit_note_number: r.get("credit_note_number"),
        status,
        issue_date: r.get("issue_date"),
        currency: r.get("currency"),
        reason: r.get("reason"),
        notes: r.get("notes"),
        subtotal_cents: Cents(r.get("subtotal_cents")),
        tax_cents: Cents(r.get("tax_cents")),
        total_cents: Cents(r.get("total_cents")),
        amount_applied_cents: Cents(r.get("amount_applied_cents")),
        balance_remaining_cents: Cents(r.get("balance_remaining_cents")),
        journal_entry_id: r.get("journal_entry_id"),
        refunded_payment_id: r.get("refunded_payment_id"),
        posted_at: r.get("posted_at"),
        voided_at: r.get("voided_at"),
        last_sent_at: r.get("last_sent_at"),
        originated_from: r.get("originated_from"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CreditNoteLine> {
    let raw_qty: String = r.get("quantity");
    let quantity: Quantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid credit_note_line quantity in db ({raw_qty:?}): {e}"))?;
    Ok(CreditNoteLine {
        id: r.get("id"),
        credit_note_id: r.get("credit_note_id"),
        position: r.get("position"),
        description: r.get("description"),
        quantity,
        unit_price_cents: Cents(r.get("unit_price_cents")),
        amount_cents: Cents(r.get("amount_cents")),
        tax_rate_id: r.get("tax_rate_id"),
        tax_rate_millipercent_snapshot: r.get("tax_rate_millipercent_snapshot"),
        tax_amount_cents: Cents(r.get("tax_amount_cents")),
        revenue_account_id: r.get("revenue_account_id"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn application_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CreditNoteApplication> {
    let raw_status: &str = r.get("status");
    let status = ApplicationStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid credit_note_application status in db: {raw_status}"))?;
    Ok(CreditNoteApplication {
        id: r.get("id"),
        credit_note_id: r.get("credit_note_id"),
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
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateCreditNoteNumber,
    DuplicateExternalId,
    DuplicateLineExternalId,
    DuplicateActiveApplication,
    ExceedsCreditNoteTotal,
    ExceedsInvoiceTotal,
    ImmutableCreditNote,
    ImmutableApplication,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateCreditNoteNumber => f.write_str("duplicate credit_note_number for company"),
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and external_source"),
            WriteError::DuplicateLineExternalId => {
                f.write_str("duplicate line external_id for credit note and external_source")
            }
            WriteError::DuplicateActiveApplication => {
                f.write_str("credit note already has an active application to this invoice")
            }
            WriteError::ExceedsCreditNoteTotal => f.write_str("active credit applications exceed credit note total"),
            WriteError::ExceedsInvoiceTotal => {
                f.write_str("active payment and credit applications exceed invoice total")
            }
            WriteError::ImmutableCreditNote => f.write_str("posted or void credit note cannot be modified"),
            WriteError::ImmutableApplication => f.write_str("credit note application cannot be deleted or modified"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some("credit_notes_company_number_unique") => return WriteError::DuplicateCreditNoteNumber,
                Some(
                    "credit_notes_company_external_source_id_unique"
                    | "credit_notes_company_external_id_no_source_unique",
                ) => return WriteError::DuplicateExternalId,
                Some(
                    "credit_note_lines_cn_external_source_id_unique"
                    | "credit_note_lines_cn_external_id_no_source_unique",
                ) => return WriteError::DuplicateLineExternalId,
                Some("credit_note_applications_active_cn_invoice") => return WriteError::DuplicateActiveApplication,
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514") {
            match db_err.constraint() {
                Some(
                    "credit_notes_immutable_when_posted"
                    | "credit_notes_immutable_when_void"
                    | "credit_note_lines_immutable_when_posted",
                ) => return WriteError::ImmutableCreditNote,
                Some(
                    "credit_note_applications_never_deleted"
                    | "credit_note_applications_immutable_fields"
                    | "credit_note_applications_immutable_when_voided"
                    | "credit_note_applications_invalid_transition",
                ) => return WriteError::ImmutableApplication,
                Some("credit_note_applications_exceed_total" | "credit_notes_applied_lte_total") => {
                    return WriteError::ExceedsCreditNoteTotal;
                }
                Some("invoice_applications_exceed_total") => return WriteError::ExceedsInvoiceTotal,
                _ => {}
            }
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct CreditNoteFilter<'a> {
    pub status: Option<CreditNoteStatus>,
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub unapplied_only: bool,
    pub without_ledger_entry: bool,
    pub query: Option<&'a str>,
    pub limit: i64,
}

pub struct NewDraftCreditNote<'a> {
    pub contact_id: Uuid,
    pub credit_note_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub reason: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub refunded_payment_id: Option<Uuid>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateDraftCreditNote<'a> {
    pub contact_id: Uuid,
    pub credit_note_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub reason: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub refunded_payment_id: Option<Uuid>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct NewCreditNoteLine<'a> {
    pub position: i32,
    pub description: &'a str,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_amount_cents: Cents,
    pub revenue_account_id: Option<Uuid>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditNoteLinePostUpdate {
    pub id: Uuid,
    pub amount_cents: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
}

pub struct PostCreditNoteUpdate<'a> {
    pub credit_note_number: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub journal_entry_id: Uuid,
}

pub struct NewCreditNoteApplication {
    pub credit_note_id: Uuid,
    pub invoice_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
}

// ── Queries ───────────────────────────────────────────────────────────────────

pub async fn list(tx: &mut Tx, filter: CreditNoteFilter<'_>) -> anyhow::Result<Vec<CreditNoteWithContact>> {
    let pattern = filter
        .query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like_substring_pattern);
    let limit = filter.limit.clamp(1, 500);

    let sql = format!(
        "SELECT {CN_COLS_ALIASED}, c.name AS contact_name \
         FROM credit_notes cn \
         JOIN contacts c ON c.id = cn.contact_id \
         WHERE ($1::text IS NULL OR cn.status = $1) \
           AND ($2::uuid IS NULL OR cn.contact_id = $2) \
           AND ($3::date IS NULL OR cn.issue_date >= $3) \
           AND ($4::date IS NULL OR cn.issue_date <= $4) \
           AND (NOT $5::boolean OR (cn.status = 'posted' AND cn.balance_remaining_cents > 0)) \
           AND (NOT $6::boolean OR cn.journal_entry_id IS NULL) \
           AND ($7::text IS NULL OR COALESCE(cn.credit_note_number, '') ILIKE $7 ESCAPE '\\' OR c.name ILIKE $7 ESCAPE '\\') \
         ORDER BY cn.issue_date DESC, cn.created_at DESC, cn.id DESC \
         LIMIT $8"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(CreditNoteStatus::as_str))
        .bind(filter.contact_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.unapplied_only)
        .bind(filter.without_ledger_entry)
        .bind(pattern)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(CreditNoteWithContact {
                credit_note: credit_note_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CreditNoteWithContact>> {
    let sql = format!(
        "SELECT {CN_COLS_ALIASED}, c.name AS contact_name \
         FROM credit_notes cn \
         JOIN contacts c ON c.id = cn.contact_id \
         WHERE cn.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(CreditNoteWithContact {
                credit_note: credit_note_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CreditNote>> {
    let sql = format!("SELECT {CN_COLS} FROM credit_notes WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(credit_note_from_row).transpose()
}

pub async fn list_lines(tx: &mut Tx, credit_note_id: Uuid) -> anyhow::Result<Vec<CreditNoteLine>> {
    let sql = format!(
        "SELECT {LINE_COLS} FROM credit_note_lines \
         WHERE credit_note_id = $1 \
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(credit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(line_from_row).collect()
}

// ── Draft CRUD ────────────────────────────────────────────────────────────────

async fn insert_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    credit_note_id: Uuid,
    lines: &[NewCreditNoteLine<'_>],
    now: DateTime<Utc>,
) -> Result<Vec<CreditNoteLine>, WriteError> {
    let mut stored = Vec::with_capacity(lines.len());
    let sql = format!(
        "INSERT INTO credit_note_lines ( \
             id, company_id, credit_note_id, position, description, quantity, \
             unit_price_cents, amount_cents, tax_rate_id, tax_amount_cents, \
             revenue_account_id, external_source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6::numeric(12, 4), \
             $7, $8, $9, $10, \
             $11, $12, $13, $14, $14 \
         ) RETURNING {LINE_COLS}"
    );
    for l in lines {
        let id = new_id();
        let qty = l.quantity.to_string();
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(id)
            .bind(company_id)
            .bind(credit_note_id)
            .bind(l.position)
            .bind(l.description)
            .bind(qty)
            .bind(l.unit_price_cents.0)
            .bind(l.amount_cents.0)
            .bind(l.tax_rate_id)
            .bind(l.tax_amount_cents.0)
            .bind(l.revenue_account_id)
            .bind(l.external_source)
            .bind(l.external_id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        stored.push(line_from_row(&row).map_err(WriteError::Db)?);
    }
    stored.sort_by_key(|l| (l.position, l.id));
    Ok(stored)
}

pub async fn create_draft(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewDraftCreditNote<'_>,
    lines: &[NewCreditNoteLine<'_>],
    now: DateTime<Utc>,
) -> Result<(CreditNote, Vec<CreditNoteLine>), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let id = new_id();
    let sql = format!(
        "INSERT INTO credit_notes ( \
             id, company_id, contact_id, credit_note_number, status, issue_date, currency, \
             reason, notes, subtotal_cents, tax_cents, total_cents, amount_applied_cents, \
             balance_remaining_cents, refunded_payment_id, originated_from, \
             external_source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, 0, \
             $12, $13, $14, \
             $15, $16, $17, $17 \
         ) RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.credit_note_number)
        .bind(new.issue_date)
        .bind(new.currency)
        .bind(new.reason)
        .bind(new.notes)
        .bind(new.subtotal_cents.0)
        .bind(new.tax_cents.0)
        .bind(new.total_cents.0)
        .bind(new.balance_remaining_cents.0)
        .bind(new.refunded_payment_id)
        .bind(new.originated_from)
        .bind(new.external_source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;
    let cn = credit_note_from_row(&row).map_err(WriteError::Db)?;
    let stored_lines = insert_lines_conn(conn, company_id, cn.id, lines, now).await?;
    Ok((cn, stored_lines))
}

pub async fn update_draft(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    upd: UpdateDraftCreditNote<'_>,
    replacement_lines: Option<&[NewCreditNoteLine<'_>]>,
    now: DateTime<Utc>,
) -> Result<Option<(CreditNote, Vec<CreditNoteLine>)>, WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let sql = format!(
        "UPDATE credit_notes \
         SET contact_id = $2, \
             credit_note_number = $3, \
             issue_date = $4, \
             currency = $5, \
             reason = $6, \
             notes = $7, \
             subtotal_cents = $8, \
             tax_cents = $9, \
             total_cents = $10, \
             balance_remaining_cents = $11, \
             refunded_payment_id = $12, \
             originated_from = $13, \
             external_source = $14, \
             external_id = $15, \
             updated_at = $16 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.credit_note_number)
        .bind(upd.issue_date)
        .bind(upd.currency)
        .bind(upd.reason)
        .bind(upd.notes)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_remaining_cents.0)
        .bind(upd.refunded_payment_id)
        .bind(upd.originated_from)
        .bind(upd.external_source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_write_err)?;

    let Some(row) = row else {
        return Ok(None);
    };
    let cn = credit_note_from_row(&row).map_err(WriteError::Db)?;

    let lines = if let Some(new_lines) = replacement_lines {
        sqlx::query("DELETE FROM credit_note_lines WHERE credit_note_id = $1")
            .bind(cn.id)
            .execute(&mut *conn)
            .await
            .map_err(map_write_err)?;
        insert_lines_conn(conn, company_id, cn.id, new_lines, now).await?
    } else {
        let lsql = format!(
            "SELECT {LINE_COLS} FROM credit_note_lines \
             WHERE credit_note_id = $1 \
             ORDER BY position ASC, id ASC"
        );
        let lrows = sqlx::query(sqlx::AssertSqlSafe(lsql))
            .bind(cn.id)
            .fetch_all(&mut *conn)
            .await
            .map_err(map_write_err)?;
        lrows
            .iter()
            .map(line_from_row)
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(WriteError::Db)?
    };

    Ok(Some((cn, lines)))
}

pub async fn delete_draft(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM credit_notes WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

// ── Posting, numbering, balances & voiding ────────────────────────────────────

/// Race-safely ensures the company's shared `invoice_sequences` row exists,
/// locks it `FOR UPDATE`, formats the next zero-padded credit note number
/// (`CN-00001`, ...), and increments `cn_next_number` inside the caller's
/// transaction. Rolling back the transaction (preview or refusal) rolls back
/// the increment, keeping numbering gapless.
pub async fn next_credit_note_number(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> Result<String, WriteError> {
    sqlx::query(
        "INSERT INTO invoice_sequences (company_id, created_at, updated_at)
         VALUES ($1, $2, $2)
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let row = sqlx::query(
        "SELECT cn_prefix, cn_next_number
         FROM invoice_sequences
         WHERE company_id = $1
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let prefix: String = row.get("cn_prefix");
    let current: i32 = row.get("cn_next_number");
    let formatted = invoice::format_invoice_number(&prefix, current).map_err(|e| WriteError::Db(anyhow::anyhow!(e)))?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("credit note sequence overflow")))?;

    sqlx::query(
        "UPDATE invoice_sequences
         SET cn_next_number = $2, updated_at = $3
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(next)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    Ok(formatted)
}

pub async fn update_lines_for_posting(
    tx: &mut Tx,
    updates: &[CreditNoteLinePostUpdate],
    now: DateTime<Utc>,
) -> Result<(), WriteError> {
    for u in updates {
        sqlx::query(
            "UPDATE credit_note_lines
             SET amount_cents = $2,
                 tax_rate_millipercent_snapshot = $3,
                 tax_amount_cents = $4,
                 updated_at = $5
             WHERE id = $1",
        )
        .bind(u.id)
        .bind(u.amount_cents.0)
        .bind(u.tax_rate_millipercent_snapshot)
        .bind(u.tax_amount_cents.0)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    }
    Ok(())
}

pub async fn mark_posted(
    tx: &mut Tx,
    id: Uuid,
    upd: PostCreditNoteUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<Option<CreditNote>, WriteError> {
    let sql = format!(
        "UPDATE credit_notes \
         SET credit_note_number = $2, \
             status = 'posted', \
             subtotal_cents = $3, \
             tax_cents = $4, \
             total_cents = $5, \
             balance_remaining_cents = $6, \
             journal_entry_id = $7, \
             posted_at = $8, \
             updated_at = $8 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.credit_note_number)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_remaining_cents.0)
        .bind(upd.journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(credit_note_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

/// Attaches a newly posted GL entry to an already-posted credit note that has
/// no `journal_entry_id` (backfill path without renumbering).
pub async fn attach_journal_entry(
    tx: &mut Tx,
    id: Uuid,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<CreditNote>, WriteError> {
    let sql = format!(
        "UPDATE credit_notes \
         SET journal_entry_id = $2, \
             updated_at = $3 \
         WHERE id = $1 AND status = 'posted' AND journal_entry_id IS NULL \
         RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(credit_note_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

/// Updates only `amount_applied_cents` and `balance_remaining_cents` on a
/// posted credit note (never touches document totals).
pub async fn update_application_balances(
    tx: &mut Tx,
    id: Uuid,
    amount_applied_cents: Cents,
    balance_remaining_cents: Cents,
    now: DateTime<Utc>,
) -> Result<Option<CreditNote>, WriteError> {
    let sql = format!(
        "UPDATE credit_notes \
         SET amount_applied_cents = $2, \
             balance_remaining_cents = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(amount_applied_cents.0)
        .bind(balance_remaining_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(credit_note_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

pub async fn mark_void(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<CreditNote>, WriteError> {
    let sql = format!(
        "UPDATE credit_notes \
         SET status = 'void', \
             voided_at = $2, \
             balance_remaining_cents = 0, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'posted' AND amount_applied_cents = 0 \
         RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref()
        .map(credit_note_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

// ── Applications ──────────────────────────────────────────────────────────────

pub async fn get_application_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CreditNoteApplication>> {
    let sql = format!("SELECT {APP_COLS} FROM credit_note_applications WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(application_from_row).transpose()
}

pub async fn list_applications_for_credit_note(
    tx: &mut Tx,
    credit_note_id: Uuid,
) -> anyhow::Result<Vec<CreditNoteApplicationWithInvoice>> {
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, i.invoice_number \
         FROM credit_note_applications cna \
         JOIN invoices i ON i.id = cna.invoice_id \
         WHERE cna.credit_note_id = $1 \
         ORDER BY cna.created_at ASC, cna.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(credit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(CreditNoteApplicationWithInvoice {
                application: application_from_row(r)?,
                invoice_number: r.get("invoice_number"),
            })
        })
        .collect()
}

pub async fn list_active_applications_for_credit_note(
    tx: &mut Tx,
    credit_note_id: Uuid,
) -> anyhow::Result<Vec<CreditNoteApplication>> {
    let sql = format!(
        "SELECT {APP_COLS} \
         FROM credit_note_applications \
         WHERE credit_note_id = $1 AND status = 'active' \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(credit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(application_from_row).collect()
}

pub async fn has_active_applications(tx: &mut Tx, credit_note_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM credit_note_applications
             WHERE credit_note_id = $1 AND status = 'active'
         )",
    )
    .bind(credit_note_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn active_applied_sum_for_credit_note(tx: &mut Tx, credit_note_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint
         FROM credit_note_applications
         WHERE credit_note_id = $1 AND status = 'active'",
    )
    .bind(credit_note_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

pub async fn active_applied_sum_for_invoice(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint
         FROM credit_note_applications
         WHERE invoice_id = $1 AND status = 'active'",
    )
    .bind(invoice_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

pub async fn create_application(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCreditNoteApplication,
    now: DateTime<Utc>,
) -> Result<CreditNoteApplication, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO credit_note_applications ( \
             id, company_id, credit_note_id, invoice_id, amount_cents, applied_on, \
             status, created_by_kind, created_by_id, mutation_decision_id, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             'active', $7, $8, $9, \
             $10, $10 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.credit_note_id)
        .bind(new.invoice_id)
        .bind(new.amount_cents.0)
        .bind(new.applied_on)
        .bind(new.created_by_kind.map(ActorKind::as_str))
        .bind(new.created_by_id)
        .bind(new.mutation_decision_id)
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
) -> Result<Option<CreditNoteApplication>, WriteError> {
    let sql = format!(
        "UPDATE credit_note_applications \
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

// ── Rails importer helpers ────────────────────────────────────────────────────

pub struct ImportCreditNote<'a> {
    pub contact_id: Uuid,
    pub credit_note_number: Option<&'a str>,
    pub status: CreditNoteStatus,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub reason: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_applied_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub journal_entry_id: Option<Uuid>,
    pub refunded_payment_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub originated_from: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportCreditNoteLine<'a> {
    pub id: Uuid,
    pub position: i32,
    pub description: &'a str,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub revenue_account_id: Option<Uuid>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportCreditNoteApplication<'a> {
    pub credit_note_id: Uuid,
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

async fn insert_import_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    credit_note_id: Uuid,
    imp_lines: &[ImportCreditNoteLine<'_>],
) -> Result<Vec<CreditNoteLine>, WriteError> {
    let mut stored = Vec::with_capacity(imp_lines.len());
    let sql = format!(
        "INSERT INTO credit_note_lines ( \
             id, company_id, credit_note_id, position, description, quantity, \
             unit_price_cents, amount_cents, tax_rate_id, tax_rate_millipercent_snapshot, \
             tax_amount_cents, revenue_account_id, external_source, external_id, \
             external_created_at, external_updated_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6::numeric(12, 4), \
             $7, $8, $9, $10, \
             $11, $12, $13, $14, \
             $15, $16, $17, $18 \
         ) RETURNING {LINE_COLS}"
    );
    for l in imp_lines {
        let qty = l.quantity.to_string();
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(l.id)
            .bind(company_id)
            .bind(credit_note_id)
            .bind(l.position)
            .bind(l.description)
            .bind(qty)
            .bind(l.unit_price_cents.0)
            .bind(l.amount_cents.0)
            .bind(l.tax_rate_id)
            .bind(l.tax_rate_millipercent_snapshot)
            .bind(l.tax_amount_cents.0)
            .bind(l.revenue_account_id)
            .bind(l.external_source)
            .bind(l.external_id)
            .bind(l.external_created_at)
            .bind(l.external_updated_at)
            .bind(l.created_at)
            .bind(l.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        stored.push(line_from_row(&row).map_err(WriteError::Db)?);
    }
    stored.sort_by_key(|l| (l.position, l.id));
    Ok(stored)
}

async fn import_upsert_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportCreditNote<'_>,
    imp_lines: &[ImportCreditNoteLine<'_>],
) -> Result<(CreditNote, Vec<CreditNoteLine>, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let get_sql = format!("SELECT {CN_COLS} FROM credit_notes WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(get_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let existing = credit_note_from_row(&row).map_err(WriteError::Db)?;
            let lsql = format!(
                "SELECT {LINE_COLS} FROM credit_note_lines \
                 WHERE credit_note_id = $1 ORDER BY position ASC, id ASC"
            );
            let lrows = sqlx::query(sqlx::AssertSqlSafe(lsql))
                .bind(id)
                .fetch_all(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let existing_lines: Vec<CreditNoteLine> = lrows
                .iter()
                .map(line_from_row)
                .collect::<anyhow::Result<Vec<_>>>()
                .map_err(WriteError::Db)?;

            let header_matches = existing.contact_id == imp.contact_id
                && existing.credit_note_number.as_deref() == imp.credit_note_number
                && existing.status == imp.status
                && existing.issue_date == imp.issue_date
                && existing.currency == imp.currency
                && existing.reason.as_deref() == imp.reason
                && existing.notes.as_deref() == imp.notes
                && existing.subtotal_cents == imp.subtotal_cents
                && existing.tax_cents == imp.tax_cents
                && existing.total_cents == imp.total_cents
                && existing.amount_applied_cents == imp.amount_applied_cents
                && existing.balance_remaining_cents == imp.balance_remaining_cents
                && existing.journal_entry_id == imp.journal_entry_id
                && existing.refunded_payment_id == imp.refunded_payment_id
                && existing.posted_at == imp.posted_at
                && existing.voided_at == imp.voided_at
                && existing.originated_from.as_deref() == imp.originated_from
                && existing.external_source.as_deref() == imp.external_source
                && existing.external_id.as_deref() == imp.external_id;

            let lines_match = existing_lines.len() == imp_lines.len()
                && existing_lines.iter().zip(imp_lines.iter()).all(|(a, b)| {
                    a.position == b.position
                        && a.description == b.description
                        && a.quantity == b.quantity
                        && a.unit_price_cents == b.unit_price_cents
                        && a.amount_cents == b.amount_cents
                        && a.tax_rate_id == b.tax_rate_id
                        && a.tax_rate_millipercent_snapshot == b.tax_rate_millipercent_snapshot
                        && a.tax_amount_cents == b.tax_amount_cents
                        && a.revenue_account_id == b.revenue_account_id
                        && a.external_source.as_deref() == b.external_source
                        && a.external_id.as_deref() == b.external_id
                });

            if header_matches && lines_match {
                return Ok((existing, existing_lines, UpsertOutcome::Unchanged));
            }

            if existing.status == CreditNoteStatus::Draft {
                let upd_sql = format!(
                    "UPDATE credit_notes \
                     SET contact_id = $2, \
                         credit_note_number = $3, \
                         issue_date = $4, \
                         currency = $5, \
                         reason = $6, \
                         notes = $7, \
                         subtotal_cents = $8, \
                         tax_cents = $9, \
                         total_cents = $10, \
                         amount_applied_cents = $11, \
                         balance_remaining_cents = $12, \
                         journal_entry_id = $13, \
                         refunded_payment_id = $14, \
                         posted_at = $15, \
                         voided_at = $16, \
                         originated_from = $17, \
                         external_source = $18, \
                         external_id = $19, \
                         external_created_at = $20, \
                         external_updated_at = $21, \
                         updated_at = $22 \
                     WHERE id = $1 \
                     RETURNING {CN_COLS}"
                );
                let row = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                    .bind(id)
                    .bind(imp.contact_id)
                    .bind(imp.credit_note_number)
                    .bind(imp.issue_date)
                    .bind(imp.currency)
                    .bind(imp.reason)
                    .bind(imp.notes)
                    .bind(imp.subtotal_cents.0)
                    .bind(imp.tax_cents.0)
                    .bind(imp.total_cents.0)
                    .bind(imp.amount_applied_cents.0)
                    .bind(imp.balance_remaining_cents.0)
                    .bind(imp.journal_entry_id)
                    .bind(imp.refunded_payment_id)
                    .bind(imp.posted_at)
                    .bind(imp.voided_at)
                    .bind(imp.originated_from)
                    .bind(imp.external_source)
                    .bind(imp.external_id)
                    .bind(imp.external_created_at)
                    .bind(imp.external_updated_at)
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let mut cn = credit_note_from_row(&row).map_err(WriteError::Db)?;

                sqlx::query("DELETE FROM credit_note_lines WHERE credit_note_id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let lines = insert_import_lines_conn(conn, company_id, id, imp_lines).await?;

                if imp.status != CreditNoteStatus::Draft {
                    let status_sql = format!(
                        "UPDATE credit_notes SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {CN_COLS}"
                    );
                    let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
                        .bind(id)
                        .bind(imp.status.as_str())
                        .bind(imp.updated_at)
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(map_write_err)?;
                    cn = credit_note_from_row(&final_row).map_err(WriteError::Db)?;
                }

                return Ok((cn, lines, UpsertOutcome::Updated));
            }

            // Already posted/void: allow only trigger-permitted updates.
            let upd_sql = format!(
                "UPDATE credit_notes \
                 SET status = $2, \
                     amount_applied_cents = $3, \
                     balance_remaining_cents = $4, \
                     journal_entry_id = $5, \
                     voided_at = $6, \
                     external_source = $7, \
                     external_id = $8, \
                     external_created_at = $9, \
                     external_updated_at = $10, \
                     updated_at = $11 \
                 WHERE id = $1 \
                 RETURNING {CN_COLS}"
            );
            let row = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(id)
                .bind(imp.status.as_str())
                .bind(imp.amount_applied_cents.0)
                .bind(imp.balance_remaining_cents.0)
                .bind(imp.journal_entry_id)
                .bind(imp.voided_at)
                .bind(imp.external_source)
                .bind(imp.external_id)
                .bind(imp.external_created_at)
                .bind(imp.external_updated_at)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let cn = credit_note_from_row(&row).map_err(WriteError::Db)?;
            return Ok((cn, existing_lines, UpsertOutcome::Updated));
        }
    }

    // Fresh insert: insert as draft, attach lines, then transition to target status.
    let id = existing_id.unwrap_or_else(new_id);
    let ins_sql = format!(
        "INSERT INTO credit_notes ( \
             id, company_id, contact_id, credit_note_number, status, issue_date, currency, \
             reason, notes, subtotal_cents, tax_cents, total_cents, amount_applied_cents, \
             balance_remaining_cents, journal_entry_id, refunded_payment_id, posted_at, \
             voided_at, originated_from, external_source, external_id, \
             external_created_at, external_updated_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, \
             $17, $18, $19, $20, \
             $21, $22, $23, $24 \
         ) RETURNING {CN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.credit_note_number)
        .bind(imp.issue_date)
        .bind(imp.currency)
        .bind(imp.reason)
        .bind(imp.notes)
        .bind(imp.subtotal_cents.0)
        .bind(imp.tax_cents.0)
        .bind(imp.total_cents.0)
        .bind(imp.amount_applied_cents.0)
        .bind(imp.balance_remaining_cents.0)
        .bind(imp.journal_entry_id)
        .bind(imp.refunded_payment_id)
        .bind(imp.posted_at)
        .bind(imp.voided_at)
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

    let mut cn = credit_note_from_row(&row).map_err(WriteError::Db)?;
    let lines = insert_import_lines_conn(conn, company_id, cn.id, imp_lines).await?;

    if imp.status != CreditNoteStatus::Draft {
        let status_sql =
            format!("UPDATE credit_notes SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {CN_COLS}");
        let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
            .bind(cn.id)
            .bind(imp.status.as_str())
            .bind(imp.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        cn = credit_note_from_row(&final_row).map_err(WriteError::Db)?;
    }

    Ok((cn, lines, UpsertOutcome::Inserted))
}

pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportCreditNote<'_>,
    imp_lines: &[ImportCreditNoteLine<'_>],
) -> Result<(CreditNote, Vec<CreditNoteLine>, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_credit_note_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_conn(conn, company_id, existing_id, imp, imp_lines).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_credit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_credit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_credit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

async fn import_upsert_application_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportCreditNoteApplication<'_>,
) -> Result<(CreditNoteApplication, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let get_sql = format!("SELECT {APP_COLS} FROM credit_note_applications WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(get_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let existing = application_from_row(&row).map_err(WriteError::Db)?;
            if existing.credit_note_id == imp.credit_note_id
                && existing.invoice_id == imp.invoice_id
                && existing.amount_cents == imp.amount_cents
                && existing.applied_on == imp.applied_on
                && existing.status == imp.status
                && existing.voided_at == imp.voided_at
                && existing.voided_on == imp.voided_on
                && existing.void_reason.as_deref() == imp.void_reason
            {
                return Ok((existing, UpsertOutcome::Unchanged));
            }

            if existing.status == ApplicationStatus::Active && imp.status == ApplicationStatus::Voided {
                let upd_sql = format!(
                    "UPDATE credit_note_applications \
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
                let urow = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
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
                    application_from_row(&urow).map_err(WriteError::Db)?,
                    UpsertOutcome::Updated,
                ));
            }

            return Err(WriteError::ImmutableApplication);
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins_sql = format!(
        "INSERT INTO credit_note_applications ( \
             id, company_id, credit_note_id, invoice_id, amount_cents, applied_on, \
             status, created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, \
             voided_by_id, void_reason, mutation_decision_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, $17 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(ins_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.credit_note_id)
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
    imp: &ImportCreditNoteApplication<'_>,
) -> Result<(CreditNoteApplication, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_credit_note_app_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_application_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_credit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_credit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_credit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}
