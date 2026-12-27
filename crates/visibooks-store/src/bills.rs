//! Vendor bills, bill lines, and gapless bill numbering sequences storage.
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bill::{BillStatus, ItemDisposition};
use visibooks_domain::inventory::{MovementSourceType, StockQuantity};
use visibooks_domain::invoice::Quantity;
use visibooks_domain::search::like_substring_pattern;

use crate::import::UpsertOutcome;
use crate::inventory::InventoryMovement;
use crate::{Tx, new_id};

/// Stored vendor bill header row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bill {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub bill_number: Option<String>,
    pub vendor_invoice_number: Option<String>,
    pub status: BillStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub po_number: Option<String>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<String>,
    pub journal_entry_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored bill header paired with its vendor contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillWithContact {
    pub bill: Bill,
    pub contact_name: String,
}

/// Stored bill line row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillLine {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub disposition: Option<ItemDisposition>,
    pub description: Option<String>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub segment_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const BILL_COLS: &str = "id, contact_id, bill_number, vendor_invoice_number, status, issue_date, due_date, \
    currency, po_number, subtotal_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents, \
    notes, journal_entry_id, posted_at, voided_at, external_source, external_id, metadata, \
    created_at, updated_at";

const BILL_COLS_ALIASED: &str = "b.id, b.contact_id, b.bill_number, b.vendor_invoice_number, b.status, \
    b.issue_date, b.due_date, b.currency, b.po_number, b.subtotal_cents, b.tax_cents, b.total_cents, \
    b.amount_paid_cents, b.balance_due_cents, b.notes, b.journal_entry_id, b.posted_at, b.voided_at, \
    b.external_source, b.external_id, b.metadata, b.created_at, b.updated_at";

const LINE_COLS: &str = "id, bill_id, position, account_id, item_id, disposition, description, \
    quantity::text AS quantity, unit_price_cents, amount_cents, tax_rate_id, \
    tax_rate_millipercent_snapshot, tax_amount_cents, segment_id, created_at, updated_at";

