//! Contacts storage (shared customer and vendor records). Every query runs
//! inside a company-scoped [`Tx`] protected by forced row-level security.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::ap_ownership::ApOwner;
use visibooks_domain::contact::{self, ContactType, MergeProfile};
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
    pub ap_owner: ApOwner,
}

const SELECT_COLS: &str = "id, name, contact_type, email, email_recipients, phone, \
     billing_address, tax_id, is_1099_eligible, default_expense_account_id, \
     source, external_id, archived_at, created_at, updated_at, ap_owner";

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Contact> {
    let raw_type: &str = r.get("contact_type");
    let contact_type =
        ContactType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid contact_type in db: {raw_type}"))?;
    let raw_ap_owner: &str = r.get("ap_owner");
    let ap_owner =
        ApOwner::parse(raw_ap_owner).ok_or_else(|| anyhow::anyhow!("invalid ap_owner in db: {raw_ap_owner}"))?;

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
        ap_owner,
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
    pub ap_owner: ApOwner,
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

/// How a referencing table resolves unique-key collisions when reassigning rows
/// from a merged contact to the survivor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeCollisionStrategy {
    /// Every referencing row can be reassigned directly.
    ReassignAll,
    /// At most one row per contact: if the survivor already has a row, drop the
    /// merged contact's row rather than violating a unique constraint.
    OnePerContact,
    /// Unique on any listed non-null column per contact: drop merged rows whose
    /// value collides with an existing row on the survivor before reassigning.
    DropOnUniqueColumns(&'static [&'static str]),
}

/// One table/column referencing `contacts(id)` that must be reassigned during
/// `contact.merge`.
///
/// Adding a future contact-referencing table is one line in
/// [`CONTACT_REFERENCES`]. The schema guard test
/// `every_contact_reference_is_handled_by_merge` fails if a migration adds a
/// `contact_id` / `*_contact_id` column or FK to `contacts` missing here.
///
/// Why `journal_entries.contact_id` and `journal_lines.contact_id` are exempt
/// from the closed-period rule that `journal.set_contact` enforces:
/// merging duplicate contact records for the same real-world party only
/// re-points foreign keys from the duplicate contact to the survivor — it
/// never changes debit/credit amounts, accounts, dates, or balances, so
/// closed-period financial statements remain unchanged. To keep the exception
/// explicit and auditable, [`move_references`] counts how many closed-period
/// journal entries and lines are reassigned and reports them in
/// [`MoveSummary::closed_period_moves`] (shown in `contact.merge` preview and
/// recorded on the `contact.merged` audit event).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContactReference {
    pub table: &'static str,
    pub column: &'static str,
    pub has_updated_at: bool,
    pub collision: MergeCollisionStrategy,
}

pub const CONTACT_REFERENCES: &[ContactReference] = &[
    ContactReference {
        table: "journal_entries",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "journal_lines",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "imported_transactions",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "recurring_entry_lines",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "invoices",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "fixed_assets",
        column: "vendor_contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "categorization_rules",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "merchant_mappings",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "fixed_asset_events",
        column: "vendor_contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "tax_documents",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "bills",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "payments",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "vendor_payments",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "receipt_documents",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "credit_notes",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "debit_notes",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "billing_plans",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
    ContactReference {
        table: "contact_sender_addresses",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::DropOnUniqueColumns(&["address"]),
    },
    ContactReference {
        table: "email_ingest_routes",
        column: "contact_id",
        has_updated_at: true,
        collision: MergeCollisionStrategy::ReassignAll,
    },
];

/// How a search query matched a contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactMatch {
    Literal,
    Fuzzy,
}

/// Counts of journal entries and journal lines in closed periods reassigned
/// during `contact.merge`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClosedPeriodMoves {
    pub journal_entries: u64,
    pub journal_lines: u64,
}

/// Counts of rows moved or dropped per referencing table during `contact.merge`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MoveSummary {
    pub moves: BTreeMap<&'static str, u64>,
    pub dropped_as_duplicate: BTreeMap<&'static str, u64>,
    pub closed_period_moves: ClosedPeriodMoves,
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

