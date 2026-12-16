//! Contacts storage (shared customer and vendor records). Every query runs
//! inside a company-scoped [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::contact::ContactType;
use visibooks_domain::ledger::{EntryStatus, Side};
use visibooks_domain::search::like_substring_pattern;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored contact row. Intentionally does not implement `Serialize` so callers
/// must construct explicit list/detail projections and cannot accidentally emit
/// raw `tax_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub id: Uuid,
    pub name: String,
    pub contact_type: ContactType,
    pub email: Option<String>,
    pub email_recipients: Vec<String>,
    pub phone: Option<String>,
    pub billing_address: Value,
    pub tax_id: Option<String>,
    pub is_1099_eligible: bool,
    pub default_expense_account_id: Option<Uuid>,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SELECT_COLS: &str = "id, name, contact_type, email, email_recipients, phone, \
     billing_address, tax_id, is_1099_eligible, default_expense_account_id, \
     source, external_id, archived_at, created_at, updated_at";

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Contact> {
    let raw_type: &str = r.get("contact_type");
    let contact_type =
        ContactType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid contact_type in db: {raw_type}"))?;

    Ok(Contact {
        id: r.get("id"),
        name: r.get("name"),
        contact_type,
        email: r.get("email"),
        email_recipients: r.get("email_recipients"),
        phone: r.get("phone"),
        billing_address: r.get("billing_address"),
        tax_id: r.get("tax_id"),
        is_1099_eligible: r.get("is_1099_eligible"),
        default_expense_account_id: r.get("default_expense_account_id"),
        source: r.get("source"),
        external_id: r.get("external_id"),
        archived_at: r.get("archived_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateExternalId,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and source"),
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
            Some("contacts_company_source_external_id_unique" | "contacts_company_external_id_no_source_unique")
        )
    {
        return WriteError::DuplicateExternalId;
    }
    WriteError::Db(e.into())
}

#[derive(Debug)]
pub enum DeleteError {
    InUse,
    Db(anyhow::Error),
}

impl fmt::Display for DeleteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeleteError::InUse => f.write_str("contact is referenced by existing records"),
            DeleteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for DeleteError {}

#[derive(Debug, Default)]
pub struct ContactFilter<'a> {
    pub contact_type: Option<ContactType>,
    pub include_archived: bool,
    pub query: Option<&'a str>,
}

pub struct NewContact<'a> {
    pub name: &'a str,
    pub contact_type: ContactType,
    pub email: Option<&'a str>,
    pub email_recipients: &'a [String],
    pub phone: Option<&'a str>,
    pub billing_address: &'a Value,
    pub tax_id: Option<&'a str>,
    pub is_1099_eligible: bool,
    pub default_expense_account_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateContact<'a> {
    pub name: &'a str,
    pub contact_type: ContactType,
    pub email: Option<&'a str>,
    pub email_recipients: &'a [String],
    pub phone: Option<&'a str>,
    pub billing_address: &'a Value,
    pub tax_id: Option<&'a str>,
    pub is_1099_eligible: bool,
    pub default_expense_account_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct ImportContact<'a> {
    pub name: &'a str,
    pub contact_type: ContactType,
    pub email: Option<&'a str>,
    pub email_recipients: &'a [String],
    pub phone: Option<&'a str>,
    pub billing_address: &'a Value,
    pub tax_id: Option<&'a str>,
    pub is_1099_eligible: bool,
    pub default_expense_account_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One posted/reversed journal line tagged to a contact (either on the line
/// itself or inherited from its parent entry when the line has no override).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContactJournalLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub entry_memo: Option<String>,
    pub line_memo: Option<String>,
    pub side: Side,
    pub amount: Cents,
    pub status: EntryStatus,
    pub posted_at: Option<DateTime<Utc>>,
}