fn bill_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Bill> {
    let raw_status: &str = r.get("status");
    let status =
        BillStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid bill status in db: {raw_status}"))?;
    Ok(Bill {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        bill_number: r.get("bill_number"),
        vendor_invoice_number: r.get("vendor_invoice_number"),
        status,
        issue_date: r.get("issue_date"),
        due_date: r.get("due_date"),
        currency: r.get("currency"),
        po_number: r.get("po_number"),
        subtotal_cents: Cents(r.get("subtotal_cents")),
        tax_cents: Cents(r.get("tax_cents")),
        total_cents: Cents(r.get("total_cents")),
        amount_paid_cents: Cents(r.get("amount_paid_cents")),
        balance_due_cents: Cents(r.get("balance_due_cents")),
        notes: r.get("notes"),
        journal_entry_id: r.get("journal_entry_id"),
        posted_at: r.get("posted_at"),
        voided_at: r.get("voided_at"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        metadata: r.get("metadata"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<BillLine> {
    let raw_qty: String = r.get("quantity");
    let quantity: Quantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bill_line quantity in db ({raw_qty:?}): {e}"))?;
    let raw_disp: Option<String> = r.get("disposition");
    let disposition = match raw_disp.as_deref() {
        Some(s) => {
            Some(ItemDisposition::parse(s).ok_or_else(|| anyhow::anyhow!("invalid bill_line disposition in db: {s}"))?)
        }
        None => None,
    };
    Ok(BillLine {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        position: r.get("position"),
        account_id: r.get("account_id"),
        item_id: r.get("item_id"),
        disposition,
        description: r.get("description"),
        quantity,
        unit_price_cents: Cents(r.get("unit_price_cents")),
        amount_cents: Cents(r.get("amount_cents")),
        tax_rate_id: r.get("tax_rate_id"),
        tax_rate_millipercent_snapshot: r.get("tax_rate_millipercent_snapshot"),
        tax_amount_cents: Cents(r.get("tax_amount_cents")),
        segment_id: r.get("segment_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateBillNumber,
    DuplicateExternalId,
    ImmutableBill,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateBillNumber => f.write_str("duplicate bill_number for company"),
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and external_source"),
            WriteError::ImmutableBill => f.write_str("Bills cannot be modified after posting"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some("bills_company_number_unique") => return WriteError::DuplicateBillNumber,
                Some("bills_company_external_source_id_unique" | "bills_company_external_id_no_source_unique") => {
                    return WriteError::DuplicateExternalId;
                }
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some("bills_immutable_when_posted" | "bills_immutable_when_void" | "bill_lines_immutable_when_posted")
            )
        {
            return WriteError::ImmutableBill;
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct BillFilter<'a> {
    pub status: Option<BillStatus>,
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub open_only: bool,
    pub without_ledger_entry: bool,
    pub query: Option<&'a str>,
    pub limit: i64,
}

pub struct NewDraftBill<'a> {
    pub contact_id: Uuid,
    pub vendor_invoice_number: Option<&'a str>,
    pub po_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub metadata: &'a Value,
}

pub struct UpdateDraftBill<'a> {
    pub contact_id: Uuid,
    pub vendor_invoice_number: Option<&'a str>,
    pub po_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub metadata: &'a Value,
}

pub struct NewBillLine<'a> {
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub disposition: Option<ItemDisposition>,
    pub description: Option<&'a str>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub segment_id: Option<Uuid>,
}

pub async fn list(tx: &mut Tx, filter: BillFilter<'_>) -> anyhow::Result<Vec<BillWithContact>> {
    let query_pattern = filter
        .query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(like_substring_pattern);
    let limit = filter.limit.clamp(1, 500);

    let sql = format!(
        "SELECT {BILL_COLS_ALIASED}, c.name AS contact_name \
         FROM bills b \
         JOIN contacts c ON c.id = b.contact_id \
         WHERE ($1::text IS NULL OR b.status = $1) \
           AND ($2::uuid IS NULL OR b.contact_id = $2) \
           AND ($3::date IS NULL OR b.issue_date >= $3) \
           AND ($4::date IS NULL OR b.issue_date <= $4) \
           AND (NOT $5::bool OR b.balance_due_cents > 0) \
           AND (NOT $6::bool OR b.journal_entry_id IS NULL) \
           AND ($7::text IS NULL \
                OR COALESCE(b.bill_number, '') ILIKE $7 ESCAPE '\\' \
                OR COALESCE(b.vendor_invoice_number, '') ILIKE $7 ESCAPE '\\' \
                OR COALESCE(b.po_number, '') ILIKE $7 ESCAPE '\\' \
                OR c.name ILIKE $7 ESCAPE '\\') \
         ORDER BY b.issue_date DESC, b.created_at DESC, b.id DESC \
         LIMIT $8"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(BillStatus::as_str))
        .bind(filter.contact_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.open_only)
        .bind(filter.without_ledger_entry)
        .bind(query_pattern)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(BillWithContact {
                bill: bill_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BillWithContact>> {
    let sql = format!(
        "SELECT {BILL_COLS_ALIASED}, c.name AS contact_name \
         FROM bills b \
         JOIN contacts c ON c.id = b.contact_id \
         WHERE b.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(BillWithContact {
                bill: bill_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Bill>> {
    let sql = format!("SELECT {BILL_COLS} FROM bills WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(bill_from_row).transpose()
}

pub async fn list_lines(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<BillLine>> {
    let sql = format!(
        "SELECT {LINE_COLS} \
         FROM bill_lines \
         WHERE bill_id = $1 \
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(bill_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(line_from_row).collect()
}

async fn insert_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    bill_id: Uuid,
    lines: &[NewBillLine<'_>],
    now: DateTime<Utc>,
) -> Result<Vec<BillLine>, WriteError> {
    let sql = format!(
        "INSERT INTO bill_lines ( \
             id, company_id, bill_id, position, account_id, item_id, disposition, \
             description, quantity, unit_price_cents, amount_cents, tax_rate_id, \
             tax_rate_millipercent_snapshot, tax_amount_cents, segment_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9::numeric, $10, $11, $12, \
             $13, $14, $15, $16, $16 \
         ) RETURNING {LINE_COLS}"
    );
    let mut inserted = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(new_id())
            .bind(company_id)
            .bind(bill_id)
            .bind(line.position)
            .bind(line.account_id)
            .bind(line.item_id)
            .bind(line.disposition.map(ItemDisposition::as_str))
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_rate_millipercent_snapshot)
            .bind(line.tax_amount_cents.0)
            .bind(line.segment_id)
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
    new: NewDraftBill<'_>,
    lines: &[NewBillLine<'_>],
    now: DateTime<Utc>,
) -> Result<(Bill, Vec<BillLine>), WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO bills ( \
             id, company_id, contact_id, vendor_invoice_number, status, issue_date, due_date, \
             currency, po_number, subtotal_cents, tax_cents, total_cents, \
             amount_paid_cents, balance_due_cents, notes, external_source, external_id, \
             metadata, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, \
             0, $12, $13, $14, $15, \
             $16, $17, $17 \
         ) RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.vendor_invoice_number)
        .bind(new.issue_date)
        .bind(new.due_date)
        .bind(new.currency)
        .bind(new.po_number)
        .bind(new.subtotal_cents.0)
        .bind(new.tax_cents.0)
        .bind(new.total_cents.0)
        .bind(new.balance_due_cents.0)
        .bind(new.notes)
        .bind(new.external_source)
        .bind(new.external_id)
        .bind(new.metadata)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let bill = bill_from_row(&row).map_err(WriteError::Db)?;
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let inserted_lines = insert_lines_conn(conn, company_id, bill.id, lines, now).await?;
    Ok((bill, inserted_lines))
}

pub async fn update_draft(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    upd: UpdateDraftBill<'_>,
    replace_lines: Option<&[NewBillLine<'_>]>,
    now: DateTime<Utc>,
) -> Result<Option<(Bill, Vec<BillLine>)>, WriteError> {
    let sql = format!(
        "UPDATE bills \
         SET contact_id = $2, \
             vendor_invoice_number = $3, \
             po_number = $4, \
             issue_date = $5, \
             due_date = $6, \
             currency = $7, \
             subtotal_cents = $8, \
             tax_cents = $9, \
             total_cents = $10, \
             balance_due_cents = $11, \
             notes = $12, \
             external_source = $13, \
             external_id = $14, \
             metadata = $15, \
             updated_at = $16 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.vendor_invoice_number)
        .bind(upd.po_number)
        .bind(upd.issue_date)
        .bind(upd.due_date)
        .bind(upd.currency)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_due_cents.0)
        .bind(upd.notes)
        .bind(upd.external_source)
        .bind(upd.external_id)
        .bind(upd.metadata)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let Some(row) = row else {
        return Ok(None);
    };
    let bill = bill_from_row(&row).map_err(WriteError::Db)?;

    let lines = match replace_lines {
        Some(new_lines) => {
            sqlx::query("DELETE FROM bill_lines WHERE bill_id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;
            let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
            insert_lines_conn(conn, company_id, id, new_lines, now).await?
        }
        None => list_lines(tx, id).await.map_err(WriteError::Db)?,
    };

    Ok(Some((bill, lines)))
}

pub async fn delete_draft(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM bills WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

// ── Posting, numbering sequences, and voiding (#86, #87) ──────────────────────

/// Stored per-company bill & debit-note numbering sequence row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillSequence {
    pub company_id: Uuid,
    pub prefix: String,
    pub next_number: i32,
    pub dn_prefix: String,
    pub dn_next_number: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn sequence_from_row(r: &sqlx::postgres::PgRow) -> BillSequence {
    BillSequence {
        company_id: r.get("company_id"),
        prefix: r.get("prefix"),
        next_number: r.get("next_number"),
        dn_prefix: r.get("dn_prefix"),
        dn_next_number: r.get("dn_next_number"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn get_sequence(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<BillSequence>> {
    let row = sqlx::query(
        "SELECT company_id, prefix, next_number, dn_prefix, dn_next_number, created_at, updated_at
         FROM bill_sequences
         WHERE company_id = $1",
    )
    .bind(company_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(sequence_from_row))
}

/// Race-safely ensures the company's `bill_sequences` row exists, locks it
/// `FOR UPDATE`, formats the next zero-padded bill number, and increments
/// `next_number` inside the caller's transaction.
///
/// Rolling back the transaction (preview mode or posting refusal) rolls back
/// the increment too, keeping numbering gapless.
pub async fn next_bill_number(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> Result<String, WriteError> {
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
        "SELECT prefix, next_number
         FROM bill_sequences
         WHERE company_id = $1
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let prefix: String = row.get("prefix");
    let current: i32 = row.get("next_number");
    let formatted =
        visibooks_domain::bill::format_bill_number(&prefix, current).map_err(|e| WriteError::Db(anyhow::anyhow!(e)))?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("bill sequence overflow")))?;

    sqlx::query(
        "UPDATE bill_sequences
         SET next_number = $2, updated_at = $3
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
pub struct BillLinePostUpdate {
    pub id: Uuid,
    pub amount_cents: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
}

/// Updates line amounts, tax amounts, and `tax_rate_millipercent_snapshot`
/// while the parent bill is still `draft`.
pub async fn update_lines_for_posting(
    tx: &mut Tx,
    updates: &[BillLinePostUpdate],
    now: DateTime<Utc>,
) -> Result<(), WriteError> {
    for u in updates {
        sqlx::query(
            "UPDATE bill_lines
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

pub struct PostBillUpdate<'a> {
    pub bill_number: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub journal_entry_id: Uuid,
}

/// Transitions a draft bill to `posted`, assigning its number, totals, journal
/// entry link, and `posted_at`.
pub async fn mark_posted(
    tx: &mut Tx,
    id: Uuid,
    upd: PostBillUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Bill>, WriteError> {
    let sql = format!(
        "UPDATE bills \
         SET bill_number = $2, \
             status = 'posted', \
             subtotal_cents = $3, \
             tax_cents = $4, \
             total_cents = $5, \
             balance_due_cents = $6, \
             journal_entry_id = $7, \
             posted_at = $8, \
             updated_at = $8 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.bill_number)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_due_cents.0)
        .bind(upd.journal_entry_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(bill_from_row).transpose().map_err(WriteError::Db)
}

/// Active payment and debit-note applications blocking `bill.void`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveBillApplications {
    pub has_payment_applications: bool,
    pub has_debit_note_applications: bool,
}

/// Checks whether any active payment or debit-note application references
/// `bill_id`.
///
/// Active vendor payment applications are queried from `bill_applications`
/// (`status = 'active'`, #88) and active debit note applications from
/// `debit_note_applications` (`status = 'active'`, #90).
pub async fn active_applications(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<ActiveBillApplications> {
    let has_payment_applications: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM bill_applications
             WHERE bill_id = $1 AND status = 'active'
         )",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    let has_debit_note_applications: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM debit_note_applications
             WHERE bill_id = $1 AND status = 'active'
         )",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ActiveBillApplications {
        has_payment_applications,
        has_debit_note_applications,
    })
}

/// Original (non-reversal) inventory movements sourced from any of `line_ids`
/// (`source_type = 'bill_line'`) that have not yet been reversed.
///
/// Used by `bill.void` after journal reversal so even imported bills whose
/// movements lacked `journal_entry_id` still reverse cleanly (and never double-
/// reverse when `journal::apply_reversal_side_effects` already reversed them).
pub async fn unreversed_movements_for_bill_lines(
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
         WHERE m.source_type = 'bill_line'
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

/// Transitions a posted bill to `void`, stamping `voided_at` and clearing
/// `balance_due_cents` to `0`.
pub async fn mark_void(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<Bill>, WriteError> {
    let sql = format!(
        "UPDATE bills \
         SET status = 'void', \
             voided_at = $2, \
             balance_due_cents = 0, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(bill_from_row).transpose().map_err(WriteError::Db)
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportBill<'a> {
    pub contact_id: Uuid,
    pub bill_number: Option<&'a str>,
    pub vendor_invoice_number: Option<&'a str>,
    pub status: BillStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub po_number: Option<&'a str>,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub journal_entry_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub metadata: &'a Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportBillLine<'a> {
    pub id: Uuid,
    pub position: i32,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub disposition: Option<ItemDisposition>,
    pub description: Option<&'a str>,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub segment_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn header_doc_fields_equal(cur: &Bill, imp: &ImportBill<'_>) -> bool {
    cur.contact_id == imp.contact_id
        && cur.bill_number.as_deref() == imp.bill_number
        && cur.vendor_invoice_number.as_deref() == imp.vendor_invoice_number
        && cur.issue_date == imp.issue_date
        && cur.due_date == imp.due_date
        && cur.currency == imp.currency
        && cur.po_number.as_deref() == imp.po_number
        && cur.subtotal_cents == imp.subtotal_cents
        && cur.tax_cents == imp.tax_cents
        && cur.total_cents == imp.total_cents
        && cur.notes.as_deref() == imp.notes
        && cur.posted_at == imp.posted_at
        && cur.external_source.as_deref() == imp.external_source
        && cur.external_id.as_deref() == imp.external_id
}

fn header_all_fields_equal(cur: &Bill, imp: &ImportBill<'_>) -> bool {
    header_doc_fields_equal(cur, imp)
        && cur.status == imp.status
        && cur.amount_paid_cents == imp.amount_paid_cents
        && cur.balance_due_cents == imp.balance_due_cents
        && cur.journal_entry_id == imp.journal_entry_id
        && cur.voided_at == imp.voided_at
        && &cur.metadata == imp.metadata
}

fn lines_equal(cur: &[BillLine], imp: &[ImportBillLine<'_>]) -> bool {
    if cur.len() != imp.len() {
        return false;
    }
    cur.iter().zip(imp.iter()).all(|(a, b)| {
        a.position == b.position
            && a.account_id == b.account_id
            && a.item_id == b.item_id
            && a.disposition == b.disposition
            && a.description.as_deref() == b.description
            && a.quantity == b.quantity
            && a.unit_price_cents == b.unit_price_cents
            && a.amount_cents == b.amount_cents
            && a.tax_rate_id == b.tax_rate_id
            && a.tax_rate_millipercent_snapshot == b.tax_rate_millipercent_snapshot
            && a.tax_amount_cents == b.tax_amount_cents
            && a.segment_id == b.segment_id
    })
}

async fn insert_import_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    bill_id: Uuid,
    lines: &[ImportBillLine<'_>],
) -> Result<Vec<BillLine>, WriteError> {
    let sql = format!(
        "INSERT INTO bill_lines ( \
             id, company_id, bill_id, position, account_id, item_id, disposition, \
             description, quantity, unit_price_cents, amount_cents, tax_rate_id, \
             tax_rate_millipercent_snapshot, tax_amount_cents, segment_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, \
             $8, $9::numeric, $10, $11, $12, \
             $13, $14, $15, $16, $17 \
         ) RETURNING {LINE_COLS}"
    );
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(line.id)
            .bind(company_id)
            .bind(bill_id)
            .bind(line.position)
            .bind(line.account_id)
            .bind(line.item_id)
            .bind(line.disposition.map(ItemDisposition::as_str))
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_rate_millipercent_snapshot)
            .bind(line.tax_amount_cents.0)
            .bind(line.segment_id)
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
    imp: &ImportBill<'_>,
    imp_lines: &[ImportBillLine<'_>],
) -> Result<(Bill, Vec<BillLine>, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let select_sql = format!("SELECT {BILL_COLS} FROM bills WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(select_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = bill_from_row(&row).map_err(WriteError::Db)?;
            let lines_sql =
                format!("SELECT {LINE_COLS} FROM bill_lines WHERE bill_id = $1 ORDER BY position ASC, id ASC");
            let cur_line_rows = sqlx::query(sqlx::AssertSqlSafe(lines_sql))
                .bind(id)
                .fetch_all(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let cur_lines: Vec<BillLine> = cur_line_rows
                .iter()
                .map(line_from_row)
                .collect::<anyhow::Result<_>>()
                .map_err(WriteError::Db)?;

            if header_all_fields_equal(&cur, imp) && lines_equal(&cur_lines, imp_lines) {
                return Ok((cur, cur_lines, UpsertOutcome::Unchanged));
            }

            if cur.status == BillStatus::Draft {
                let upd_sql = format!(
                    "UPDATE bills \
                     SET contact_id = $2, bill_number = $3, vendor_invoice_number = $4, \
                         issue_date = $5, due_date = $6, currency = $7, po_number = $8, \
                         subtotal_cents = $9, tax_cents = $10, total_cents = $11, \
                         amount_paid_cents = $12, balance_due_cents = $13, notes = $14, \
                         journal_entry_id = $15, posted_at = $16, voided_at = $17, \
                         external_source = $18, external_id = $19, metadata = $20, updated_at = $21 \
                     WHERE id = $1 \
                     RETURNING {BILL_COLS}"
                );
                let _ = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                    .bind(id)
                    .bind(imp.contact_id)
                    .bind(imp.bill_number)
                    .bind(imp.vendor_invoice_number)
                    .bind(imp.issue_date)
                    .bind(imp.due_date)
                    .bind(imp.currency)
                    .bind(imp.po_number)
                    .bind(imp.subtotal_cents.0)
                    .bind(imp.tax_cents.0)
                    .bind(imp.total_cents.0)
                    .bind(imp.amount_paid_cents.0)
                    .bind(imp.balance_due_cents.0)
                    .bind(imp.notes)
                    .bind(imp.journal_entry_id)
                    .bind(imp.posted_at)
                    .bind(imp.voided_at)
                    .bind(imp.external_source)
                    .bind(imp.external_id)
                    .bind(imp.metadata)
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;

                sqlx::query("DELETE FROM bill_lines WHERE bill_id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let new_lines = insert_import_lines_conn(conn, company_id, id, imp_lines).await?;

                let status_sql =
                    format!("UPDATE bills SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {BILL_COLS}");
                let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
                    .bind(id)
                    .bind(imp.status.as_str())
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let updated = bill_from_row(&final_row).map_err(WriteError::Db)?;
                return Ok((updated, new_lines, UpsertOutcome::Updated));
            }

            // Posted or void: document fields and lines must remain immutable.
            if !header_doc_fields_equal(&cur, imp) || !lines_equal(&cur_lines, imp_lines) {
                return Err(WriteError::ImmutableBill);
            }

            let upd_sql = format!(
                "UPDATE bills \
                 SET status = $2, \
                     amount_paid_cents = $3, \
                     balance_due_cents = $4, \
                     journal_entry_id = $5, \
                     voided_at = $6, \
                     metadata = $7, \
                     updated_at = $8 \
                 WHERE id = $1 \
                 RETURNING {BILL_COLS}"
            );
            let final_row = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(id)
                .bind(imp.status.as_str())
                .bind(imp.amount_paid_cents.0)
                .bind(imp.balance_due_cents.0)
                .bind(imp.journal_entry_id)
                .bind(imp.voided_at)
                .bind(imp.metadata)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let updated = bill_from_row(&final_row).map_err(WriteError::Db)?;
            return Ok((updated, cur_lines, UpsertOutcome::Updated));
        }
    }

    // Fresh insert: insert as 'draft', insert lines, then transition to target status.
    let id = existing_id.unwrap_or_else(new_id);
    let insert_sql = format!(
        "INSERT INTO bills ( \
             id, company_id, contact_id, bill_number, vendor_invoice_number, status, \
             issue_date, due_date, currency, po_number, subtotal_cents, tax_cents, total_cents, \
             amount_paid_cents, balance_due_cents, notes, journal_entry_id, posted_at, voided_at, \
             external_source, external_id, metadata, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, 'draft', \
             $6, $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $16, $17, $18, \
             $19, $20, $21, $22, $23 \
         ) RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.bill_number)
        .bind(imp.vendor_invoice_number)
        .bind(imp.issue_date)
        .bind(imp.due_date)
        .bind(imp.currency)
        .bind(imp.po_number)
        .bind(imp.subtotal_cents.0)
        .bind(imp.tax_cents.0)
        .bind(imp.total_cents.0)
        .bind(imp.amount_paid_cents.0)
        .bind(imp.balance_due_cents.0)
        .bind(imp.notes)
        .bind(imp.journal_entry_id)
        .bind(imp.posted_at)
        .bind(imp.voided_at)
        .bind(imp.external_source)
        .bind(imp.external_id)
        .bind(imp.metadata)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;

    let mut bill = bill_from_row(&row).map_err(WriteError::Db)?;
    let lines = insert_import_lines_conn(conn, company_id, bill.id, imp_lines).await?;

    if imp.status != BillStatus::Draft {
        let status_sql = format!("UPDATE bills SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {BILL_COLS}");
        let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
            .bind(bill.id)
            .bind(imp.status.as_str())
            .bind(imp.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        bill = bill_from_row(&final_row).map_err(WriteError::Db)?;
    }

    Ok((bill, lines, UpsertOutcome::Inserted))
}

/// Runs a bill + lines import upsert inside a Postgres savepoint so one
/// colliding/bad row rolls back cleanly without aborting the outer import.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportBill<'_>,
    imp_lines: &[ImportBillLine<'_>],
) -> Result<(Bill, Vec<BillLine>, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_bill_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_conn(conn, company_id, existing_id, imp, imp_lines).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_bill_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_bill_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_bill_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

/// Complete bill sequence payload used by `visibooks-import-rails`.
pub struct ImportBillSequence<'a> {
    pub prefix: &'a str,
    pub next_number: i32,
    pub dn_prefix: &'a str,
    pub dn_next_number: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent upsert of a company's `bill_sequences` row for
/// `visibooks-import-rails`.
pub async fn upsert_imported_sequence(
    tx: &mut Tx,
    company_id: Uuid,
    imp: &ImportBillSequence<'_>,
) -> anyhow::Result<UpsertOutcome> {
    if let Some(existing) = get_sequence(tx, company_id).await? {
        if existing.prefix == imp.prefix
            && existing.next_number == imp.next_number
            && existing.dn_prefix == imp.dn_prefix
            && existing.dn_next_number == imp.dn_next_number
        {
            return Ok(UpsertOutcome::Unchanged);
        }

        sqlx::query(
            "UPDATE bill_sequences
             SET prefix = $2,
                 next_number = $3,
                 dn_prefix = $4,
                 dn_next_number = $5,
                 updated_at = $6
             WHERE company_id = $1",
        )
        .bind(company_id)
        .bind(imp.prefix)
        .bind(imp.next_number)
        .bind(imp.dn_prefix)
        .bind(imp.dn_next_number)
        .bind(imp.updated_at)
        .execute(&mut **tx)
        .await?;
        return Ok(UpsertOutcome::Updated);
    }

    sqlx::query(
        "INSERT INTO bill_sequences (
             company_id, prefix, next_number, dn_prefix, dn_next_number, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(company_id)
    .bind(imp.prefix)
    .bind(imp.next_number)
    .bind(imp.dn_prefix)
    .bind(imp.dn_next_number)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut **tx)
    .await?;

    Ok(UpsertOutcome::Inserted)
}

// ── Vendor payment balance updates (#88) ──────────────────────────────────────

/// Locks the requested bills in deterministic UUID order (`ORDER BY id ASC`)
/// to prevent deadlocks during concurrent vendor payment applications,
/// confirmations, or voids.
pub async fn get_many_for_update(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Bill>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {BILL_COLS} FROM bills WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(bill_from_row).collect()
}

/// Updates only `amount_paid_cents`, `balance_due_cents`, and `updated_at` on a
/// posted bill (never touches document totals).
pub async fn update_payment_balances(
    tx: &mut Tx,
    id: Uuid,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
    now: DateTime<Utc>,
) -> Result<Option<Bill>, WriteError> {
    let sql = format!(
        "UPDATE bills \
         SET amount_paid_cents = $2, \
             balance_due_cents = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(amount_paid_cents.0)
        .bind(balance_due_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(bill_from_row).transpose().map_err(WriteError::Db)
}

// ── AP aging and control account tie-out queries (#92, #93) ───────────────────

/// Open vendor bill projected with its balance as of a cutoff date for AP aging (#93).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenBillAsOfRow {
    pub id: Uuid,
    pub bill_number: Option<String>,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub posted_on: NaiveDate,
    pub currency: String,
    pub balance_due_cents: Cents,
}

/// Loads payable bills open as of `as_of` (inclusive) for one normalized
/// 3-letter `currency`, ordered deterministically by due date.
///
/// Includes:
/// - Every `posted` bill (which covers all Rails payable statuses: `posted`,
///   `matched`, `approved`, `partially_paid`) whose accounting date
///   (`COALESCE(je.entry_date, b.issue_date)`) is on or before `as_of`, and
/// - Any `void` bill whose original journal entry was posted on or before
///   `as_of` and whose void-reversal entry is dated strictly after `as_of`,
///   preserving historical balance-sheet AP tie-out across closed-period voids.
///
/// Computes each bill's balance as of `as_of` by adding back any active
/// `bill_applications` (#88) and `debit_note_applications` (#90) dated
/// strictly after `as_of` (preserving `b.balance_due_cents` verbatim for
/// imported bills lacking application rows).
pub async fn open_bills_as_of(tx: &mut Tx, as_of: NaiveDate, currency: &str) -> anyhow::Result<Vec<OpenBillAsOfRow>> {
    let rows = sqlx::query(
        "WITH dated_bills AS (
             SELECT
                 b.id,
                 b.bill_number,
                 b.contact_id,
                 c.name AS contact_name,
                 b.issue_date,
                 b.due_date,
                 COALESCE(je.entry_date, b.issue_date) AS posted_on,
                 b.currency,
                 (
                     CASE
                         WHEN b.status = 'void' THEN b.total_cents - b.amount_paid_cents
                         ELSE b.balance_due_cents
                     END
                     + COALESCE((
                         SELECT SUM(ba.amount_cents)::bigint
                         FROM bill_applications ba
                         WHERE ba.bill_id = b.id
                           AND ba.status = 'active'
                           AND ba.applied_on > $1
                     ), 0)
                     + COALESCE((
                         SELECT SUM(dna.amount_cents)::bigint
                         FROM debit_note_applications dna
                         WHERE dna.bill_id = b.id
                           AND dna.status = 'active'
                           AND dna.applied_on > $1
                     ), 0)
                 )::bigint AS balance_due_as_of
             FROM bills b
             JOIN contacts c ON c.id = b.contact_id
             LEFT JOIN journal_entries je ON je.id = b.journal_entry_id
             LEFT JOIN journal_entries rev ON rev.id = je.reversed_by_id
             WHERE b.currency = $2
               AND (
                   (b.status = 'posted' AND COALESCE(je.entry_date, b.issue_date) <= $1)
                   OR (
                       b.status = 'void'
                       AND je.id IS NOT NULL
                       AND je.entry_date <= $1
                       AND rev.id IS NOT NULL
                       AND rev.status IN ('posted', 'reversed')
                       AND rev.entry_date > $1
                   )
               )
         )
         SELECT id, bill_number, contact_id, contact_name, issue_date, due_date,
                posted_on, currency, balance_due_as_of
         FROM dated_bills
         WHERE balance_due_as_of > 0
         ORDER BY due_date ASC, issue_date ASC, bill_number ASC NULLS LAST, id ASC",
    )
    .bind(as_of)
    .bind(currency)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .iter()
        .map(|r| OpenBillAsOfRow {
            id: r.get("id"),
            bill_number: r.get("bill_number"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            issue_date: r.get("issue_date"),
            due_date: r.get("due_date"),
            posted_on: r.get("posted_on"),
            currency: r.get("currency"),
            balance_due_cents: Cents(r.get("balance_due_as_of")),
        })
        .collect())
}

/// Current AP subledger totals used by `subledger_matches_control` (#92).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApSubledgerSummary {
    pub open_bills_balance: Cents,
    pub open_bills_count: usize,
    pub unposted_bills_balance: Cents,
    pub unposted_bills_count: usize,
}

/// Aggregates open bill balances (`balance_due_cents > 0`, excluding `void`)
/// and the subset that has never posted to the ledger (`journal_entry_id IS NULL`)
/// for AP control account tie-out (#92).
///
/// Reads open bill balances from `bills.balance_due_cents` through this single
/// store entry point so vendor payment (#88) and debit note (#90) balance
/// updates flow directly into the invariant check.
pub async fn ap_subledger_summary(tx: &mut Tx) -> anyhow::Result<ApSubledgerSummary> {
    let row = sqlx::query(
        "SELECT
             COALESCE(SUM(balance_due_cents), 0)::bigint AS open_bills_balance,
             COUNT(*)::bigint AS open_bills_count,
             COALESCE(SUM(CASE WHEN journal_entry_id IS NULL THEN balance_due_cents ELSE 0 END), 0)::bigint
                 AS unposted_bills_balance,
             COUNT(*) FILTER (WHERE journal_entry_id IS NULL)::bigint AS unposted_bills_count
         FROM bills
         WHERE status <> 'void'
           AND balance_due_cents > 0",
    )
    .fetch_one(&mut **tx)
    .await?;

    let open_count: i64 = row.get("open_bills_count");
    let unposted_count: i64 = row.get("unposted_bills_count");

    Ok(ApSubledgerSummary {
        open_bills_balance: Cents(row.get("open_bills_balance")),
        open_bills_count: usize::try_from(open_count).unwrap_or(0),
        unposted_bills_balance: Cents(row.get("unposted_bills_balance")),
        unposted_bills_count: usize::try_from(unposted_count).unwrap_or(0),
    })
}

/// Lists all non-void bills with positive `balance_due_cents` for one vendor
/// contact, ordered oldest first (`issue_date ASC, id ASC`), powering `vendor.get` (#98).
pub async fn list_open_for_contact(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<Vec<Bill>> {
    let sql = format!(
        "SELECT {BILL_COLS} \
         FROM bills \
         WHERE contact_id = $1 \
           AND status <> 'void' \
           AND balance_due_cents > 0 \
         ORDER BY issue_date ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(contact_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(bill_from_row).collect()
}

/// Returns `true` if any bill in this company carries `(external_source, external_id)`.
pub async fn exists_by_external(tx: &mut Tx, external_source: &str, external_id: &str) -> anyhow::Result<bool> {
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM bills
             WHERE external_source = $1 AND external_id = $2
         )",
    )
    .bind(external_source)
    .bind(external_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(found)
}

/// Lists every non-null `vendor_invoice_number` on non-void bills for `contact_id`
/// in this company, for duplicate-invoice detection under the vendor row lock.
pub async fn list_non_void_vendor_invoice_numbers(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT vendor_invoice_number
         FROM bills
         WHERE contact_id = $1
           AND status <> 'void'
           AND vendor_invoice_number IS NOT NULL",
    )
    .bind(contact_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("vendor_invoice_number")).collect())
}

/// Updates `metadata` and `updated_at` on a bill (allowed on posted bills by
/// `bills_guard_immutable`, used by Payvy `document_link`).
pub async fn update_metadata(
    tx: &mut Tx,
    id: Uuid,
    metadata: &Value,
    now: DateTime<Utc>,
) -> Result<Option<Bill>, WriteError> {
    let sql = format!(
        "UPDATE bills \
         SET metadata = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {BILL_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(metadata)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(bill_from_row).transpose().map_err(WriteError::Db)
}

/// Returns `true` if `contact_id` has any non-void Payvy-posted bill with a
/// positive remaining balance (`external_source = 'payvy'`, `status <> 'void'`,
/// `balance_due_cents > 0`).
pub async fn has_open_payvy_bills_for_contact(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM bills
             WHERE contact_id = $1
               AND external_source = 'payvy'
               AND status <> 'void'
               AND balance_due_cents > 0
         )",
    )
    .bind(contact_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Loads payable bills open as of `as_of` (inclusive) across all currencies,
/// using the exact same historical balance reconstruction as [`open_bills_as_of`]
/// (issue #108 exceptions queue).
pub async fn open_bills_as_of_all_currencies(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<OpenBillAsOfRow>> {
    let rows = sqlx::query(
        "WITH dated_bills AS (
             SELECT
                 b.id,
                 b.bill_number,
                 b.contact_id,
                 c.name AS contact_name,
                 b.issue_date,
                 b.due_date,
                 COALESCE(je.entry_date, b.issue_date) AS posted_on,
                 b.currency,
                 (
                     CASE
                         WHEN b.status = 'void' THEN b.total_cents - b.amount_paid_cents
                         ELSE b.balance_due_cents
                     END
                     + COALESCE((
                         SELECT SUM(ba.amount_cents)::bigint
                         FROM bill_applications ba
                         WHERE ba.bill_id = b.id
                           AND ba.status = 'active'
                           AND ba.applied_on > $1
                     ), 0)
                     + COALESCE((
                         SELECT SUM(dna.amount_cents)::bigint
                         FROM debit_note_applications dna
                         WHERE dna.bill_id = b.id
                           AND dna.status = 'active'
                           AND dna.applied_on > $1
                     ), 0)
                 )::bigint AS balance_due_as_of
             FROM bills b
             JOIN contacts c ON c.id = b.contact_id
             LEFT JOIN journal_entries je ON je.id = b.journal_entry_id
             LEFT JOIN journal_entries rev ON rev.id = je.reversed_by_id
             WHERE (
                 (b.status = 'posted' AND COALESCE(je.entry_date, b.issue_date) <= $1)
                 OR (
                     b.status = 'void'
                     AND je.id IS NOT NULL
                     AND je.entry_date <= $1
                     AND rev.id IS NOT NULL
                     AND rev.status IN ('posted', 'reversed')
                     AND rev.entry_date > $1
                 )
             )
         )
         SELECT id, bill_number, contact_id, contact_name, issue_date, due_date,
                posted_on, currency, balance_due_as_of
         FROM dated_bills
         WHERE balance_due_as_of > 0
         ORDER BY due_date ASC, issue_date ASC, bill_number ASC NULLS LAST, id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .iter()
        .map(|r| OpenBillAsOfRow {
            id: r.get("id"),
            bill_number: r.get("bill_number"),
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            issue_date: r.get("issue_date"),
            due_date: r.get("due_date"),
            posted_on: r.get("posted_on"),
            currency: r.get("currency"),
            balance_due_cents: Cents(r.get("balance_due_as_of")),
        })
        .collect())
}