/// Searches contacts by literal substring on name/email plus fuzzy squashed-name
/// containment (when the squashed query has length >= 4), returning literal
/// matches first and fuzzy matches second.
pub async fn search(tx: &mut Tx, filter: ContactFilter<'_>) -> anyhow::Result<Vec<(Contact, ContactMatch)>> {
    let trimmed = filter.query.map(str::trim).filter(|s| !s.is_empty());
    let literal = list(
        tx,
        ContactFilter {
            contact_type: filter.contact_type,
            include_archived: filter.include_archived,
            query: trimmed,
        },
    )
    .await?;

    let Some(q) = trimmed else {
        return Ok(literal.into_iter().map(|c| (c, ContactMatch::Literal)).collect());
    };

    let squashed_q = contact::squash_contact_name(q);
    if squashed_q.chars().count() < contact::MIN_SQUASH_EXACT_LEN {
        return Ok(literal.into_iter().map(|c| (c, ContactMatch::Literal)).collect());
    }

    let literal_ids: HashSet<Uuid> = literal.iter().map(|c| c.id).collect();
    let all_in_scope = list(
        tx,
        ContactFilter {
            contact_type: filter.contact_type,
            include_archived: filter.include_archived,
            query: None,
        },
    )
    .await?;

    let mut out: Vec<(Contact, ContactMatch)> = literal.into_iter().map(|c| (c, ContactMatch::Literal)).collect();
    for c in all_in_scope {
        if !literal_ids.contains(&c.id) && contact::matches_fuzzy_query(&c.name, &squashed_q) {
            out.push((c, ContactMatch::Fuzzy));
        }
    }
    Ok(out)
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

/// Locks the requested contacts in deterministic UUID order to prevent
/// deadlocks between concurrent merges.
pub async fn get_many_for_update(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Contact>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {SELECT_COLS} FROM contacts WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE");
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

/// True if any table in [`CONTACT_REFERENCES`] references this contact.
pub async fn is_in_use(tx: &mut Tx, contact_id: Uuid) -> anyhow::Result<bool> {
    if CONTACT_REFERENCES.is_empty() {
        return Ok(false);
    }
    let checks: Vec<String> = CONTACT_REFERENCES
        .iter()
        .map(|r| format!("EXISTS (SELECT 1 FROM {} WHERE {} = $1)", r.table, r.column))
        .collect();
    let sql = format!("SELECT ({}) AS in_use", checks.join(" OR "));
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(contact_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("in_use"))
}

/// Counts referencing rows per table in [`CONTACT_REFERENCES`] for each contact id.
pub async fn reference_counts_for_contacts(
    tx: &mut Tx,
    contact_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, BTreeMap<&'static str, u64>>> {
    let mut out: HashMap<Uuid, BTreeMap<&'static str, u64>> = HashMap::with_capacity(contact_ids.len());
    if contact_ids.is_empty() {
        return Ok(out);
    }
    for &id in contact_ids {
        let mut counts = BTreeMap::new();
        for r in CONTACT_REFERENCES {
            counts.entry(r.table).or_insert(0);
        }
        out.insert(id, counts);
    }

    for r in CONTACT_REFERENCES {
        let sql = format!(
            "SELECT {col} AS contact_id, COUNT(*)::bigint AS n \
             FROM {table} \
             WHERE {col} = ANY($1) \
             GROUP BY {col}",
            table = r.table,
            col = r.column,
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(contact_ids)
            .fetch_all(&mut **tx)
            .await?;
        for row in rows {
            let cid: Uuid = row.get("contact_id");
            let count: i64 = row.get("n");
            if let Some(entry) = out.get_mut(&cid) {
                *entry.entry(r.table).or_insert(0) += u64::try_from(count).unwrap_or(0);
            }
        }
    }

    Ok(out)
}

/// Reassigns every referencing row in [`CONTACT_REFERENCES`] from `merged_id` to
/// `survivor_id`, dropping unique-key collisions when configured.
///
/// Also records how many `journal_entries` and `journal_lines` in closed
/// periods were reassigned in [`MoveSummary::closed_period_moves`].
pub async fn move_references(
    tx: &mut Tx,
    survivor_id: Uuid,
    merged_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<MoveSummary> {
    let closed_row = sqlx::query(
        "SELECT
             (SELECT COUNT(*)::bigint
              FROM journal_entries je
              JOIN periods p ON p.id = je.period_id
              WHERE je.contact_id = $1
                AND p.status <> 'open') AS closed_journal_entries,
             (SELECT COUNT(*)::bigint
              FROM journal_lines jl
              JOIN journal_entries je ON je.id = jl.journal_entry_id
              JOIN periods p ON p.id = je.period_id
              WHERE jl.contact_id = $1
                AND p.status <> 'open') AS closed_journal_lines",
    )
    .bind(merged_id)
    .fetch_one(&mut **tx)
    .await?;

    let closed_entries: i64 = closed_row.get("closed_journal_entries");
    let closed_lines: i64 = closed_row.get("closed_journal_lines");

    let mut summary = MoveSummary {
        closed_period_moves: ClosedPeriodMoves {
            journal_entries: u64::try_from(closed_entries).unwrap_or(0),
            journal_lines: u64::try_from(closed_lines).unwrap_or(0),
        },
        ..MoveSummary::default()
    };

    for r in CONTACT_REFERENCES {
        let mut dropped = 0u64;
        let mut skip_update = false;

        match r.collision {
            MergeCollisionStrategy::ReassignAll => {}
            MergeCollisionStrategy::OnePerContact => {
                let exists_sql = format!(
                    "SELECT EXISTS (SELECT 1 FROM {table} WHERE {col} = $1) AS has_row",
                    table = r.table,
                    col = r.column,
                );
                let survivor_has: bool = sqlx::query(sqlx::AssertSqlSafe(exists_sql))
                    .bind(survivor_id)
                    .fetch_one(&mut **tx)
                    .await?
                    .get("has_row");
                if survivor_has {
                    let del_sql = format!("DELETE FROM {table} WHERE {col} = $1", table = r.table, col = r.column);
                    dropped = sqlx::query(sqlx::AssertSqlSafe(del_sql))
                        .bind(merged_id)
                        .execute(&mut **tx)
                        .await?
                        .rows_affected();
                    skip_update = true;
                }
            }
            MergeCollisionStrategy::DropOnUniqueColumns(cols) if !cols.is_empty() => {
                let preds: Vec<String> = cols
                    .iter()
                    .map(|k| format!("(m.{k} IS NOT NULL AND s.{k} = m.{k})"))
                    .collect();
                let del_sql = format!(
                    "DELETE FROM {table} m \
                     WHERE m.{col} = $2 \
                       AND EXISTS ( \
                           SELECT 1 FROM {table} s \
                           WHERE s.{col} = $1 AND ({preds}) \
                       )",
                    table = r.table,
                    col = r.column,
                    preds = preds.join(" OR "),
                );
                dropped = sqlx::query(sqlx::AssertSqlSafe(del_sql))
                    .bind(survivor_id)
                    .bind(merged_id)
                    .execute(&mut **tx)
                    .await?
                    .rows_affected();
            }
            MergeCollisionStrategy::DropOnUniqueColumns(_) => {}
        }

        let moved = if skip_update {
            0
        } else if r.has_updated_at {
            let upd_sql = format!(
                "UPDATE {table} SET {col} = $1, updated_at = $3 WHERE {col} = $2",
                table = r.table,
                col = r.column,
            );
            sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(survivor_id)
                .bind(merged_id)
                .bind(now)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        } else {
            let upd_sql = format!(
                "UPDATE {table} SET {col} = $1 WHERE {col} = $2",
                table = r.table,
                col = r.column,
            );
            sqlx::query(sqlx::AssertSqlSafe(upd_sql))
                .bind(survivor_id)
                .bind(merged_id)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        };

        if moved > 0 {
            *summary.moves.entry(r.table).or_insert(0) += moved;
        }
        if dropped > 0 {
            *summary.dropped_as_duplicate.entry(r.table).or_insert(0) += dropped;
        }
    }

    Ok(summary)
}

/// Applies the filled profile fields to the surviving contact during `contact.merge`.
pub async fn apply_merge_fields(
    tx: &mut Tx,
    survivor_id: Uuid,
    profile: &MergeProfile,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Contact>> {
    let sql = format!(
        "UPDATE contacts \
         SET email = $2, phone = $3, tax_id = $4, default_expense_account_id = $5, \
             billing_address = $6, is_1099_eligible = $7, updated_at = $8 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(survivor_id)
        .bind(profile.email.as_deref())
        .bind(profile.phone.as_deref())
        .bind(profile.tax_id.as_deref())
        .bind(profile.default_expense_account_id)
        .bind(&profile.billing_address)
        .bind(profile.is_1099_eligible)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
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
            && current.archived_at == input.archived_at
            && current.ap_owner == input.ap_owner;
        if unchanged {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((current, UpsertOutcome::Unchanged));
        }

        let sql = format!(
            "UPDATE contacts \
             SET name = $2, contact_type = $3, email = $4, email_recipients = $5, \
                 phone = $6, billing_address = $7, tax_id = $8, is_1099_eligible = $9, \
                 default_expense_account_id = $10, source = $11, external_id = $12, \
                 archived_at = $13, updated_at = $14, ap_owner = $15 \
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
            .bind(input.ap_owner.as_str())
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
             source, external_id, archived_at, created_at, updated_at, ap_owner \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17 \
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
        .bind(input.ap_owner.as_str())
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

/// Fetches a contact locked `FOR UPDATE` in the current company (used to
/// serialize same-vendor duplicate-invoice checks).
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Contact>> {
    let sql = format!("SELECT {SELECT_COLS} FROM contacts WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Lists one cursor page of contacts ordered strictly by `id ASC` (including
/// archived contacts) for adapter catalog syncs. Fetches up to `limit + 1` rows
/// so the caller can determine `has_more`.
pub async fn list_page_by_id(
    tx: &mut Tx,
    contact_type: Option<ContactType>,
    email: Option<&str>,
    query: Option<&str>,
    after: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<Contact>> {
    let query_pattern = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(like_substring_pattern);
    let email_filter = email.map(str::trim).filter(|e| !e.is_empty());
    let fetch_limit = limit.clamp(1, 100) + 1;
    let sql = format!(
        "SELECT {SELECT_COLS} FROM contacts \
         WHERE ($1::text IS NULL OR contact_type = $1) \
           AND ($2::text IS NULL OR email = $2) \
           AND ($3::text IS NULL OR name ILIKE $3 ESCAPE '\\' OR COALESCE(email, '') ILIKE $3 ESCAPE '\\') \
           AND ($4::uuid IS NULL OR id > $4) \
         ORDER BY id ASC \
         LIMIT $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(contact_type.map(ContactType::as_str))
        .bind(email_filter)
        .bind(query_pattern)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Fetches the first contact in the current company matching `external_id`
/// (ordered by `id ASC`).
pub async fn get_by_external_id(tx: &mut Tx, external_id: &str) -> anyhow::Result<Option<Contact>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM contacts \
         WHERE external_id = $1 \
         ORDER BY id ASC \
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Locks and fetches the contact in the current company matching `(source, external_id)`.
pub async fn get_by_source_and_external_id_for_update(
    tx: &mut Tx,
    source: &str,
    external_id: &str,
) -> anyhow::Result<Option<Contact>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM contacts \
         WHERE source = $1 AND external_id = $2 \
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(source)
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Updates `ap_owner` on a contact (caller must hold a `FOR UPDATE` lock on the row).
pub async fn set_ap_owner(
    tx: &mut Tx,
    id: Uuid,
    ap_owner: ApOwner,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Contact>> {
    let sql = format!(
        "UPDATE contacts \
         SET ap_owner = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ap_owner.as_str())
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Inserts a contact inside a Postgres savepoint so a unique constraint
/// violation on `(company_id, source, external_id)` rolls back only the insert
/// without poisoning the enclosing transaction.
pub async fn create_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewContact<'_>,
    now: DateTime<Utc>,
) -> Result<Contact, WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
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
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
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
        .fetch_one(&mut *sp)
        .await;
    match res {
        Ok(row) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            from_row(&row).map_err(WriteError::Db)
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}
