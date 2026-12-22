//! Vendor debit notes, debit note lines, and append-only debit note
//! applications storage (issue #90). Every query runs inside a company-scoped
//! [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::debit_note::{self, DebitNoteStatus};
use visibooks_domain::inventory::{MovementSourceType, StockQuantity};
use visibooks_domain::invoice::Quantity;
use visibooks_domain::payment::ApplicationStatus;
use visibooks_domain::search::like_substring_pattern;

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::inventory::InventoryMovement;
use crate::{Tx, new_id};

/// Stored vendor debit note header row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNote {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub debit_note_number: Option<String>,
    pub status: DebitNoteStatus,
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
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored debit note header paired with its vendor contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNoteWithContact {
    pub debit_note: DebitNote,
    pub contact_name: String,
}

/// Stored debit note line row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNoteLine {
    pub id: Uuid,
    pub debit_note_id: Uuid,
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub description: Option<String>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored append-only debit note application row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNoteApplication {
    pub id: Uuid,
    pub debit_note_id: Uuid,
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Debit note application joined with its bill's display numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNoteApplicationWithBill {
    pub application: DebitNoteApplication,
    pub bill_number: Option<String>,
    pub vendor_invoice_number: Option<String>,
}

const DN_COLS: &str = "id, contact_id, debit_note_number, status, issue_date, currency, reason, notes, \
    subtotal_cents, tax_cents, total_cents, amount_applied_cents, balance_remaining_cents, \
    journal_entry_id, posted_at, voided_at, created_at, updated_at";

const DN_COLS_ALIASED: &str = "dn.id, dn.contact_id, dn.debit_note_number, dn.status, dn.issue_date, \
    dn.currency, dn.reason, dn.notes, dn.subtotal_cents, dn.tax_cents, dn.total_cents, \
    dn.amount_applied_cents, dn.balance_remaining_cents, dn.journal_entry_id, \
    dn.posted_at, dn.voided_at, dn.created_at, dn.updated_at";

const LINE_COLS: &str = "id, debit_note_id, position, account_id, item_id, description, \
    quantity::text AS quantity, unit_price_cents, amount_cents, tax_rate_id, \
    tax_rate_millipercent_snapshot, tax_amount_cents, created_at, updated_at";

const APP_COLS: &str = "id, debit_note_id, bill_id, amount_cents, applied_on, status, \
    created_by_kind, created_by_id, voided_at, voided_on, voided_by_kind, voided_by_id, void_reason, \
    mutation_decision_id, created_at, updated_at";

const APP_COLS_ALIASED: &str = "a.id, a.debit_note_id, a.bill_id, a.amount_cents, a.applied_on, a.status, \
    a.created_by_kind, a.created_by_id, a.voided_at, a.voided_on, a.voided_by_kind, a.voided_by_id, a.void_reason, \
    a.mutation_decision_id, a.created_at, a.updated_at";

