//! Customer invoices and invoice lines storage. Every query runs inside a
//! company-scoped [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invoice::{InvoiceStatus, Quantity};
use visibooks_domain::mail::InvoiceSendStatus;
use visibooks_domain::search::like_substring_pattern;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored customer invoice header row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invoice {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub invoice_number: Option<String>,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: String,
    pub default_tax_rate_id: Option<Uuid>,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<String>,
    pub journal_entry_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub payment_token: Option<String>,
    pub reminder_policy_id: Option<Uuid>,
    pub reminders_paused: bool,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_send_status: Option<InvoiceSendStatus>,
    pub last_send_error: Option<String>,
}

/// Stored invoice header paired with its contact's display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceWithContact {
    pub invoice: Invoice,
    pub contact_name: String,
}

/// Stored invoice line row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceLine {
    pub id: Uuid,
    pub invoice_id: Uuid,
    pub position: i32,
    pub description: String,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub service_id: Option<Uuid>,
    pub revenue_account_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const INVOICE_COLS: &str = "id, contact_id, invoice_number, status, issue_date, due_date, currency, \
    default_tax_rate_id, subtotal_cents, discount_cents, tax_cents, total_cents, \
    amount_paid_cents, balance_due_cents, notes, journal_entry_id, posted_at, \
    voided_at, last_sent_at, payment_token, reminder_policy_id, reminders_paused, \
    source, external_id, external_created_at, external_updated_at, created_at, updated_at, \
    last_send_status, last_send_error";

const INVOICE_COLS_ALIASED: &str = "i.id, i.contact_id, i.invoice_number, i.status, i.issue_date, i.due_date, \
    i.currency, i.default_tax_rate_id, i.subtotal_cents, i.discount_cents, i.tax_cents, i.total_cents, \
    i.amount_paid_cents, i.balance_due_cents, i.notes, i.journal_entry_id, i.posted_at, \
    i.voided_at, i.last_sent_at, i.payment_token, i.reminder_policy_id, i.reminders_paused, \
    i.source, i.external_id, i.external_created_at, i.external_updated_at, i.created_at, i.updated_at, \
    i.last_send_status, i.last_send_error";

const LINE_COLS: &str = "id, invoice_id, position, description, quantity::text AS quantity, \
    unit_price_cents, amount_cents, tax_rate_id, tax_rate_millipercent_snapshot, \
    tax_amount_cents, service_id, revenue_account_id, segment_id, \
    source, external_id, external_created_at, external_updated_at, created_at, updated_at";