/// Lists contacts in the current company ordered case-insensitively by name.
pub async fn list(tx: &mut Tx, filter: ContactFilter<'_>) -> anyhow::Result<Vec<Contact>> {
    let pattern = filter
        .query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like_substring_pattern);

    let sql = format!(
        "SELECT {SELECT_COLS} FROM contacts \
         WHERE ($1::text IS NULL OR contact_type = $1) \
           AND ($2::boolean OR archived_at IS NULL) \
           AND ($3::text IS NULL OR name ILIKE $3 ESCAPE '\\' OR email ILIKE $3 ESCAPE '\\') \
         ORDER BY lower(name) ASC, name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.contact_type.map(ContactType::as_str))
        .bind(filter.include_archived)
        .bind(pattern)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Contact>> {
    get_by_id_on(tx, id).await
}

async fn get_by_id_on(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<Contact>> {
    let sql = format!("SELECT {SELECT_COLS} FROM contacts WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get_many_by_ids(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Contact>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {SELECT_COLS} FROM contacts WHERE id = ANY($1)");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewContact<'_>,
    now: DateTime<Utc>,
) -> Result<Contact, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO contacts ( \
             id, company_id, name, contact_type, email, email_recipients, phone, \
             billing_address, tax_id, is_1099_eligible, default_expense_account_id, \
             source, external_id, archived_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NULL, $14, $14 \
         ) RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.name)
        .bind(new.contact_type.as_str())
        .bind(new.email)
        .bind(new.email_recipients)
        .bind(new.phone)
        .bind(new.billing_address)
        .bind(new.tax_id)
        .bind(new.is_1099_eligible)
        .bind(new.default_expense_account_id)
        .bind(new.source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    from_row(&row).map_err(WriteError::Db)
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateContact<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Contact>, WriteError> {
    let sql = format!(
        "UPDATE contacts \
         SET name = $2, contact_type = $3, email = $4, email_recipients = $5, \
             phone = $6, billing_address = $7, tax_id = $8, is_1099_eligible = $9, \
             default_expense_account_id = $10, source = $11, external_id = $12, \
             updated_at = $13 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.name)
        .bind(upd.contact_type.as_str())
        .bind(upd.email)
        .bind(upd.email_recipients)
        .bind(upd.phone)
        .bind(upd.billing_address)
        .bind(upd.tax_id)
        .bind(upd.is_1099_eligible)
        .bind(upd.default_expense_account_id)
        .bind(upd.source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(from_row).transpose().map_err(WriteError::Db)
}

pub async fn set_archived(
    tx: &mut Tx,
    id: Uuid,
    archived_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Contact>> {
    let sql = format!(
        "UPDATE contacts \
         SET archived_at = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(archived_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// True if any journal entry, journal line, or recurring entry line references
/// this contact.
pub async fn is_in_use(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT ( \
             EXISTS (SELECT 1 FROM journal_entries WHERE contact_id = $1) \
             OR EXISTS (SELECT 1 FROM journal_lines WHERE contact_id = $1) \
             OR EXISTS (SELECT 1 FROM recurring_entry_lines WHERE contact_id = $1) \
         ) AS in_use",
    )
    .bind(contact_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("in_use"))
}

/// Permanently deletes a contact inside a savepoint so any foreign-key
/// restriction from referencing tables maps cleanly to [`DeleteError::InUse`]
/// without poisoning the enclosing transaction.
pub async fn delete(tx: &mut Tx, id: Uuid) -> Result<bool, DeleteError> {
    let mut sp = tx.begin().await.map_err(|e| DeleteError::Db(e.into()))?;
    let res = sqlx::query("DELETE FROM contacts WHERE id = $1")
        .bind(id)
        .execute(&mut *sp)
        .await;
    match res {
        Ok(done) => {
            sp.commit().await.map_err(|e| DeleteError::Db(e.into()))?;
            Ok(done.rows_affected() > 0)
        }
        Err(e) => {
            sp.rollback().await.ok();
            if let sqlx::Error::Database(ref db_err) = e
                && db_err.code().as_deref() == Some("23503")
            {
                return Err(DeleteError::InUse);
            }
            Err(DeleteError::Db(e.into()))
        }
    }
}

/// Returns all posted and reversed journal lines attributed to `contact_id`
/// (`COALESCE(jl.contact_id, je.contact_id) = contact_id`), newest first.
pub async fn posted_lines_for_contact(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<Vec<ContactJournalLine>> {
    let rows = sqlx::query(
        "SELECT
             jl.id, jl.journal_entry_id, je.entry_date,
             jl.account_id, a.number AS account_number, a.name AS account_name, a.account_type,
             je.memo AS entry_memo, jl.memo AS line_memo,
             jl.side, jl.amount_cents, je.status, je.posted_at
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         JOIN accounts a ON a.id = jl.account_id
         WHERE COALESCE(jl.contact_id, je.contact_id) = $1
           AND je.status IN ('posted', 'reversed')
         ORDER BY je.entry_date DESC, je.created_at DESC, jl.position ASC, jl.id DESC",
    )
    .bind(contact_id)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_acct_type: &str = r.get("account_type");
            let account_type = AccountType::parse(raw_acct_type)
                .ok_or_else(|| anyhow::anyhow!("invalid account_type in db: {raw_acct_type}"))?;
            let raw_side: &str = r.get("side");
            let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
            let raw_status: &str = r.get("status");
            let status =
                EntryStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid status in db: {raw_status}"))?;
            Ok(ContactJournalLine {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                entry_date: r.get("entry_date"),
                account_id: r.get("account_id"),
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                account_type,
                entry_memo: r.get("entry_memo"),
                line_memo: r.get("line_memo"),
                side,
                amount: Cents(r.get("amount_cents")),
                status,
                posted_at: r.get("posted_at"),
            })
        })
        .collect()
}

/// Idempotently upserts an imported contact inside a Postgres savepoint so a
/// unique-constraint failure rolls back only this row without poisoning the
/// enclosing import transaction.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportContact<'_>,
) -> Result<(Contact, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id
        && let Some(current) = get_by_id_on(&mut sp, id).await.map_err(WriteError::Db)?
    {
        let unchanged = current.name == input.name
            && current.contact_type == input.contact_type
            && current.email.as_deref() == input.email
            && current.email_recipients == input.email_recipients
            && current.phone.as_deref() == input.phone
            && current.billing_address == *input.billing_address
            && current.tax_id.as_deref() == input.tax_id
            && current.is_1099_eligible == input.is_1099_eligible
            && current.default_expense_account_id == input.default_expense_account_id
            && current.source.as_deref() == input.source
            && current.external_id.as_deref() == input.external_id
            && current.archived_at == input.archived_at;
        if unchanged {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((current, UpsertOutcome::Unchanged));
        }

        let sql = format!(
            "UPDATE contacts \
             SET name = $2, contact_type = $3, email = $4, email_recipients = $5, \
                 phone = $6, billing_address = $7, tax_id = $8, is_1099_eligible = $9, \
                 default_expense_account_id = $10, source = $11, external_id = $12, \
                 archived_at = $13, updated_at = $14 \
             WHERE id = $1 \
             RETURNING {SELECT_COLS}"
        );
        let res = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(input.name)
            .bind(input.contact_type.as_str())
            .bind(input.email)
            .bind(input.email_recipients)
            .bind(input.phone)
            .bind(input.billing_address)
            .bind(input.tax_id)
            .bind(input.is_1099_eligible)
            .bind(input.default_expense_account_id)
            .bind(input.source)
            .bind(input.external_id)
            .bind(input.archived_at)
            .bind(input.updated_at)
            .fetch_one(&mut *sp)
            .await;
        match res {
            Ok(row) => {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                let contact = from_row(&row).map_err(WriteError::Db)?;
                return Ok((contact, UpsertOutcome::Updated));
            }
            Err(e) => {
                sp.rollback().await.ok();
                return Err(map_write_err(e));
            }
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let sql = format!(
        "INSERT INTO contacts ( \
             id, company_id, name, contact_type, email, email_recipients, phone, \
             billing_address, tax_id, is_1099_eligible, default_expense_account_id, \
             source, external_id, archived_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16 \
         ) RETURNING {SELECT_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.name)
        .bind(input.contact_type.as_str())
        .bind(input.email)
        .bind(input.email_recipients)
        .bind(input.phone)
        .bind(input.billing_address)
        .bind(input.tax_id)
        .bind(input.is_1099_eligible)
        .bind(input.default_expense_account_id)
        .bind(input.source)
        .bind(input.external_id)
        .bind(input.archived_at)
        .bind(input.created_at)
        .bind(input.updated_at)
        .fetch_one(&mut *sp)
        .await;
    match res {
        Ok(row) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            let contact = from_row(&row).map_err(WriteError::Db)?;
            Ok((contact, UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}