fn dn_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DebitNote> {
    let raw_status: &str = r.get("status");
    let status = DebitNoteStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid debit_note status in db: {raw_status}"))?;
    Ok(DebitNote {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        debit_note_number: r.get("debit_note_number"),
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
        posted_at: r.get("posted_at"),
        voided_at: r.get("voided_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DebitNoteLine> {
    let raw_qty: String = r.get("quantity");
    let quantity: Quantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid debit_note_line quantity in db ({raw_qty:?}): {e}"))?;
    Ok(DebitNoteLine {
        id: r.get("id"),
        debit_note_id: r.get("debit_note_id"),
        position: r.get("position"),
        account_id: r.get("account_id"),
        item_id: r.get("item_id"),
        description: r.get("description"),
        quantity,
        unit_price_cents: Cents(r.get("unit_price_cents")),
        amount_cents: Cents(r.get("amount_cents")),
        tax_rate_id: r.get("tax_rate_id"),
        tax_rate_millipercent_snapshot: r.get("tax_rate_millipercent_snapshot"),
        tax_amount_cents: Cents(r.get("tax_amount_cents")),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn parse_opt_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn app_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DebitNoteApplication> {
    let raw_status: &str = r.get("status");
    let status = ApplicationStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid debit_note_application status in db: {raw_status}"))?;
    let created_by_kind = parse_opt_actor_kind(r.get::<Option<&str>, _>("created_by_kind"))?;
    let voided_by_kind = parse_opt_actor_kind(r.get::<Option<&str>, _>("voided_by_kind"))?;
    Ok(DebitNoteApplication {
        id: r.get("id"),
        debit_note_id: r.get("debit_note_id"),
        bill_id: r.get("bill_id"),
        amount_cents: Cents(r.get("amount_cents")),
        applied_on: r.get("applied_on"),
        status,
        created_by_kind,
        created_by_id: r.get("created_by_id"),
        voided_at: r.get("voided_at"),
        voided_on: r.get("voided_on"),
        voided_by_kind,
        voided_by_id: r.get("voided_by_id"),
        void_reason: r.get("void_reason"),
        mutation_decision_id: r.get("mutation_decision_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateDebitNoteNumber,
    DuplicateActiveApplication,
    ExceedsDebitNoteTotal,
    ExceedsBillTotal,
    ImmutableDebitNote,
    ImmutableApplication,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateDebitNoteNumber => f.write_str("duplicate debit_note_number for company"),
            WriteError::DuplicateActiveApplication => {
                f.write_str("debit note already has an active application to this bill")
            }
            WriteError::ExceedsDebitNoteTotal => f.write_str("active debit applications exceed debit note total"),
            WriteError::ExceedsBillTotal => f.write_str("active payment and debit applications exceed bill total"),
            WriteError::ImmutableDebitNote => f.write_str("Posted debit notes cannot be modified"),
            WriteError::ImmutableApplication => {
                f.write_str("debit note application is append-only and cannot be modified")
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
                Some("debit_notes_company_number_unique") => return WriteError::DuplicateDebitNoteNumber,
                Some("debit_note_applications_active_dn_bill") => return WriteError::DuplicateActiveApplication,
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514") {
            match db_err.constraint() {
                Some("debit_note_applications_exceed_total" | "debit_notes_applied_lte_total") => {
                    return WriteError::ExceedsDebitNoteTotal;
                }
                Some("bill_applications_exceed_total") => return WriteError::ExceedsBillTotal,
                Some(
                    "debit_notes_immutable_when_posted"
                    | "debit_notes_immutable_when_void"
                    | "debit_note_lines_immutable_when_posted",
                ) => return WriteError::ImmutableDebitNote,
                Some(
                    "debit_note_applications_never_deleted"
                    | "debit_note_applications_immutable_fields"
                    | "debit_note_applications_immutable_when_voided"
                    | "debit_note_applications_invalid_transition",
                ) => return WriteError::ImmutableApplication,
                _ => {}
            }
        }
    }
    WriteError::Db(e.into())
}

// ── List & Get ────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct DebitNoteFilter<'a> {
    pub status: Option<DebitNoteStatus>,
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub unapplied_only: bool,
    pub query: Option<&'a str>,
    pub limit: i64,
}

pub async fn list(tx: &mut Tx, filter: DebitNoteFilter<'_>) -> anyhow::Result<Vec<DebitNoteWithContact>> {
    let query_pattern = filter
        .query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(like_substring_pattern);
    let limit = filter.limit.clamp(1, 500);

    let sql = format!(
        "SELECT {DN_COLS_ALIASED}, c.name AS contact_name \
         FROM debit_notes dn \
         JOIN contacts c ON c.id = dn.contact_id \
         WHERE ($1::text IS NULL OR dn.status = $1) \
           AND ($2::uuid IS NULL OR dn.contact_id = $2) \
           AND ($3::date IS NULL OR dn.issue_date >= $3) \
           AND ($4::date IS NULL OR dn.issue_date <= $4) \
           AND (NOT $5::bool OR (dn.status = 'posted' AND dn.balance_remaining_cents > 0)) \
           AND ($6::text IS NULL \
                OR COALESCE(dn.debit_note_number, '') ILIKE $6 ESCAPE '\\' \
                OR c.name ILIKE $6 ESCAPE '\\') \
         ORDER BY dn.issue_date DESC, dn.created_at DESC, dn.id DESC \
         LIMIT $7"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(DebitNoteStatus::as_str))
        .bind(filter.contact_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.unapplied_only)
        .bind(query_pattern)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(DebitNoteWithContact {
                debit_note: dn_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<DebitNoteWithContact>> {
    let sql = format!(
        "SELECT {DN_COLS_ALIASED}, c.name AS contact_name \
         FROM debit_notes dn \
         JOIN contacts c ON c.id = dn.contact_id \
         WHERE dn.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(DebitNoteWithContact {
                debit_note: dn_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<DebitNote>> {
    let sql = format!("SELECT {DN_COLS} FROM debit_notes WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(dn_from_row).transpose()
}

pub async fn list_lines(tx: &mut Tx, debit_note_id: Uuid) -> anyhow::Result<Vec<DebitNoteLine>> {
    let sql = format!(
        "SELECT {LINE_COLS} \
         FROM debit_note_lines \
         WHERE debit_note_id = $1 \
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(debit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(line_from_row).collect()
}

// ── Draft Create / Update / Delete ────────────────────────────────────────────

pub struct NewDraftDebitNote<'a> {
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub reason: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
}

pub struct UpdateDraftDebitNote<'a> {
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub currency: &'a str,
    pub reason: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
}

pub struct NewDebitNoteLine<'a> {
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub description: Option<&'a str>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
}

async fn insert_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    debit_note_id: Uuid,
    lines: &[NewDebitNoteLine<'_>],
    now: DateTime<Utc>,
) -> Result<Vec<DebitNoteLine>, WriteError> {
    let sql = format!(
        "INSERT INTO debit_note_lines ( \
             id, company_id, debit_note_id, position, account_id, item_id, description, \
             quantity, unit_price_cents, amount_cents, tax_rate_id, \
             tax_rate_millipercent_snapshot, tax_amount_cents, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8::numeric, $9, $10, $11, \
             $12, $13, $14, $14 \
         ) RETURNING {LINE_COLS}"
    );
    let mut inserted = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(new_id())
            .bind(company_id)
            .bind(debit_note_id)
            .bind(line.position)
            .bind(line.account_id)
            .bind(line.item_id)
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_rate_millipercent_snapshot)
            .bind(line.tax_amount_cents.0)
            .bind(now)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        inserted.push(line_from_row(&row).map_err(WriteError::Db)?);
    }
    inserted.sort_by_key(|l| (l.position, l.id));
    Ok(inserted)
}

pub async fn create_draft(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewDraftDebitNote<'_>,
    lines: &[NewDebitNoteLine<'_>],
    now: DateTime<Utc>,
) -> Result<(DebitNote, Vec<DebitNoteLine>), WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO debit_notes ( \
             id, company_id, contact_id, status, issue_date, currency, reason, notes, \
             subtotal_cents, tax_cents, total_cents, amount_applied_cents, balance_remaining_cents, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, 'draft', $4, $5, $6, $7, \
             $8, $9, $10, 0, $11, \
             $12, $12 \
         ) RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.issue_date)
        .bind(new.currency)
        .bind(new.reason)
        .bind(new.notes)
        .bind(new.subtotal_cents.0)
        .bind(new.tax_cents.0)
        .bind(new.total_cents.0)
        .bind(new.balance_remaining_cents.0)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let note = dn_from_row(&row).map_err(WriteError::Db)?;
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let inserted_lines = insert_lines_conn(conn, company_id, note.id, lines, now).await?;
    Ok((note, inserted_lines))
}

pub async fn update_draft(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    upd: UpdateDraftDebitNote<'_>,
    replace_lines: Option<&[NewDebitNoteLine<'_>]>,
    now: DateTime<Utc>,
) -> Result<Option<(DebitNote, Vec<DebitNoteLine>)>, WriteError> {
    let sql = format!(
        "UPDATE debit_notes \
         SET contact_id = $2, \
             issue_date = $3, \
             currency = $4, \
             reason = $5, \
             notes = $6, \
             subtotal_cents = $7, \
             tax_cents = $8, \
             total_cents = $9, \
             balance_remaining_cents = $10, \
             updated_at = $11 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.issue_date)
        .bind(upd.currency)
        .bind(upd.reason)
        .bind(upd.notes)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_remaining_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let Some(row) = row else {
        return Ok(None);
    };
    let note = dn_from_row(&row).map_err(WriteError::Db)?;

    let lines = match replace_lines {
        Some(new_lines) => {
            sqlx::query("DELETE FROM debit_note_lines WHERE debit_note_id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;
            let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
            insert_lines_conn(conn, company_id, id, new_lines, now).await?
        }
        None => list_lines(tx, id).await.map_err(WriteError::Db)?,
    };

    Ok(Some((note, lines)))
}

pub async fn delete_draft(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM debit_notes WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

// ── Posting, shared sequence numbering, and voiding ───────────────────────────

/// Race-safely ensures the company's `bill_sequences` row exists, locks it
/// `FOR UPDATE`, formats the next zero-padded debit note number (`DN-00001`),
/// and increments `dn_next_number` inside the caller's transaction.
///
/// Shares the exact same per-company `bill_sequences` row as bills.
pub async fn next_debit_note_number(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> Result<String, WriteError> {
    sqlx::query(
        "INSERT INTO bill_sequences (company_id, created_at, updated_at)
         VALUES ($1, $2, $2)
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let row = sqlx::query(
        "SELECT dn_prefix, dn_next_number
         FROM bill_sequences
         WHERE company_id = $1
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let prefix: String = row.get("dn_prefix");
    let current: i32 = row.get("dn_next_number");
    let formatted =
        debit_note::format_debit_note_number(&prefix, current).map_err(|e| WriteError::Db(anyhow::anyhow!(e)))?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("debit note sequence overflow")))?;

    sqlx::query(
        "UPDATE bill_sequences
         SET dn_next_number = $2, updated_at = $3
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DebitNoteLinePostUpdate {
    pub id: Uuid,
    pub amount_cents: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
}

pub async fn update_lines_for_posting(
    tx: &mut Tx,
    updates: &[DebitNoteLinePostUpdate],
    now: DateTime<Utc>,
) -> Result<(), WriteError> {
    for u in updates {
        sqlx::query(
            "UPDATE debit_note_lines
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

pub struct PostDebitNoteUpdate<'a> {
    pub debit_note_number: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_remaining_cents: Cents,
    pub journal_entry_id: Uuid,
}

pub async fn mark_posted(
    tx: &mut Tx,
    id: Uuid,
    upd: PostDebitNoteUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<Option<DebitNote>, WriteError> {
    let sql = format!(
        "UPDATE debit_notes \
         SET debit_note_number = $2, \
             status = 'posted', \
             subtotal_cents = $3, \
             tax_cents = $4, \
             total_cents = $5, \
             balance_remaining_cents = $6, \
             journal_entry_id = $7, \
             posted_at = $8, \
             updated_at = $8 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.debit_note_number)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_remaining_cents.0)
        .bind(upd.journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(dn_from_row).transpose().map_err(WriteError::Db)
}

pub async fn update_application_balances(
    tx: &mut Tx,
    id: Uuid,
    amount_applied_cents: Cents,
    balance_remaining_cents: Cents,
    now: DateTime<Utc>,
) -> Result<Option<DebitNote>, WriteError> {
    let sql = format!(
        "UPDATE debit_notes \
         SET amount_applied_cents = $2, \
             balance_remaining_cents = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(amount_applied_cents.0)
        .bind(balance_remaining_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(dn_from_row).transpose().map_err(WriteError::Db)
}

pub async fn mark_void(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<DebitNote>, WriteError> {
    let sql = format!(
        "UPDATE debit_notes \
         SET status = 'void', \
             voided_at = $2, \
             balance_remaining_cents = 0, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(dn_from_row).transpose().map_err(WriteError::Db)
}

/// Original (non-reversal) inventory movements sourced from any of `line_ids`
/// (`source_type = 'debit_note_line'`) that have not yet been reversed.
///
/// Used by `debit_note.void` after journal reversal so imported debit notes
/// whose movements lacked `journal_entry_id` still reverse cleanly, while never
/// double-reversing movements already reversed by `journal::apply_reversal_side_effects`.
pub async fn unreversed_movements_for_debit_note_lines(
    tx: &mut Tx,
    line_ids: &[Uuid],
) -> anyhow::Result<Vec<InventoryMovement>> {
    if line_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT m.id, m.item_id, m.occurred_on, m.quantity::text AS quantity,
                m.value_cents, m.unit_cost_snapshot, m.source_type, m.source_id,
                m.journal_entry_id, m.segment_id, m.provisional, m.reversal_of_id,
                m.created_at, m.updated_at
         FROM inventory_movements m
         WHERE m.source_type = 'debit_note_line'
           AND m.source_id = ANY($1)
           AND m.reversal_of_id IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM inventory_movements r
               WHERE r.reversal_of_id = m.id
           )
         ORDER BY m.item_id, m.id",
    )
    .bind(line_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let raw_qty: String = r.get("quantity");
        let quantity: StockQuantity = raw_qty
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid inventory_movement quantity in db ({raw_qty:?}): {e}"))?;
        let raw_source_type: &str = r.get("source_type");
        let source_type = MovementSourceType::parse(raw_source_type)
            .ok_or_else(|| anyhow::anyhow!("invalid inventory_movement source_type in db: {raw_source_type}"))?;
        let unit_cost_snapshot: Option<i64> = r.get("unit_cost_snapshot");
        out.push(InventoryMovement {
            id: r.get("id"),
            item_id: r.get("item_id"),
            occurred_on: r.get("occurred_on"),
            quantity,
            value_cents: Cents(r.get("value_cents")),
            unit_cost_snapshot: unit_cost_snapshot.map(Cents),
            source_type,
            source_id: r.get("source_id"),
            journal_entry_id: r.get("journal_entry_id"),
            segment_id: r.get("segment_id"),
            provisional: r.get("provisional"),
            reversal_of_id: r.get("reversal_of_id"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        });
    }
    Ok(out)
}

// ── Append-only Debit Note Applications ───────────────────────────────────────

pub struct NewDebitNoteApplication {
    pub debit_note_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
}

pub async fn create_application(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewDebitNoteApplication,
    now: DateTime<Utc>,
) -> Result<DebitNoteApplication, WriteError> {
    let sql = format!(
        "INSERT INTO debit_note_applications ( \
             id, company_id, debit_note_id, bill_id, amount_cents, applied_on, status, \
             created_by_kind, created_by_id, mutation_decision_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, 'active', \
             $7, $8, $9, $10, $10 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new_id())
        .bind(company_id)
        .bind(new.debit_note_id)
        .bind(new.bill_id)
        .bind(new.amount_cents.0)
        .bind(new.applied_on)
        .bind(new.created_by_kind.map(ActorKind::as_str))
        .bind(new.created_by_id)
        .bind(new.mutation_decision_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    app_from_row(&row).map_err(WriteError::Db)
}

pub async fn get_application_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<DebitNoteApplication>> {
    let sql = format!("SELECT {APP_COLS} FROM debit_note_applications WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(app_from_row).transpose()
}

pub async fn void_application(
    tx: &mut Tx,
    id: Uuid,
    voided_by_kind: Option<ActorKind>,
    voided_by_id: Option<Uuid>,
    reason: &str,
    voided_on: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Option<DebitNoteApplication>, WriteError> {
    let sql = format!(
        "UPDATE debit_note_applications \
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
        .bind(reason)
        .bind(voided_on)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(app_from_row).transpose().map_err(WriteError::Db)
}

pub async fn list_applications_for_debit_note(
    tx: &mut Tx,
    debit_note_id: Uuid,
) -> anyhow::Result<Vec<DebitNoteApplicationWithBill>> {
    let sql = format!(
        "SELECT {APP_COLS_ALIASED}, b.bill_number, b.vendor_invoice_number \
         FROM debit_note_applications a \
         JOIN bills b ON b.id = a.bill_id \
         WHERE a.debit_note_id = $1 \
         ORDER BY a.created_at ASC, a.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(debit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(DebitNoteApplicationWithBill {
                application: app_from_row(r)?,
                bill_number: r.get("bill_number"),
                vendor_invoice_number: r.get("vendor_invoice_number"),
            })
        })
        .collect()
}

pub async fn list_active_applications_for_debit_note(
    tx: &mut Tx,
    debit_note_id: Uuid,
) -> anyhow::Result<Vec<DebitNoteApplication>> {
    let sql = format!(
        "SELECT {APP_COLS} \
         FROM debit_note_applications \
         WHERE debit_note_id = $1 AND status = 'active' \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(debit_note_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(app_from_row).collect()
}

pub async fn has_active_applications(tx: &mut Tx, debit_note_id: Uuid) -> anyhow::Result<bool> {
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM debit_note_applications
             WHERE debit_note_id = $1 AND status = 'active'
         )",
    )
    .bind(debit_note_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(has)
}

pub async fn active_applied_sum_for_debit_note(tx: &mut Tx, debit_note_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint
         FROM debit_note_applications
         WHERE debit_note_id = $1 AND status = 'active'",
    )
    .bind(debit_note_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

/// Sum of active debit note applications against a single bill.
/// Used by both `vendor_payment` and `debit_note` balance recomputations.
pub async fn active_applied_sum_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint
         FROM debit_note_applications
         WHERE bill_id = $1 AND status = 'active'",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

/// Total unapplied balance across all posted vendor debit notes for the current
/// company, used by the AP control account tie-out invariant (`subledger_matches_control`).
pub async fn unapplied_posted_sum(tx: &mut Tx) -> anyhow::Result<Cents> {
    let sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(balance_remaining_cents), 0)::bigint
         FROM debit_notes
         WHERE status = 'posted'
           AND balance_remaining_cents > 0",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(sum))
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportDebitNote<'a> {
    pub contact_id: Uuid,
    pub debit_note_number: Option<&'a str>,
    pub status: DebitNoteStatus,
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
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportDebitNoteLine<'a> {
    pub id: Uuid,
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub description: Option<&'a str>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn header_doc_fields_equal(cur: &DebitNote, imp: &ImportDebitNote<'_>) -> bool {
    cur.contact_id == imp.contact_id
        && cur.debit_note_number.as_deref() == imp.debit_note_number
        && cur.issue_date == imp.issue_date
        && cur.currency == imp.currency
        && cur.reason.as_deref() == imp.reason
        && cur.notes.as_deref() == imp.notes
        && cur.subtotal_cents == imp.subtotal_cents
        && cur.tax_cents == imp.tax_cents
        && cur.total_cents == imp.total_cents
        && cur.posted_at == imp.posted_at
}

fn header_all_fields_equal(cur: &DebitNote, imp: &ImportDebitNote<'_>) -> bool {
    header_doc_fields_equal(cur, imp)
        && cur.status == imp.status
        && cur.amount_applied_cents == imp.amount_applied_cents
        && cur.balance_remaining_cents == imp.balance_remaining_cents
        && cur.journal_entry_id == imp.journal_entry_id
        && cur.voided_at == imp.voided_at
}

fn lines_equal(cur: &[DebitNoteLine], imp: &[ImportDebitNoteLine<'_>]) -> bool {
    if cur.len() != imp.len() {
        return false;
    }
    cur.iter().zip(imp.iter()).all(|(a, b)| {
        a.position == b.position
            && a.account_id == b.account_id
            && a.item_id == b.item_id
            && a.description.as_deref() == b.description
            && a.quantity == b.quantity
            && a.unit_price_cents == b.unit_price_cents
            && a.amount_cents == b.amount_cents
            && a.tax_rate_id == b.tax_rate_id
            && a.tax_rate_millipercent_snapshot == b.tax_rate_millipercent_snapshot
            && a.tax_amount_cents == b.tax_amount_cents
    })
}

async fn insert_import_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    debit_note_id: Uuid,
    lines: &[ImportDebitNoteLine<'_>],
) -> Result<Vec<DebitNoteLine>, WriteError> {
    let sql = format!(
        "INSERT INTO debit_note_lines ( \
             id, company_id, debit_note_id, position, account_id, item_id, description, \
             quantity, unit_price_cents, amount_cents, tax_rate_id, \
             tax_rate_millipercent_snapshot, tax_amount_cents, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8::numeric, $9, $10, $11, \
             $12, $13, $14, $15 \
         ) RETURNING {LINE_COLS}"
    );
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(line.id)
            .bind(company_id)
            .bind(debit_note_id)
            .bind(line.position)
            .bind(line.account_id)
            .bind(line.item_id)
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_rate_millipercent_snapshot)
            .bind(line.tax_amount_cents.0)
            .bind(line.created_at)
            .bind(line.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        out.push(line_from_row(&row).map_err(WriteError::Db)?);
    }
    Ok(out)
}

async fn import_upsert_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportDebitNote<'_>,
    imp_lines: &[ImportDebitNoteLine<'_>],
) -> Result<(DebitNote, Vec<DebitNoteLine>, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let select_sql = format!("SELECT {DN_COLS} FROM debit_notes WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(select_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = dn_from_row(&row).map_err(WriteError::Db)?;
            let lines_sql = format!(
                "SELECT {LINE_COLS} FROM debit_note_lines WHERE debit_note_id = $1 ORDER BY position ASC, id ASC"
            );
            let cur_line_rows = sqlx::query(sqlx::AssertSqlSafe(lines_sql))
                .bind(id)
                .fetch_all(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let cur_lines: Vec<DebitNoteLine> = cur_line_rows
                .iter()
                .map(line_from_row)
                .collect::<anyhow::Result<_>>()
                .map_err(WriteError::Db)?;

            if header_all_fields_equal(&cur, imp) && lines_equal(&cur_lines, imp_lines) {
                return Ok((cur, cur_lines, UpsertOutcome::Unchanged));
            }

            if cur.status == DebitNoteStatus::Draft {
                let upd_sql = format!(
                    "UPDATE debit_notes \
                     SET contact_id = $2, debit_note_number = $3, issue_date = $4, \
                         currency = $5, reason = $6, notes = $7, subtotal_cents = $8, \
                         tax_cents = $9, total_cents = $10, amount_applied_cents = $11, \
                         balance_remaining_cents = $12, journal_entry_id = $13, \
                         posted_at = $14, voided_at = $15, updated_at = $16 \
                     WHERE id = $1 \
                     RETURNING {DN_COLS}"
                );
                let _ = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                    .bind(id)
                    .bind(imp.contact_id)
                    .bind(imp.debit_note_number)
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
                    .bind(imp.posted_at)
                    .bind(imp.voided_at)
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;

                sqlx::query("DELETE FROM debit_note_lines WHERE debit_note_id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let new_lines = insert_import_lines_conn(conn, company_id, id, imp_lines).await?;

                let status_sql =
                    format!("UPDATE debit_notes SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {DN_COLS}");
                let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
                    .bind(id)
                    .bind(imp.status.as_str())
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let updated = dn_from_row(&final_row).map_err(WriteError::Db)?;
                return Ok((updated, new_lines, UpsertOutcome::Updated));
            }

            if !header_doc_fields_equal(&cur, imp) || !lines_equal(&cur_lines, imp_lines) {
                return Err(WriteError::ImmutableDebitNote);
            }

            let upd_sql = format!(
                "UPDATE debit_notes \
                 SET status = $2, \
                     amount_applied_cents = $3, \
                     balance_remaining_cents = $4, \
                     journal_entry_id = $5, \
                     voided_at = $6, \
                     updated_at = $7 \
                 WHERE id = $1 \
                 RETURNING {DN_COLS}"
            );
            let final_row = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(id)
                .bind(imp.status.as_str())
                .bind(imp.amount_applied_cents.0)
                .bind(imp.balance_remaining_cents.0)
                .bind(imp.journal_entry_id)
                .bind(imp.voided_at)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let updated = dn_from_row(&final_row).map_err(WriteError::Db)?;
            return Ok((updated, cur_lines, UpsertOutcome::Updated));
        }
    }

    // Fresh insert: insert as 'draft', insert lines, then transition to target status.
    let id = existing_id.unwrap_or_else(new_id);
    let insert_sql = format!(
        "INSERT INTO debit_notes ( \
             id, company_id, contact_id, debit_note_number, status, issue_date, currency, \
             reason, notes, subtotal_cents, tax_cents, total_cents, amount_applied_cents, \
             balance_remaining_cents, journal_entry_id, posted_at, voided_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, $17, $18 \
         ) RETURNING {DN_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.debit_note_number)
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
        .bind(imp.posted_at)
        .bind(imp.voided_at)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;

    let mut note = dn_from_row(&row).map_err(WriteError::Db)?;
    let lines = insert_import_lines_conn(conn, company_id, note.id, imp_lines).await?;

    if imp.status != DebitNoteStatus::Draft {
        let status_sql =
            format!("UPDATE debit_notes SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {DN_COLS}");
        let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
            .bind(note.id)
            .bind(imp.status.as_str())
            .bind(imp.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        note = dn_from_row(&final_row).map_err(WriteError::Db)?;
    }

    Ok((note, lines, UpsertOutcome::Inserted))
}

pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportDebitNote<'_>,
    imp_lines: &[ImportDebitNoteLine<'_>],
) -> Result<(DebitNote, Vec<DebitNoteLine>, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_debit_note_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_conn(conn, company_id, existing_id, imp, imp_lines).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_debit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_debit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_debit_note_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

pub struct ImportDebitNoteApplication {
    pub debit_note_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub applied_on: NaiveDate,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

async fn import_upsert_application_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportDebitNoteApplication,
) -> Result<(DebitNoteApplication, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let select_sql = format!("SELECT {APP_COLS} FROM debit_note_applications WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(select_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = app_from_row(&row).map_err(WriteError::Db)?;
            if cur.debit_note_id == imp.debit_note_id
                && cur.bill_id == imp.bill_id
                && cur.amount_cents == imp.amount_cents
                && cur.applied_on == imp.applied_on
                && cur.status == ApplicationStatus::Active
            {
                return Ok((cur, UpsertOutcome::Unchanged));
            }
            return Err(WriteError::ImmutableApplication);
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let insert_sql = format!(
        "INSERT INTO debit_note_applications ( \
             id, company_id, debit_note_id, bill_id, amount_cents, applied_on, status, \
             created_by_kind, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, 'active', \
             'system', $7, $8 \
         ) RETURNING {APP_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.debit_note_id)
        .bind(imp.bill_id)
        .bind(imp.amount_cents.0)
        .bind(imp.applied_on)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;

    Ok((app_from_row(&row).map_err(WriteError::Db)?, UpsertOutcome::Inserted))
}

pub async fn import_upsert_application_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportDebitNoteApplication,
) -> Result<(DebitNoteApplication, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_debit_note_app_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_application_conn(conn, company_id, existing_id, imp).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_debit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_debit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_debit_note_app_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}