fn invoice_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Invoice> {
    let raw_status: &str = r.get("status");
    let status = InvoiceStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid invoice status in db: {raw_status}"))?;
    let raw_send_status: Option<&str> = r.get("last_send_status");
    let last_send_status = raw_send_status
        .map(|s| {
            InvoiceSendStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid invoice last_send_status in db: {s}"))
        })
        .transpose()?;
    Ok(Invoice {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        invoice_number: r.get("invoice_number"),
        status,
        issue_date: r.get("issue_date"),
        due_date: r.get("due_date"),
        currency: r.get("currency"),
        default_tax_rate_id: r.get("default_tax_rate_id"),
        subtotal_cents: Cents(r.get("subtotal_cents")),
        discount_cents: Cents(r.get("discount_cents")),
        tax_cents: Cents(r.get("tax_cents")),
        total_cents: Cents(r.get("total_cents")),
        amount_paid_cents: Cents(r.get("amount_paid_cents")),
        balance_due_cents: Cents(r.get("balance_due_cents")),
        notes: r.get("notes"),
        journal_entry_id: r.get("journal_entry_id"),
        posted_at: r.get("posted_at"),
        voided_at: r.get("voided_at"),
        last_sent_at: r.get("last_sent_at"),
        payment_token: r.get("payment_token"),
        reminder_policy_id: r.get("reminder_policy_id"),
        reminders_paused: r.get("reminders_paused"),
        source: r.get("source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        last_send_status,
        last_send_error: r.get("last_send_error"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<InvoiceLine> {
    let raw_qty: String = r.get("quantity");
    let quantity: Quantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid invoice_line quantity in db ({raw_qty:?}): {e}"))?;
    Ok(InvoiceLine {
        id: r.get("id"),
        invoice_id: r.get("invoice_id"),
        position: r.get("position"),
        description: r.get("description"),
        quantity,
        unit_price_cents: Cents(r.get("unit_price_cents")),
        amount_cents: Cents(r.get("amount_cents")),
        tax_rate_id: r.get("tax_rate_id"),
        tax_rate_millipercent_snapshot: r.get("tax_rate_millipercent_snapshot"),
        tax_amount_cents: Cents(r.get("tax_amount_cents")),
        service_id: r.get("service_id"),
        revenue_account_id: r.get("revenue_account_id"),
        segment_id: r.get("segment_id"),
        source: r.get("source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateInvoiceNumber,
    DuplicateExternalId,
    DuplicatePaymentToken,
    DuplicateLineExternalId,
    ImmutableInvoice,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateInvoiceNumber => f.write_str("duplicate invoice_number for company"),
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and source"),
            WriteError::DuplicatePaymentToken => f.write_str("duplicate payment_token"),
            WriteError::DuplicateLineExternalId => f.write_str("duplicate line external_id for invoice and source"),
            WriteError::ImmutableInvoice => f.write_str("posted or void invoice cannot be modified"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some("invoices_company_number_unique") => return WriteError::DuplicateInvoiceNumber,
                Some(
                    "invoices_company_source_external_id_unique" | "invoices_company_external_id_no_source_unique",
                ) => {
                    return WriteError::DuplicateExternalId;
                }
                Some("invoices_payment_token_unique") => return WriteError::DuplicatePaymentToken,
                Some(
                    "invoice_lines_invoice_source_external_id_unique"
                    | "invoice_lines_invoice_external_id_no_source_unique",
                ) => {
                    return WriteError::DuplicateLineExternalId;
                }
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23514")
            && matches!(
                db_err.constraint(),
                Some(
                    "invoices_immutable_when_posted"
                        | "invoices_immutable_when_void"
                        | "invoice_lines_immutable_when_posted"
                )
            )
        {
            return WriteError::ImmutableInvoice;
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct InvoiceFilter<'a> {
    pub status: Option<InvoiceStatus>,
    pub contact_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub open_only: bool,
    pub without_ledger_entry: bool,
    pub query: Option<&'a str>,
    pub limit: i64,
}

pub struct NewDraftInvoice<'a> {
    pub contact_id: Uuid,
    pub invoice_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub default_tax_rate_id: Option<Uuid>,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub reminder_policy_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateDraftInvoice<'a> {
    pub contact_id: Uuid,
    pub invoice_number: Option<&'a str>,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub default_tax_rate_id: Option<Uuid>,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub reminder_policy_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct NewInvoiceLine<'a> {
    pub position: i32,
    pub description: &'a str,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_amount_cents: Cents,
    pub service_id: Option<Uuid>,
    pub revenue_account_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

/// Lists invoices for the company without filtering by contact type (vendor
/// contacts' invoices remain visible).
pub async fn list(tx: &mut Tx, filter: InvoiceFilter<'_>) -> anyhow::Result<Vec<InvoiceWithContact>> {
    let query_pattern = filter
        .query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(like_substring_pattern);
    let limit = filter.limit.clamp(1, 500);

    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE ($1::text IS NULL OR i.status = $1) \
           AND ($2::uuid IS NULL OR i.contact_id = $2) \
           AND ($3::date IS NULL OR i.issue_date >= $3) \
           AND ($4::date IS NULL OR i.issue_date <= $4) \
           AND (NOT $5::bool OR i.balance_due_cents > 0) \
           AND (NOT $6::bool OR i.journal_entry_id IS NULL) \
           AND ($7::text IS NULL OR COALESCE(i.invoice_number, '') ILIKE $7 ESCAPE '\\' OR c.name ILIKE $7 ESCAPE '\\') \
         ORDER BY i.issue_date DESC, i.created_at DESC, i.id DESC \
         LIMIT $8"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(InvoiceStatus::as_str))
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
            Ok(InvoiceWithContact {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<InvoiceWithContact>> {
    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE i.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(InvoiceWithContact {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Invoice>> {
    let sql = format!("SELECT {INVOICE_COLS} FROM invoices WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(invoice_from_row).transpose()
}

pub async fn list_lines(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<Vec<InvoiceLine>> {
    let sql = format!(
        "SELECT {LINE_COLS} \
         FROM invoice_lines \
         WHERE invoice_id = $1 \
         ORDER BY position ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(line_from_row).collect()
}

async fn insert_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    invoice_id: Uuid,
    lines: &[NewInvoiceLine<'_>],
    now: DateTime<Utc>,
) -> Result<Vec<InvoiceLine>, WriteError> {
    let sql = format!(
        "INSERT INTO invoice_lines ( \
             id, company_id, invoice_id, position, description, quantity, \
             unit_price_cents, amount_cents, tax_rate_id, tax_rate_millipercent_snapshot, \
             tax_amount_cents, service_id, revenue_account_id, segment_id, \
             source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6::numeric, $7, $8, $9, NULL, \
             $10, $11, $12, $13, $14, $15, $16, $16 \
         ) RETURNING {LINE_COLS}"
    );
    let mut inserted = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(new_id())
            .bind(company_id)
            .bind(invoice_id)
            .bind(line.position)
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_amount_cents.0)
            .bind(line.service_id)
            .bind(line.revenue_account_id)
            .bind(line.segment_id)
            .bind(line.source)
            .bind(line.external_id)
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
    new: NewDraftInvoice<'_>,
    lines: &[NewInvoiceLine<'_>],
    now: DateTime<Utc>,
) -> Result<(Invoice, Vec<InvoiceLine>), WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO invoices ( \
             id, company_id, contact_id, invoice_number, status, issue_date, due_date, \
             currency, default_tax_rate_id, subtotal_cents, discount_cents, tax_cents, \
             total_cents, amount_paid_cents, balance_due_cents, notes, reminder_policy_id, \
             source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, \
             $12, 0, $13, $14, $15, \
             $16, $17, $18, $18 \
         ) RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.contact_id)
        .bind(new.invoice_number)
        .bind(new.issue_date)
        .bind(new.due_date)
        .bind(new.currency)
        .bind(new.default_tax_rate_id)
        .bind(new.subtotal_cents.0)
        .bind(new.discount_cents.0)
        .bind(new.tax_cents.0)
        .bind(new.total_cents.0)
        .bind(new.balance_due_cents.0)
        .bind(new.notes)
        .bind(new.reminder_policy_id)
        .bind(new.source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let invoice = invoice_from_row(&row).map_err(WriteError::Db)?;
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let inserted_lines = insert_lines_conn(conn, company_id, invoice.id, lines, now).await?;
    Ok((invoice, inserted_lines))
}

pub async fn update_draft(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    upd: UpdateDraftInvoice<'_>,
    replace_lines: Option<&[NewInvoiceLine<'_>]>,
    now: DateTime<Utc>,
) -> Result<Option<(Invoice, Vec<InvoiceLine>)>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET contact_id = $2, \
             invoice_number = $3, \
             issue_date = $4, \
             due_date = $5, \
             currency = $6, \
             default_tax_rate_id = $7, \
             subtotal_cents = $8, \
             discount_cents = $9, \
             tax_cents = $10, \
             total_cents = $11, \
             balance_due_cents = $12, \
             notes = $13, \
             reminder_policy_id = $14, \
             source = $15, \
             external_id = $16, \
             updated_at = $17 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.contact_id)
        .bind(upd.invoice_number)
        .bind(upd.issue_date)
        .bind(upd.due_date)
        .bind(upd.currency)
        .bind(upd.default_tax_rate_id)
        .bind(upd.subtotal_cents.0)
        .bind(upd.discount_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_due_cents.0)
        .bind(upd.notes)
        .bind(upd.reminder_policy_id)
        .bind(upd.source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;

    let Some(row) = row else {
        return Ok(None);
    };
    let invoice = invoice_from_row(&row).map_err(WriteError::Db)?;

    let lines = match replace_lines {
        Some(new_lines) => {
            sqlx::query("DELETE FROM invoice_lines WHERE invoice_id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;
            let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
            insert_lines_conn(conn, company_id, id, new_lines, now).await?
        }
        None => list_lines(tx, id).await.map_err(WriteError::Db)?,
    };

    Ok(Some((invoice, lines)))
}

pub async fn delete_draft(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM invoices WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

// ── Rails importer support ────────────────────────────────────────────────────

pub struct ImportInvoice<'a> {
    pub contact_id: Uuid,
    pub invoice_number: Option<&'a str>,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub default_tax_rate_id: Option<Uuid>,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub journal_entry_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub voided_at: Option<DateTime<Utc>>,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub payment_token: Option<&'a str>,
    pub reminder_policy_id: Option<Uuid>,
    pub reminders_paused: bool,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportInvoiceLine<'a> {
    pub id: Uuid,
    pub position: i32,
    pub description: &'a str,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
    pub tax_rate_id: Option<Uuid>,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
    pub service_id: Option<Uuid>,
    pub revenue_account_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn header_doc_fields_equal(cur: &Invoice, imp: &ImportInvoice<'_>) -> bool {
    cur.contact_id == imp.contact_id
        && cur.invoice_number.as_deref() == imp.invoice_number
        && cur.issue_date == imp.issue_date
        && cur.due_date == imp.due_date
        && cur.currency == imp.currency
        && cur.default_tax_rate_id == imp.default_tax_rate_id
        && cur.subtotal_cents == imp.subtotal_cents
        && cur.discount_cents == imp.discount_cents
        && cur.tax_cents == imp.tax_cents
        && cur.total_cents == imp.total_cents
        && cur.notes.as_deref() == imp.notes
        && cur.posted_at == imp.posted_at
}

fn header_all_fields_equal(cur: &Invoice, imp: &ImportInvoice<'_>) -> bool {
    header_doc_fields_equal(cur, imp)
        && cur.status == imp.status
        && cur.amount_paid_cents == imp.amount_paid_cents
        && cur.balance_due_cents == imp.balance_due_cents
        && cur.journal_entry_id == imp.journal_entry_id
        && cur.voided_at == imp.voided_at
        && cur.last_sent_at == imp.last_sent_at
        && cur.payment_token.as_deref() == imp.payment_token
        && cur.reminder_policy_id == imp.reminder_policy_id
        && cur.reminders_paused == imp.reminders_paused
        && cur.source.as_deref() == imp.source
        && cur.external_id.as_deref() == imp.external_id
        && cur.external_created_at == imp.external_created_at
        && cur.external_updated_at == imp.external_updated_at
}

fn lines_equal(cur: &[InvoiceLine], imp: &[ImportInvoiceLine<'_>]) -> bool {
    if cur.len() != imp.len() {
        return false;
    }
    cur.iter().zip(imp.iter()).all(|(a, b)| {
        a.position == b.position
            && a.description == b.description
            && a.quantity == b.quantity
            && a.unit_price_cents == b.unit_price_cents
            && a.amount_cents == b.amount_cents
            && a.tax_rate_id == b.tax_rate_id
            && a.tax_rate_millipercent_snapshot == b.tax_rate_millipercent_snapshot
            && a.tax_amount_cents == b.tax_amount_cents
            && a.service_id == b.service_id
            && a.revenue_account_id == b.revenue_account_id
            && a.segment_id == b.segment_id
            && a.source.as_deref() == b.source
            && a.external_id.as_deref() == b.external_id
            && a.external_created_at == b.external_created_at
            && a.external_updated_at == b.external_updated_at
    })
}

async fn insert_import_lines_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    invoice_id: Uuid,
    lines: &[ImportInvoiceLine<'_>],
) -> Result<Vec<InvoiceLine>, WriteError> {
    let sql = format!(
        "INSERT INTO invoice_lines ( \
             id, company_id, invoice_id, position, description, quantity, \
             unit_price_cents, amount_cents, tax_rate_id, tax_rate_millipercent_snapshot, \
             tax_amount_cents, service_id, revenue_account_id, segment_id, \
             source, external_id, external_created_at, external_updated_at, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6::numeric, $7, $8, $9, $10, \
             $11, $12, $13, $14, $15, $16, $17, $18, $19, $20 \
         ) RETURNING {LINE_COLS}"
    );
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(line.id)
            .bind(company_id)
            .bind(invoice_id)
            .bind(line.position)
            .bind(line.description)
            .bind(line.quantity.to_string())
            .bind(line.unit_price_cents.0)
            .bind(line.amount_cents.0)
            .bind(line.tax_rate_id)
            .bind(line.tax_rate_millipercent_snapshot)
            .bind(line.tax_amount_cents.0)
            .bind(line.service_id)
            .bind(line.revenue_account_id)
            .bind(line.segment_id)
            .bind(line.source)
            .bind(line.external_id)
            .bind(line.external_created_at)
            .bind(line.external_updated_at)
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
    imp: &ImportInvoice<'_>,
    imp_lines: &[ImportInvoiceLine<'_>],
) -> Result<(Invoice, Vec<InvoiceLine>, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id {
        let select_sql = format!("SELECT {INVOICE_COLS} FROM invoices WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(select_sql))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_write_err)?
        {
            let cur = invoice_from_row(&row).map_err(WriteError::Db)?;
            let lines_sql =
                format!("SELECT {LINE_COLS} FROM invoice_lines WHERE invoice_id = $1 ORDER BY position ASC, id ASC");
            let cur_line_rows = sqlx::query(sqlx::AssertSqlSafe(lines_sql))
                .bind(id)
                .fetch_all(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let cur_lines: Vec<InvoiceLine> = cur_line_rows
                .iter()
                .map(line_from_row)
                .collect::<anyhow::Result<_>>()
                .map_err(WriteError::Db)?;

            if header_all_fields_equal(&cur, imp) && lines_equal(&cur_lines, imp_lines) {
                return Ok((cur, cur_lines, UpsertOutcome::Unchanged));
            }

            if cur.status == InvoiceStatus::Draft {
                // Draft: update header as draft, replace lines, then transition to target status.
                let upd_sql = format!(
                    "UPDATE invoices \
                     SET contact_id = $2, invoice_number = $3, issue_date = $4, due_date = $5, \
                         currency = $6, default_tax_rate_id = $7, subtotal_cents = $8, \
                         discount_cents = $9, tax_cents = $10, total_cents = $11, \
                         amount_paid_cents = $12, balance_due_cents = $13, notes = $14, \
                         journal_entry_id = $15, posted_at = $16, voided_at = $17, \
                         last_sent_at = $18, payment_token = $19, reminder_policy_id = $20, \
                         reminders_paused = $21, \
                         source = $22, external_id = $23, external_created_at = $24, \
                         external_updated_at = $25, updated_at = $26 \
                     WHERE id = $1 \
                     RETURNING {INVOICE_COLS}"
                );
                let _ = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                    .bind(id)
                    .bind(imp.contact_id)
                    .bind(imp.invoice_number)
                    .bind(imp.issue_date)
                    .bind(imp.due_date)
                    .bind(imp.currency)
                    .bind(imp.default_tax_rate_id)
                    .bind(imp.subtotal_cents.0)
                    .bind(imp.discount_cents.0)
                    .bind(imp.tax_cents.0)
                    .bind(imp.total_cents.0)
                    .bind(imp.amount_paid_cents.0)
                    .bind(imp.balance_due_cents.0)
                    .bind(imp.notes)
                    .bind(imp.journal_entry_id)
                    .bind(imp.posted_at)
                    .bind(imp.voided_at)
                    .bind(imp.last_sent_at)
                    .bind(imp.payment_token)
                    .bind(imp.reminder_policy_id)
                    .bind(imp.reminders_paused)
                    .bind(imp.source)
                    .bind(imp.external_id)
                    .bind(imp.external_created_at)
                    .bind(imp.external_updated_at)
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;

                sqlx::query("DELETE FROM invoice_lines WHERE invoice_id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let new_lines = insert_import_lines_conn(conn, company_id, id, imp_lines).await?;

                let status_sql =
                    format!("UPDATE invoices SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {INVOICE_COLS}");
                let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
                    .bind(id)
                    .bind(imp.status.as_str())
                    .bind(imp.updated_at)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(map_write_err)?;
                let updated = invoice_from_row(&final_row).map_err(WriteError::Db)?;
                return Ok((updated, new_lines, UpsertOutcome::Updated));
            }

            // Posted or void: lines and document fields must remain immutable.
            if !header_doc_fields_equal(&cur, imp) || !lines_equal(&cur_lines, imp_lines) {
                return Err(WriteError::ImmutableInvoice);
            }

            // Apply allowed mutable-field / posted->void updates through the trigger.
            let upd_sql = format!(
                "UPDATE invoices \
                 SET status = $2, \
                     amount_paid_cents = $3, \
                     balance_due_cents = $4, \
                     journal_entry_id = $5, \
                     voided_at = $6, \
                     last_sent_at = $7, \
                     payment_token = $8, \
                     reminder_policy_id = $9, \
                     reminders_paused = $10, \
                     source = $11, \
                     external_id = $12, \
                     external_created_at = $13, \
                     external_updated_at = $14, \
                     updated_at = $15 \
                 WHERE id = $1 \
                 RETURNING {INVOICE_COLS}"
            );
            let final_row = sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(id)
                .bind(imp.status.as_str())
                .bind(imp.amount_paid_cents.0)
                .bind(imp.balance_due_cents.0)
                .bind(imp.journal_entry_id)
                .bind(imp.voided_at)
                .bind(imp.last_sent_at)
                .bind(imp.payment_token)
                .bind(imp.reminder_policy_id)
                .bind(imp.reminders_paused)
                .bind(imp.source)
                .bind(imp.external_id)
                .bind(imp.external_created_at)
                .bind(imp.external_updated_at)
                .bind(imp.updated_at)
                .fetch_one(&mut *conn)
                .await
                .map_err(map_write_err)?;
            let updated = invoice_from_row(&final_row).map_err(WriteError::Db)?;
            return Ok((updated, cur_lines, UpsertOutcome::Updated));
        }
    }

    // Fresh insert: insert as 'draft', insert lines, then transition to target status
    // so both header and line immutability triggers are respected.
    let id = existing_id.unwrap_or_else(new_id);
    let insert_sql = format!(
        "INSERT INTO invoices ( \
             id, company_id, contact_id, invoice_number, status, issue_date, due_date, \
             currency, default_tax_rate_id, subtotal_cents, discount_cents, tax_cents, \
             total_cents, amount_paid_cents, balance_due_cents, notes, journal_entry_id, \
             posted_at, voided_at, last_sent_at, payment_token, reminder_policy_id, \
             reminders_paused, \
             source, external_id, external_created_at, external_updated_at, \
             created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, 'draft', $5, $6, \
             $7, $8, $9, $10, $11, \
             $12, $13, $14, $15, $16, \
             $17, $18, $19, $20, $21, \
             $22, \
             $23, $24, $25, $26, \
             $27, $28 \
         ) RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(imp.contact_id)
        .bind(imp.invoice_number)
        .bind(imp.issue_date)
        .bind(imp.due_date)
        .bind(imp.currency)
        .bind(imp.default_tax_rate_id)
        .bind(imp.subtotal_cents.0)
        .bind(imp.discount_cents.0)
        .bind(imp.tax_cents.0)
        .bind(imp.total_cents.0)
        .bind(imp.amount_paid_cents.0)
        .bind(imp.balance_due_cents.0)
        .bind(imp.notes)
        .bind(imp.journal_entry_id)
        .bind(imp.posted_at)
        .bind(imp.voided_at)
        .bind(imp.last_sent_at)
        .bind(imp.payment_token)
        .bind(imp.reminder_policy_id)
        .bind(imp.reminders_paused)
        .bind(imp.source)
        .bind(imp.external_id)
        .bind(imp.external_created_at)
        .bind(imp.external_updated_at)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_write_err)?;

    let mut invoice = invoice_from_row(&row).map_err(WriteError::Db)?;
    let lines = insert_import_lines_conn(conn, company_id, invoice.id, imp_lines).await?;

    if imp.status != InvoiceStatus::Draft {
        let status_sql =
            format!("UPDATE invoices SET status = $2, updated_at = $3 WHERE id = $1 RETURNING {INVOICE_COLS}");
        let final_row = sqlx::query(sqlx::AssertSqlSafe(status_sql))
            .bind(invoice.id)
            .bind(imp.status.as_str())
            .bind(imp.updated_at)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_write_err)?;
        invoice = invoice_from_row(&final_row).map_err(WriteError::Db)?;
    }

    Ok((invoice, lines, UpsertOutcome::Inserted))
}

/// Runs an invoice + lines import upsert inside a Postgres savepoint so a
/// single bad/colliding row rolls back cleanly without aborting the outer
/// transaction.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportInvoice<'_>,
    imp_lines: &[ImportInvoiceLine<'_>],
) -> Result<(Invoice, Vec<InvoiceLine>, UpsertOutcome), WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    sqlx::query("SAVEPOINT import_invoice_row")
        .execute(&mut *conn)
        .await
        .map_err(|e| WriteError::Db(e.into()))?;

    match import_upsert_conn(conn, company_id, existing_id, imp, imp_lines).await {
        Ok(val) => {
            sqlx::query("RELEASE SAVEPOINT import_invoice_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Ok(val)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT import_invoice_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            sqlx::query("RELEASE SAVEPOINT import_invoice_row")
                .execute(&mut *conn)
                .await
                .map_err(|e| WriteError::Db(e.into()))?;
            Err(err)
        }
    }
}

// ── Posting, numbering sequences, and voiding (#71) ───────────────────────────

/// Stored per-company invoice & credit-note numbering sequence row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceSequence {
    pub company_id: Uuid,
    pub prefix: String,
    pub next_number: i32,
    pub cn_prefix: String,
    pub cn_next_number: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn sequence_from_row(r: &sqlx::postgres::PgRow) -> InvoiceSequence {
    InvoiceSequence {
        company_id: r.get("company_id"),
        prefix: r.get("prefix"),
        next_number: r.get("next_number"),
        cn_prefix: r.get("cn_prefix"),
        cn_next_number: r.get("cn_next_number"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// Fetches the company's sequence row if one has been created.
pub async fn get_sequence(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<InvoiceSequence>> {
    let row = sqlx::query(
        "SELECT company_id, prefix, next_number, cn_prefix, cn_next_number, created_at, updated_at
         FROM invoice_sequences
         WHERE company_id = $1",
    )
    .bind(company_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(sequence_from_row))
}

/// Race-safely ensures the company's `invoice_sequences` row exists, locks it
/// `FOR UPDATE`, formats the next zero-padded invoice number, and increments
/// `next_number` inside the caller's transaction.
///
/// Rolling back the transaction (e.g., preview mode or a posting refusal) also
/// rolls back the increment, keeping numbering gapless.
pub async fn next_invoice_number(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> Result<String, WriteError> {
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
        "SELECT prefix, next_number
         FROM invoice_sequences
         WHERE company_id = $1
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let prefix: String = row.get("prefix");
    let current: i32 = row.get("next_number");
    let formatted = visibooks_domain::invoice::format_invoice_number(&prefix, current)
        .map_err(|e| WriteError::Db(anyhow::anyhow!(e)))?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("invoice sequence overflow")))?;

    sqlx::query(
        "UPDATE invoice_sequences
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

/// Per-line recalculated amounts and tax-rate snapshot written just before
/// transitioning a draft invoice to `posted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvoiceLinePostUpdate {
    pub id: Uuid,
    pub amount_cents: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
    pub tax_amount_cents: Cents,
}

/// Updates line amounts, tax amounts, and `tax_rate_millipercent_snapshot`
/// while the parent invoice is still `draft`.
pub async fn update_lines_for_posting(
    tx: &mut Tx,
    updates: &[InvoiceLinePostUpdate],
    now: DateTime<Utc>,
) -> Result<(), WriteError> {
    for u in updates {
        sqlx::query(
            "UPDATE invoice_lines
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

/// Fields persisted when transitioning a draft invoice to `posted`.
pub struct PostInvoiceUpdate<'a> {
    pub invoice_number: &'a str,
    pub subtotal_cents: Cents,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub balance_due_cents: Cents,
    pub journal_entry_id: Uuid,
    pub payment_token: &'a str,
}

/// Transitions a draft invoice to `posted`, assigning its number, totals,
/// journal entry link, `posted_at`, and `payment_token`.
pub async fn mark_posted(
    tx: &mut Tx,
    id: Uuid,
    upd: PostInvoiceUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET invoice_number = $2, \
             status = 'posted', \
             subtotal_cents = $3, \
             tax_cents = $4, \
             total_cents = $5, \
             balance_due_cents = $6, \
             journal_entry_id = $7, \
             posted_at = $8, \
             payment_token = $9, \
             updated_at = $8 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.invoice_number)
        .bind(upd.subtotal_cents.0)
        .bind(upd.tax_cents.0)
        .bind(upd.total_cents.0)
        .bind(upd.balance_due_cents.0)
        .bind(upd.journal_entry_id)
        .bind(now)
        .bind(upd.payment_token)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

/// Active payment and credit applications blocking `invoice.void`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveInvoiceApplications {
    pub has_payment_applications: bool,
    pub has_credit_applications: bool,
}

/// Checks whether any active payment or credit application references
/// `invoice_id`.
pub async fn active_applications(tx: &mut Tx, invoice_id: Uuid) -> anyhow::Result<ActiveInvoiceApplications> {
    let has_payment_applications: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM payment_applications
             WHERE invoice_id = $1 AND status = 'active'
         )",
    )
    .bind(invoice_id)
    .fetch_one(&mut **tx)
    .await?;
    let has_credit_applications: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM credit_note_applications
             WHERE invoice_id = $1 AND status = 'active'
         )",
    )
    .bind(invoice_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ActiveInvoiceApplications {
        has_payment_applications,
        has_credit_applications,
    })
}

/// Transitions a posted invoice to `void`, stamping `voided_at` and clearing
/// `balance_due_cents` to `0`.
pub async fn mark_void(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET status = 'void', \
             voided_at = $2, \
             balance_due_cents = 0, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

/// Complete sequence payload used by `visibooks-import-rails`.
pub struct ImportInvoiceSequence<'a> {
    pub prefix: &'a str,
    pub next_number: i32,
    pub cn_prefix: &'a str,
    pub cn_next_number: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent upsert of a company's `invoice_sequences` row for
/// `visibooks-import-rails`.
pub async fn upsert_imported_sequence(
    tx: &mut Tx,
    company_id: Uuid,
    imp: &ImportInvoiceSequence<'_>,
) -> anyhow::Result<UpsertOutcome> {
    if let Some(existing) = get_sequence(tx, company_id).await? {
        if existing.prefix == imp.prefix
            && existing.next_number == imp.next_number
            && existing.cn_prefix == imp.cn_prefix
            && existing.cn_next_number == imp.cn_next_number
        {
            return Ok(UpsertOutcome::Unchanged);
        }

        sqlx::query(
            "UPDATE invoice_sequences
             SET prefix = $2,
                 next_number = $3,
                 cn_prefix = $4,
                 cn_next_number = $5,
                 updated_at = $6
             WHERE company_id = $1",
        )
        .bind(company_id)
        .bind(imp.prefix)
        .bind(imp.next_number)
        .bind(imp.cn_prefix)
        .bind(imp.cn_next_number)
        .bind(imp.updated_at)
        .execute(&mut **tx)
        .await?;
        return Ok(UpsertOutcome::Updated);
    }

    sqlx::query(
        "INSERT INTO invoice_sequences (
             company_id, prefix, next_number, cn_prefix, cn_next_number, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(company_id)
    .bind(imp.prefix)
    .bind(imp.next_number)
    .bind(imp.cn_prefix)
    .bind(imp.cn_next_number)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut **tx)
    .await?;

    Ok(UpsertOutcome::Inserted)
}

// ── Customer payment balance updates (#74) ────────────────────────────────────

/// Locks the requested invoices in deterministic UUID order (`ORDER BY id ASC`)
/// to prevent deadlocks during concurrent payment applications or voids.
pub async fn get_many_for_update(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Invoice>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {INVOICE_COLS} FROM invoices WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(invoice_from_row).collect()
}

/// Updates only `amount_paid_cents`, `balance_due_cents`, and `updated_at` on a
/// posted invoice (never touches document totals).
pub async fn update_payment_balances(
    tx: &mut Tx,
    id: Uuid,
    amount_paid_cents: Cents,
    balance_due_cents: Cents,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET amount_paid_cents = $2, \
             balance_due_cents = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(amount_paid_cents.0)
        .bind(balance_due_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

// ── Invoice email delivery tracking (#72) ─────────────────────────────────────

/// Stamps `last_sent_at`, sets `last_send_status = 'sent'`, and clears
/// `last_send_error` on a posted invoice.
pub async fn record_email_sent(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET last_sent_at = $2, \
             last_send_status = 'sent', \
             last_send_error = NULL, \
             updated_at = $2 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

/// Records a non-sent email delivery outcome (such as `daily_cap`,
/// `no_recipients`, or `failed`) on a posted invoice without touching
/// `last_sent_at`.
pub async fn record_send_status(
    tx: &mut Tx,
    id: Uuid,
    status: InvoiceSendStatus,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET last_send_status = $2, \
             last_send_error = $3, \
             updated_at = $4 \
         WHERE id = $1 AND status = 'posted' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(status.as_str())
        .bind(error)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

/// Minimal identity resolved from an unauthenticated invoice `payment_token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicInvoiceRef {
    pub invoice_id: Uuid,
    pub company_id: Uuid,
}

/// Resolves an exact public `payment_token` to `(invoice_id, company_id)`.
///
/// Works in an unscoped transaction (`Store::begin_unscoped`) using the narrow
/// `invoices_payment_token_lookup` SELECT-only RLS policy, immediately
/// clearing the session setting before returning so no subsequent query in the
/// same transaction can see the row.
pub async fn find_company_by_payment_token(tx: &mut Tx, token: &str) -> anyhow::Result<Option<PublicInvoiceRef>> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    sqlx::query("SELECT set_config('visibooks.payment_token', $1, true)")
        .bind(trimmed)
        .execute(&mut **tx)
        .await?;

    let found: Result<Option<(Uuid, Uuid)>, sqlx::Error> = sqlx::query_as(
        "SELECT id, company_id
         FROM invoices
         WHERE payment_token = $1",
    )
    .bind(trimmed)
    .fetch_optional(&mut **tx)
    .await;

    if found.is_ok() {
        sqlx::query("SELECT set_config('visibooks.payment_token', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(found?.map(|(invoice_id, company_id)| PublicInvoiceRef { invoice_id, company_id }))
}

// ── Bank deposit invoice matching (#76) ───────────────────────────────────────

/// Lists all open (`status = 'posted'`, `balance_due_cents > 0`) customer
/// invoices matching `currency` (case-insensitive) and optionally narrowed to
/// `contact_id`, ordered deterministically by `(due_date ASC, id ASC)`.
pub async fn list_open_posted_for_matching(
    tx: &mut Tx,
    currency: &str,
    contact_id: Option<Uuid>,
) -> anyhow::Result<Vec<InvoiceWithContact>> {
    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE i.status = 'posted' \
           AND i.balance_due_cents > 0 \
           AND UPPER(i.currency) = UPPER($1) \
           AND ($2::uuid IS NULL OR i.contact_id = $2) \
         ORDER BY i.due_date ASC, i.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(currency)
        .bind(contact_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(InvoiceWithContact {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
            })
        })
        .collect()
}

// ── Invoice reminder controls (#79) ───────────────────────────────────────────

/// Updates `reminders_paused` on a draft or posted invoice (void invoices are
/// rejected by `invoices_guard_immutable`).
pub async fn set_reminders_paused(
    tx: &mut Tx,
    id: Uuid,
    paused: bool,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET reminders_paused = $2, \
             updated_at = $3 \
         WHERE id = $1 AND status IN ('draft', 'posted') \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(paused)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

/// Updates `reminder_policy_id` on a draft or posted invoice (void invoices
/// are rejected by `invoices_guard_immutable`).
pub async fn set_reminder_policy(
    tx: &mut Tx,
    id: Uuid,
    reminder_policy_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET reminder_policy_id = $2, \
             updated_at = $3 \
         WHERE id = $1 AND status IN ('draft', 'posted') \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(reminder_policy_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}

// ── Public v1 API pagination, external lookup & single-line helpers (#84) ─────

/// Stored invoice header paired with its contact's display name and external id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceWithContactExt {
    pub invoice: Invoice,
    pub contact_name: String,
    pub contact_external_id: Option<String>,
}

/// Filter parameters for cursor-paged v1 invoice lists.
#[derive(Debug, Default)]
pub struct InvoicePageFilter<'a> {
    pub status: Option<InvoiceStatus>,
    pub contact_id: Option<Uuid>,
    pub invoice_number: Option<&'a str>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub query: Option<&'a str>,
}

/// Lists one cursor page of invoices ordered strictly by `id ASC`. Fetches up
/// to `limit + 1` rows so the caller can determine `has_more`.
pub async fn list_page_by_id(
    tx: &mut Tx,
    filter: InvoicePageFilter<'_>,
    after: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<InvoiceWithContactExt>> {
    let invoice_number = filter.invoice_number.map(str::trim).filter(|s| !s.is_empty());
    let query_pattern = filter
        .query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like_substring_pattern);
    let fetch_limit = limit.clamp(1, 100) + 1;

    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE ($1::text IS NULL OR i.status = $1) \
           AND ($2::uuid IS NULL OR i.contact_id = $2) \
           AND ($3::text IS NULL OR i.invoice_number = $3) \
           AND ($4::date IS NULL OR i.issue_date >= $4) \
           AND ($5::date IS NULL OR i.issue_date <= $5) \
           AND ($6::text IS NULL OR COALESCE(i.invoice_number, '') ILIKE $6 ESCAPE '\\' OR c.name ILIKE $6 ESCAPE '\\') \
           AND ($7::uuid IS NULL OR i.id > $7) \
         ORDER BY i.id ASC \
         LIMIT $8"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(InvoiceStatus::as_str))
        .bind(filter.contact_id)
        .bind(invoice_number)
        .bind(filter.from)
        .bind(filter.to)
        .bind(query_pattern)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            Ok(InvoiceWithContactExt {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .collect()
}

pub async fn get_by_id_with_contact_ext(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<InvoiceWithContactExt>> {
    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE i.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(InvoiceWithContactExt {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .transpose()
}

pub async fn get_by_external_id_with_contact_ext(
    tx: &mut Tx,
    external_id: &str,
) -> anyhow::Result<Option<InvoiceWithContactExt>> {
    let sql = format!(
        "SELECT {INVOICE_COLS_ALIASED}, c.name AS contact_name, c.external_id AS contact_external_id \
         FROM invoices i \
         JOIN contacts c ON c.id = i.contact_id \
         WHERE i.external_id = $1 \
         ORDER BY i.id ASC \
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref()
        .map(|r| {
            Ok(InvoiceWithContactExt {
                invoice: invoice_from_row(r)?,
                contact_name: r.get("contact_name"),
                contact_external_id: r.get("contact_external_id"),
            })
        })
        .transpose()
}

pub async fn get_line_by_id(tx: &mut Tx, invoice_id: Uuid, line_id: Uuid) -> anyhow::Result<Option<InvoiceLine>> {
    let sql = format!(
        "SELECT {LINE_COLS} \
         FROM invoice_lines \
         WHERE invoice_id = $1 AND id = $2"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .bind(line_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(line_from_row).transpose()
}

pub async fn insert_single_line(
    tx: &mut Tx,
    company_id: Uuid,
    invoice_id: Uuid,
    line: &NewInvoiceLine<'_>,
    now: DateTime<Utc>,
) -> Result<InvoiceLine, WriteError> {
    let conn = tx.acquire().await.map_err(|e| WriteError::Db(e.into()))?;
    let mut inserted = insert_lines_conn(conn, company_id, invoice_id, std::slice::from_ref(line), now).await?;
    Ok(inserted.pop().expect("inserted single invoice line"))
}

pub async fn update_single_line(
    tx: &mut Tx,
    invoice_id: Uuid,
    line_id: Uuid,
    line: &NewInvoiceLine<'_>,
    now: DateTime<Utc>,
) -> Result<Option<InvoiceLine>, WriteError> {
    let sql = format!(
        "UPDATE invoice_lines \
         SET position = $3, \
             description = $4, \
             quantity = $5::numeric, \
             unit_price_cents = $6, \
             amount_cents = $7, \
             tax_rate_id = $8, \
             tax_amount_cents = $9, \
             service_id = $10, \
             revenue_account_id = $11, \
             segment_id = $12, \
             source = $13, \
             external_id = $14, \
             updated_at = $15 \
         WHERE invoice_id = $1 AND id = $2 \
         RETURNING {LINE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .bind(line_id)
        .bind(line.position)
        .bind(line.description)
        .bind(line.quantity.to_string())
        .bind(line.unit_price_cents.0)
        .bind(line.amount_cents.0)
        .bind(line.tax_rate_id)
        .bind(line.tax_amount_cents.0)
        .bind(line.service_id)
        .bind(line.revenue_account_id)
        .bind(line.segment_id)
        .bind(line.source)
        .bind(line.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(line_from_row).transpose().map_err(WriteError::Db)
}

pub async fn delete_single_line(tx: &mut Tx, invoice_id: Uuid, line_id: Uuid) -> Result<bool, WriteError> {
    let res = sqlx::query("DELETE FROM invoice_lines WHERE invoice_id = $1 AND id = $2")
        .bind(invoice_id)
        .bind(line_id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(res.rows_affected() > 0)
}

pub async fn update_draft_totals(
    tx: &mut Tx,
    invoice_id: Uuid,
    subtotal_cents: Cents,
    tax_cents: Cents,
    total_cents: Cents,
    balance_due_cents: Cents,
    now: DateTime<Utc>,
) -> Result<Option<Invoice>, WriteError> {
    let sql = format!(
        "UPDATE invoices \
         SET subtotal_cents = $2, \
             tax_cents = $3, \
             total_cents = $4, \
             balance_due_cents = $5, \
             updated_at = $6 \
         WHERE id = $1 AND status = 'draft' \
         RETURNING {INVOICE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(invoice_id)
        .bind(subtotal_cents.0)
        .bind(tax_cents.0)
        .bind(total_cents.0)
        .bind(balance_due_cents.0)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(invoice_from_row).transpose().map_err(WriteError::Db)
}
