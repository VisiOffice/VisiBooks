//! Imported bank/card transactions and durable posting lineage storage.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Core-field immutability, status transitions, delete
//! protection, and the one-active-posting-link rule are enforced in Postgres
//! triggers/constraints in addition to domain validation.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::{
    BankTransactionCursor, CheckMatchCandidate, PostingLifecycleStatus, SuggestionTransaction, TransactionStatus,
};
use visibooks_domain::connection::Provider;
use visibooks_domain::rule::{RULE_TYPE_CATEGORIZATION, format_rule_categorization_attribution};

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Hydrated imported bank/card transaction row joined with its feed account,
/// connection provider, and optional contact name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportedTransaction {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
    pub feed_account_gl_account_id: Option<Uuid>,
    pub provider: Provider,
    pub external_id: String,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub currency: String,
    pub raw_payload: Value,
    pub memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub journal_entry_id: Option<Uuid>,
    pub batch_ref: Option<String>,
    pub status: TransactionStatus,
    pub resolution_type: Option<String>,
    pub applied_rule_id: Option<Uuid>,
    pub applied_rule_name: Option<String>,
    pub applied_rule_version: Option<i32>,
    pub applied_rule_version_id: Option<Uuid>,
    pub categorization_attribution: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ImportedTransaction {
    pub fn to_suggestion_input(&self) -> SuggestionTransaction {
        SuggestionTransaction {
            id: self.id,
            connection_id: self.connection_id,
            provider: self.provider,
            feed_account_id: self.feed_account_id,
            bank_gl_account_id: self.feed_account_gl_account_id,
            posted_on: self.posted_on,
            amount: self.amount_cents,
            description: self.description.clone(),
            status: self.status,
            created_at: self.created_at,
        }
    }
}

/// Durable posting-link record tracking one `journal_entry_id` assignment on an
/// imported transaction. Never deleted; transitions at most once from `active`
/// to `reversed` or `voided`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TransactionPosting {
    pub id: Uuid,
    pub imported_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub lifecycle_status: PostingLifecycleStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_by_name: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub rule_type: Option<String>,
    pub rule_id: Option<Uuid>,
    pub rule_name: Option<String>,
    pub rule_version: Option<i32>,
    pub rule_version_id: Option<Uuid>,
    pub attribution: Option<String>,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input to idempotently insert a newly ingested feed transaction row.
pub struct NewImportedTransaction<'a> {
    pub connection_id: Uuid,
    pub feed_account_id: Uuid,
    pub external_id: &'a str,
    pub posted_on: NaiveDate,
    pub description: Option<&'a str>,
    pub amount: Cents,
    pub currency: &'a str,
    pub raw_payload: &'a Value,
    pub memo: Option<&'a str>,
    pub contact_id: Option<Uuid>,
    pub batch_ref: Option<&'a str>,
}

/// Result of an idempotent [`insert_imported`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted(ImportedTransaction),
    Duplicate(ImportedTransaction),
}

impl InsertOutcome {
    pub fn transaction(&self) -> &ImportedTransaction {
        match self {
            InsertOutcome::Inserted(t) | InsertOutcome::Duplicate(t) => t,
        }
    }

    pub fn into_transaction(self) -> ImportedTransaction {
        match self {
            InsertOutcome::Inserted(t) | InsertOutcome::Duplicate(t) => t,
        }
    }

    pub fn was_inserted(&self) -> bool {
        matches!(self, InsertOutcome::Inserted(_))
    }
}

/// Parameters for opening a new active `transaction_postings` link when a
/// bank transaction is categorized or matched to a journal entry.
pub struct OpenPostingLink<'a> {
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub rule_type: Option<&'a str>,
    pub rule_id: Option<Uuid>,
    pub rule_version: Option<i32>,
    pub rule_version_id: Option<Uuid>,
    pub evidence: &'a Value,
}

/// Parameters for closing an active `transaction_postings` link.
pub struct ClosePostingLink<'a> {
    pub terminal_status: PostingLifecycleStatus,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub end_reason: &'a str,
}

/// Filter criteria for [`list`].
pub struct ListFilter<'a> {
    pub status: Option<TransactionStatus>,
    pub ids: Option<&'a [Uuid]>,
    pub feed_account_id: Option<Uuid>,
    pub account_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub amount: Option<Cents>,
    pub query: Option<&'a str>,
    pub batch_ref: Option<&'a str>,
    pub cursor: Option<BankTransactionCursor>,
    pub limit: usize,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateExternalId,
    DuplicateActivePosting,
    CoreFieldsImmutable,
    InvalidStatusTransition,
    CannotDeleteStatus,
    HasPostingHistory,
    ForeignKeyViolation(String),
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateExternalId => {
                f.write_str("a transaction with this external_id already exists on this feed account")
            }
            WriteError::DuplicateActivePosting => f.write_str("transaction already has an active posting link"),
            WriteError::CoreFieldsImmutable => f.write_str("imported transaction core fields are immutable"),
            WriteError::InvalidStatusTransition => f.write_str("invalid imported transaction status transition"),
            WriteError::CannotDeleteStatus => f.write_str("only pending or ignored transactions can be deleted"),
            WriteError::HasPostingHistory => {
                f.write_str("imported transactions with posting history cannot be deleted")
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
            Some("23505") => match db_err.constraint() {
                Some("imported_transactions_feed_external_unique") => return WriteError::DuplicateExternalId,
                Some("transaction_postings_one_active_per_transaction") => return WriteError::DuplicateActivePosting,
                _ => {}
            },
            Some("23503") => {
                return WriteError::ForeignKeyViolation(db_err.constraint().unwrap_or("unknown").to_owned());
            }
            Some("23514") => match db_err.constraint() {
                Some("imported_transactions_core_immutable") => return WriteError::CoreFieldsImmutable,
                Some("imported_transactions_status_transition") => return WriteError::InvalidStatusTransition,
                Some("imported_transactions_delete_guard") => return WriteError::CannotDeleteStatus,
                Some("imported_transactions_delete_has_postings") => return WriteError::HasPostingHistory,
                _ => {}
            },
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

const TXN_SELECT: &str = "SELECT t.id,
         t.connection_id,
         t.feed_account_id,
         fa.name AS feed_account_name,
         fa.account_id AS feed_account_gl_account_id,
         c.provider AS provider,
         t.external_id,
         t.posted_on,
         t.description,
         t.amount_cents,
         t.currency,
         t.raw_payload,
         t.memo,
         t.contact_id,
         ct.name AS contact_name,
         t.journal_entry_id,
         t.batch_ref,
         t.status,
         t.resolution_type,
         active_tp.rule_id AS applied_rule_id,
         COALESCE(NULLIF(btrim(active_rv.snapshot->>'name'), ''), active_cr.name) AS applied_rule_name,
         active_tp.rule_version AS applied_rule_version,
         active_tp.rule_version_id AS applied_rule_version_id,
         t.created_at,
         t.updated_at
     FROM imported_transactions t
     JOIN feed_accounts fa ON fa.id = t.feed_account_id
     JOIN connections c ON c.id = t.connection_id
     LEFT JOIN contacts ct ON ct.id = t.contact_id
     LEFT JOIN transaction_postings active_tp
       ON active_tp.imported_transaction_id = t.id
      AND active_tp.lifecycle_status = 'active'
      AND active_tp.rule_type = 'categorization_rule'
     LEFT JOIN categorization_rules active_cr
       ON active_cr.id = active_tp.rule_id
     LEFT JOIN rule_versions active_rv
       ON active_rv.id = active_tp.rule_version_id";

const POSTING_SELECT: &str = "SELECT tp.id,
         tp.imported_transaction_id,
         tp.journal_entry_id,
         tp.lifecycle_status,
         tp.created_by_kind,
         tp.created_by_id,
         COALESCE(NULLIF(btrim(cp.name), ''), NULLIF(btrim(cp.email), ''), cak.name) AS created_by_name,
         tp.ended_by_kind,
         tp.ended_by_id,
         COALESCE(NULLIF(btrim(ep.name), ''), NULLIF(btrim(ep.email), ''), eak.name) AS ended_by_name,
         tp.ended_at,
         tp.end_reason,
         tp.mutation_decision_id,
         tp.rule_type,
         tp.rule_id,
         COALESCE(NULLIF(btrim(rv.snapshot->>'name'), ''), cr.name) AS rule_name,
         tp.rule_version,
         tp.rule_version_id,
         tp.evidence,
         tp.created_at,
         tp.updated_at
     FROM transaction_postings tp
     LEFT JOIN people cp ON tp.created_by_kind = 'person' AND cp.id = tp.created_by_id
     LEFT JOIN agent_keys cak ON tp.created_by_kind = 'agent' AND cak.id = tp.created_by_id
     LEFT JOIN people ep ON tp.ended_by_kind = 'person' AND ep.id = tp.ended_by_id
     LEFT JOIN agent_keys eak ON tp.ended_by_kind = 'agent' AND eak.id = tp.ended_by_id
     LEFT JOIN categorization_rules cr ON tp.rule_type = 'categorization_rule' AND cr.id = tp.rule_id
     LEFT JOIN rule_versions rv ON tp.rule_type = 'categorization_rule' AND rv.id = tp.rule_version_id";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn txn_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ImportedTransaction> {
    let raw_provider: &str = r.get("provider");
    let provider =
        Provider::parse(raw_provider).ok_or_else(|| anyhow::anyhow!("invalid provider in db: {raw_provider}"))?;
    let raw_status: &str = r.get("status");
    let status = TransactionStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid imported_transactions.status in db: {raw_status}"))?;

    let applied_rule_id: Option<Uuid> = r.get("applied_rule_id");
    let applied_rule_name: Option<String> = r.get("applied_rule_name");
    let applied_rule_version: Option<i32> = r.get("applied_rule_version");
    let applied_rule_version_id: Option<Uuid> = r.get("applied_rule_version_id");
    let categorization_attribution = applied_rule_name
        .as_deref()
        .zip(applied_rule_version)
        .map(|(name, ver)| format_rule_categorization_attribution(name, ver));

    Ok(ImportedTransaction {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        feed_account_id: r.get("feed_account_id"),
        feed_account_name: r.get("feed_account_name"),
        feed_account_gl_account_id: r.get("feed_account_gl_account_id"),
        provider,
        external_id: r.get("external_id"),
        posted_on: r.get("posted_on"),
        description: r.get("description"),
        amount_cents: Cents(r.get("amount_cents")),
        currency: r.get("currency"),
        raw_payload: r.get("raw_payload"),
        memo: r.get("memo"),
        contact_id: r.get("contact_id"),
        contact_name: r.get("contact_name"),
        journal_entry_id: r.get("journal_entry_id"),
        batch_ref: r.get("batch_ref"),
        status,
        resolution_type: r.get("resolution_type"),
        applied_rule_id,
        applied_rule_name,
        applied_rule_version,
        applied_rule_version_id,
        categorization_attribution,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn posting_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<TransactionPosting> {
    let raw_status: &str = r.get("lifecycle_status");
    let lifecycle_status = PostingLifecycleStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid transaction_postings.lifecycle_status in db: {raw_status}"))?;
    let created_by_kind = parse_actor_kind(r.get::<Option<&str>, _>("created_by_kind"))?;
    let ended_by_kind = parse_actor_kind(r.get::<Option<&str>, _>("ended_by_kind"))?;
    let rule_type: Option<String> = r.get("rule_type");
    let rule_name: Option<String> = r.get("rule_name");
    let rule_version: Option<i32> = r.get("rule_version");
    let attribution = if rule_type.as_deref() == Some(RULE_TYPE_CATEGORIZATION) {
        rule_name
            .as_deref()
            .zip(rule_version)
            .map(|(name, ver)| format_rule_categorization_attribution(name, ver))
    } else {
        None
    };

    Ok(TransactionPosting {
        id: r.get("id"),
        imported_transaction_id: r.get("imported_transaction_id"),
        journal_entry_id: r.get("journal_entry_id"),
        lifecycle_status,
        created_by_kind,
        created_by_id: r.get("created_by_id"),
        created_by_name: r.get("created_by_name"),
        ended_by_kind,
        ended_by_id: r.get("ended_by_id"),
        ended_by_name: r.get("ended_by_name"),
        ended_at: r.get("ended_at"),
        end_reason: r.get("end_reason"),
        mutation_decision_id: r.get("mutation_decision_id"),
        rule_type,
        rule_id: r.get("rule_id"),
        rule_name,
        rule_version,
        rule_version_id: r.get("rule_version_id"),
        attribution,
        evidence: r.get("evidence"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn escape_ilike(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('%');
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('%');
    out
}

// ── Ingestion (idempotent per feed_account + external_id) ─────────────────────

/// Idempotently inserts one imported bank transaction keyed by
/// `(feed_account_id, external_id)`. If a row with the same `(feed_account_id,
/// external_id)` already exists in this company, returns
/// [`InsertOutcome::Duplicate`] with the existing row and leaves it untouched.
pub async fn insert_imported(
    tx: &mut Tx,
    company_id: Uuid,
    new: &NewImportedTransaction<'_>,
    now: DateTime<Utc>,
) -> Result<InsertOutcome, WriteError> {
    let id = new_id();
    let inserted = sqlx::query(
        "INSERT INTO imported_transactions (
             id, company_id, connection_id, feed_account_id, external_id,
             posted_on, description, amount_cents, currency, raw_payload,
             memo, contact_id, batch_ref, status, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'pending', $14, $14)
         ON CONFLICT (feed_account_id, external_id) DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.connection_id)
    .bind(new.feed_account_id)
    .bind(new.external_id)
    .bind(new.posted_on)
    .bind(new.description)
    .bind(new.amount.0)
    .bind(new.currency)
    .bind(new.raw_payload)
    .bind(new.memo)
    .bind(new.contact_id)
    .bind(new.batch_ref)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if let Some(row) = inserted {
        let new_id: Uuid = row.get("id");
        let txn = get(tx, new_id)
            .await
            .map_err(WriteError::Db)?
            .ok_or_else(|| WriteError::Db(anyhow::anyhow!("newly inserted imported_transaction missing")))?;
        return Ok(InsertOutcome::Inserted(txn));
    }

    let existing = find_by_external_id(tx, new.feed_account_id, new.external_id)
        .await
        .map_err(WriteError::Db)?
        .ok_or(WriteError::DuplicateExternalId)?;
    Ok(InsertOutcome::Duplicate(existing))
}

// ── Queries ───────────────────────────────────────────────────────────────────

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ImportedTransaction>> {
    let sql = format!("{TXN_SELECT} WHERE t.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(txn_from_row).transpose()
}

/// Locks the `imported_transactions` row with `FOR UPDATE` and returns its
/// hydrated view.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ImportedTransaction>> {
    let locked = sqlx::query("SELECT id FROM imported_transactions WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    if locked.is_none() {
        return Ok(None);
    }
    get(tx, id).await
}

pub async fn find_by_external_id(
    tx: &mut Tx,
    feed_account_id: Uuid,
    external_id: &str,
) -> anyhow::Result<Option<ImportedTransaction>> {
    let sql = format!("{TXN_SELECT} WHERE t.feed_account_id = $1 AND t.external_id = $2");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(feed_account_id)
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(txn_from_row).transpose()
}

pub async fn get_many_by_ids(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<ImportedTransaction>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("{TXN_SELECT} WHERE t.id = ANY($1) ORDER BY t.posted_on DESC, t.created_at DESC, t.id DESC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(txn_from_row).collect()
}

/// Cursor-paginated inbox listing ordered by `(posted_on DESC, created_at DESC, id DESC)`.
pub async fn list(
    tx: &mut Tx,
    filter: &ListFilter<'_>,
) -> anyhow::Result<(Vec<ImportedTransaction>, Option<BankTransactionCursor>)> {
    if let Some(ids) = filter.ids
        && ids.is_empty()
    {
        return Ok((Vec::new(), None));
    }

    let query_pattern = filter.query.map(str::trim).filter(|s| !s.is_empty()).map(escape_ilike);

    let fetch_limit = (filter.limit as i64).saturating_add(1);
    let sql = format!(
        "{TXN_SELECT}
         WHERE ($1::text IS NULL OR t.status = $1)
           AND ($2::uuid[] IS NULL OR t.id = ANY($2))
           AND ($3::uuid IS NULL OR t.feed_account_id = $3)
           AND ($4::uuid IS NULL OR fa.account_id = $4)
           AND ($5::date IS NULL OR t.posted_on >= $5)
           AND ($6::date IS NULL OR t.posted_on <= $6)
           AND ($7::bigint IS NULL OR t.amount_cents = $7)
           AND ($8::text IS NULL OR t.description ILIKE $8 ESCAPE '\\')
           AND ($9::text IS NULL OR t.batch_ref = $9)
           AND (
               $10::date IS NULL
               OR (t.posted_on, t.created_at, t.id) < ($10, $11, $12)
           )
         ORDER BY t.posted_on DESC, t.created_at DESC, t.id DESC
         LIMIT $13"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(TransactionStatus::as_str))
        .bind(filter.ids)
        .bind(filter.feed_account_id)
        .bind(filter.account_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.amount.map(|c| c.0))
        .bind(query_pattern.as_deref())
        .bind(filter.batch_ref)
        .bind(filter.cursor.map(|c| c.posted_on))
        .bind(filter.cursor.map(|c| c.created_at))
        .bind(filter.cursor.map(|c| c.id))
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;

    let mut items: Vec<ImportedTransaction> = rows.iter().map(txn_from_row).collect::<anyhow::Result<_>>()?;
    let next_cursor = if items.len() > filter.limit {
        items.truncate(filter.limit);
        items.last().map(|last| BankTransactionCursor {
            posted_on: last.posted_on,
            created_at: last.created_at,
            id: last.id,
        })
    } else {
        None
    };

    Ok((items, next_cursor))
}

/// Returns all imported transactions currently linked to `journal_entry_id`,
/// locking their rows `FOR UPDATE` in deterministic UUID order.
pub async fn list_for_journal_entry_for_update(
    tx: &mut Tx,
    journal_entry_id: Uuid,
) -> anyhow::Result<Vec<ImportedTransaction>> {
    let locked_ids: Vec<Uuid> = sqlx::query(
        "SELECT id FROM imported_transactions
         WHERE journal_entry_id = $1
         ORDER BY id ASC
         FOR UPDATE",
    )
    .bind(journal_entry_id)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|r| r.get("id"))
    .collect();

    if locked_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("{TXN_SELECT} WHERE t.id = ANY($1) ORDER BY t.id ASC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&locked_ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(txn_from_row).collect()
}

pub async fn has_posting_history(tx: &mut Tx, imported_transaction_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (
             SELECT 1 FROM transaction_postings
             WHERE imported_transaction_id = $1
         ) AS found",
    )
    .bind(imported_transaction_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

pub async fn list_postings_for_transaction(
    tx: &mut Tx,
    imported_transaction_id: Uuid,
) -> anyhow::Result<Vec<TransactionPosting>> {
    let sql = format!("{POSTING_SELECT} WHERE tp.imported_transaction_id = $1 ORDER BY tp.created_at ASC, tp.id ASC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(imported_transaction_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(posting_from_row).collect()
}

pub async fn list_postings_for_journal_entry(
    tx: &mut Tx,
    journal_entry_id: Uuid,
) -> anyhow::Result<Vec<TransactionPosting>> {
    let sql = format!("{POSTING_SELECT} WHERE tp.journal_entry_id = $1 ORDER BY tp.created_at ASC, tp.id ASC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(journal_entry_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(posting_from_row).collect()
}

// ── Suggestion engine queries ─────────────────────────────────────────────────

/// Loads all CSV imported transactions matching any target row's
/// `(feed_account_id, posted_on, amount_cents)` so pagination does not hide
/// earlier original imports when detecting `possible_duplicate_import`.
pub async fn list_csv_duplicate_candidates(
    tx: &mut Tx,
    csv_targets: &[SuggestionTransaction],
) -> anyhow::Result<Vec<SuggestionTransaction>> {
    if csv_targets.is_empty() {
        return Ok(Vec::new());
    }

    let mut feed_ids = Vec::with_capacity(csv_targets.len());
    let mut dates = Vec::with_capacity(csv_targets.len());
    let mut amounts = Vec::with_capacity(csv_targets.len());
    for t in csv_targets {
        feed_ids.push(t.feed_account_id);
        dates.push(t.posted_on);
        amounts.push(t.amount.0);
    }

    let sql = format!(
        "{TXN_SELECT}
         JOIN (
             SELECT DISTINCT feed_id, posted_on, amount_cents
             FROM unnest($1::uuid[], $2::date[], $3::bigint[]) AS k(feed_id, posted_on, amount_cents)
         ) keys
           ON keys.feed_id = t.feed_account_id
          AND keys.posted_on = t.posted_on
          AND keys.amount_cents = t.amount_cents
         WHERE c.provider = 'csv'"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&feed_ids)
        .bind(&dates)
        .bind(&amounts)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| Ok(txn_from_row(r)?.to_suggestion_input()))
        .collect()
}

/// Loads posted `"Check #..."` journal entries crediting one of
/// `bank_gl_account_ids` that are not currently linked to any imported
/// transaction.
pub async fn list_unlinked_check_candidates(
    tx: &mut Tx,
    bank_gl_account_ids: &[Uuid],
) -> anyhow::Result<Vec<CheckMatchCandidate>> {
    if bank_gl_account_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(
        "SELECT je.id AS journal_entry_id,
                jl.account_id AS bank_gl_account_id,
                je.entry_date,
                je.memo,
                jl.amount_cents AS credit_amount_cents
         FROM journal_entries je
         JOIN journal_lines jl ON jl.journal_entry_id = je.id
         WHERE je.status = 'posted'
           AND je.memo LIKE 'Check #%'
           AND jl.account_id = ANY($1)
           AND jl.side = 'credit'
           AND jl.amount_cents > 0
           AND NOT EXISTS (
               SELECT 1
               FROM imported_transactions t
               WHERE t.journal_entry_id = je.id
           )
         ORDER BY je.entry_date ASC, je.id ASC",
    )
    .bind(bank_gl_account_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| CheckMatchCandidate {
            journal_entry_id: r.get("journal_entry_id"),
            bank_gl_account_id: r.get("bank_gl_account_id"),
            entry_date: r.get("entry_date"),
            memo: r.get("memo"),
            credit_amount: Cents(r.get("credit_amount_cents")),
        })
        .collect())
}

// ── Mutations ─────────────────────────────────────────────────────────────────

pub async fn set_ignored(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<ImportedTransaction>, WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET status = 'ignored', updated_at = $2
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

pub async fn restore_to_pending(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET status = 'pending', updated_at = $2
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

pub async fn update_metadata(
    tx: &mut Tx,
    id: Uuid,
    memo: Option<&str>,
    contact_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET memo = $2, contact_id = $3, updated_at = $4
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(memo)
    .bind(contact_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

/// Explicitly flips the sign of a single pending imported transaction under the
/// narrowly scoped `visibooks.allow_sign_flip` GUC (immediately reset to `off`).
pub async fn invert_amount(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, WriteError> {
    sqlx::query("SELECT set_config('visibooks.allow_sign_flip', 'on', true)")
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;

    let res = sqlx::query(
        "UPDATE imported_transactions
         SET amount_cents = -amount_cents, updated_at = $2
         WHERE id = $1 AND status = 'pending' AND amount_cents <> 0
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await;

    let _ = sqlx::query("SELECT set_config('visibooks.allow_sign_flip', 'off', true)")
        .execute(&mut **tx)
        .await;

    let updated = res.map_err(map_sqlx_err)?;
    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

/// Flips the sign of every pending non-zero imported transaction on
/// `feed_account_id`. Returns `(id, old_amount, new_amount)` for each flipped
/// row in deterministic UUID order.
pub async fn bulk_invert_feed(
    tx: &mut Tx,
    feed_account_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<(Uuid, Cents, Cents)>, WriteError> {
    let pending = sqlx::query(
        "SELECT id, amount_cents
         FROM imported_transactions
         WHERE feed_account_id = $1
           AND status = 'pending'
           AND amount_cents <> 0
         ORDER BY id ASC
         FOR UPDATE",
    )
    .bind(feed_account_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if pending.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = pending.iter().map(|r| r.get("id")).collect();
    let results: Vec<(Uuid, Cents, Cents)> = pending
        .iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let old: i64 = r.get("amount_cents");
            (id, Cents(old), Cents(-old))
        })
        .collect();

    sqlx::query("SELECT set_config('visibooks.allow_sign_flip', 'on', true)")
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;

    let res = sqlx::query(
        "UPDATE imported_transactions
         SET amount_cents = -amount_cents, updated_at = $2
         WHERE id = ANY($1)",
    )
    .bind(&ids)
    .bind(now)
    .execute(&mut **tx)
    .await;

    let _ = sqlx::query("SELECT set_config('visibooks.allow_sign_flip', 'off', true)")
        .execute(&mut **tx)
        .await;

    res.map_err(map_sqlx_err)?;
    Ok(results)
}

/// Links a pending imported transaction to a journal entry (setting status to
/// `categorized` or `matched`) and opens a new active `transaction_postings`
/// lineage row in the same transaction.
pub async fn link_to_journal_entry(
    tx: &mut Tx,
    company_id: Uuid,
    txn_id: Uuid,
    target_status: TransactionStatus,
    journal_entry_id: Uuid,
    link: &OpenPostingLink<'_>,
    now: DateTime<Utc>,
) -> Result<(ImportedTransaction, TransactionPosting), WriteError> {
    if !matches!(
        target_status,
        TransactionStatus::Categorized | TransactionStatus::Matched
    ) {
        return Err(WriteError::InvalidStatusTransition);
    }

    sqlx::query(
        "UPDATE imported_transactions
         SET status = $2, journal_entry_id = $3, updated_at = $4
         WHERE id = $1",
    )
    .bind(txn_id)
    .bind(target_status.as_str())
    .bind(journal_entry_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    let posting_id = new_id();
    sqlx::query(
        "INSERT INTO transaction_postings (
             id, company_id, imported_transaction_id, journal_entry_id,
             lifecycle_status, created_by_kind, created_by_id,
             mutation_decision_id, rule_type, rule_id, rule_version, rule_version_id,
             evidence, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'active', $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(posting_id)
    .bind(company_id)
    .bind(txn_id)
    .bind(journal_entry_id)
    .bind(link.created_by_kind.map(ActorKind::as_str))
    .bind(link.created_by_id)
    .bind(link.mutation_decision_id)
    .bind(link.rule_type)
    .bind(link.rule_id)
    .bind(link.rule_version)
    .bind(link.rule_version_id)
    .bind(link.evidence)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    let txn = get(tx, txn_id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("linked imported_transaction missing")))?;
    let posting_sql = format!("{POSTING_SELECT} WHERE tp.id = $1");
    let posting_row = sqlx::query(sqlx::AssertSqlSafe(posting_sql))
        .bind(posting_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    let posting = posting_from_row(&posting_row).map_err(WriteError::Db)?;

    Ok((txn, posting))
}

/// Detaches an imported transaction from its current journal entry (returning
/// it to `pending` with `journal_entry_id = NULL`) and closes its active
/// `transaction_postings` row (if any) with the specified terminal status,
/// actor, and reason.
pub async fn unlink_from_journal_entry(
    tx: &mut Tx,
    txn_id: Uuid,
    close: &ClosePostingLink<'_>,
    now: DateTime<Utc>,
) -> Result<(ImportedTransaction, Option<TransactionPosting>), WriteError> {
    sqlx::query(
        "UPDATE imported_transactions
         SET status = 'pending', journal_entry_id = NULL, updated_at = $2
         WHERE id = $1",
    )
    .bind(txn_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    let closed_id: Option<Uuid> = sqlx::query(
        "UPDATE transaction_postings
         SET lifecycle_status = $2,
             ended_by_kind = $3,
             ended_by_id = $4,
             ended_at = $5,
             end_reason = $6,
             updated_at = $5
         WHERE imported_transaction_id = $1
           AND lifecycle_status = 'active'
         RETURNING id",
    )
    .bind(txn_id)
    .bind(close.terminal_status.as_str())
    .bind(close.ended_by_kind.map(ActorKind::as_str))
    .bind(close.ended_by_id)
    .bind(now)
    .bind(close.end_reason)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?
    .map(|r| r.get("id"));

    let closed_posting = match closed_id {
        Some(pid) => {
            let posting_sql = format!("{POSTING_SELECT} WHERE tp.id = $1");
            let row = sqlx::query(sqlx::AssertSqlSafe(posting_sql))
                .bind(pid)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_sqlx_err)?;
            Some(posting_from_row(&row).map_err(WriteError::Db)?)
        }
        None => None,
    };

    let txn = get(tx, txn_id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("unlinked imported_transaction missing")))?;
    Ok((txn, closed_posting))
}

/// Hard-deletes an imported transaction. The DB trigger refuses any row that is
/// not `pending`/`ignored` or that has any `transaction_postings` history.
pub async fn delete(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let r = sqlx::query("DELETE FROM imported_transactions WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(r.rows_affected() == 1)
}

// ── Rails import upserts ──────────────────────────────────────────────────────

pub struct ImportTransactionRow<'a> {
    pub connection_id: Uuid,
    pub feed_account_id: Uuid,
    pub external_id: &'a str,
    pub posted_on: NaiveDate,
    pub description: Option<&'a str>,
    pub amount: Cents,
    pub currency: &'a str,
    pub raw_payload: &'a Value,
    pub memo: Option<&'a str>,
    pub contact_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub batch_ref: Option<&'a str>,
    pub status: TransactionStatus,
    pub resolution_type: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Inserts or updates an imported Rails `books_imported_transactions` row inside
/// a savepoint so constraint violations roll back only this row.
pub async fn upsert_imported_transaction_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportTransactionRow<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let existing = sqlx::query(
            "SELECT status, journal_entry_id, memo, contact_id, batch_ref, resolution_type, raw_payload
             FROM imported_transactions
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;

        if let Some(row) = existing {
            let cur_status: String = row.get("status");
            let cur_je: Option<Uuid> = row.get("journal_entry_id");
            let cur_memo: Option<String> = row.get("memo");
            let cur_contact: Option<Uuid> = row.get("contact_id");
            let cur_batch: Option<String> = row.get("batch_ref");
            let cur_res: Option<String> = row.get("resolution_type");
            let cur_payload: Value = row.get("raw_payload");

            if cur_status == imp.status.as_str()
                && cur_je == imp.journal_entry_id
                && cur_memo.as_deref() == imp.memo
                && cur_contact == imp.contact_id
                && cur_batch.as_deref() == imp.batch_ref
                && cur_res.as_deref() == imp.resolution_type
                && cur_payload == *imp.raw_payload
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Unchanged));
            }

            sqlx::query(
                "UPDATE imported_transactions
                 SET status = $2,
                     journal_entry_id = $3,
                     memo = $4,
                     contact_id = $5,
                     batch_ref = $6,
                     resolution_type = $7,
                     raw_payload = $8,
                     updated_at = $9
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.status.as_str())
            .bind(imp.journal_entry_id)
            .bind(imp.memo)
            .bind(imp.contact_id)
            .bind(imp.batch_ref)
            .bind(imp.resolution_type)
            .bind(imp.raw_payload)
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
        "INSERT INTO imported_transactions (
             id, company_id, connection_id, feed_account_id, external_id,
             posted_on, description, amount_cents, currency, raw_payload,
             memo, contact_id, journal_entry_id, batch_ref, status,
             resolution_type, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.connection_id)
    .bind(imp.feed_account_id)
    .bind(imp.external_id)
    .bind(imp.posted_on)
    .bind(imp.description)
    .bind(imp.amount.0)
    .bind(imp.currency)
    .bind(imp.raw_payload)
    .bind(imp.memo)
    .bind(imp.contact_id)
    .bind(imp.journal_entry_id)
    .bind(imp.batch_ref)
    .bind(imp.status.as_str())
    .bind(imp.resolution_type)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}

pub struct ImportPostingRow<'a> {
    pub imported_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub lifecycle_status: PostingLifecycleStatus,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<&'a str>,
    pub mutation_decision_id: Option<Uuid>,
    pub rule_type: Option<&'a str>,
    pub rule_id: Option<Uuid>,
    pub rule_version: Option<i32>,
    pub rule_version_id: Option<Uuid>,
    pub evidence: &'a Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Inserts or updates an imported Rails `books_transaction_postings` row inside
/// a savepoint so constraint violations roll back only this row.
pub async fn upsert_transaction_posting_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportPostingRow<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let existing = sqlx::query(
            "SELECT lifecycle_status, ended_at, end_reason
             FROM transaction_postings
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;

        if let Some(row) = existing {
            let cur_status: String = row.get("lifecycle_status");
            let cur_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
            let cur_end_reason: Option<String> = row.get("end_reason");

            if cur_status == imp.lifecycle_status.as_str()
                && cur_ended_at == imp.ended_at
                && cur_end_reason.as_deref() == imp.end_reason
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Unchanged));
            }

            if cur_status == "active" && imp.lifecycle_status != PostingLifecycleStatus::Active {
                sqlx::query(
                    "UPDATE transaction_postings
                     SET lifecycle_status = $2,
                         ended_by_kind = $3,
                         ended_by_id = $4,
                         ended_at = $5,
                         end_reason = $6,
                         updated_at = $7
                     WHERE id = $1",
                )
                .bind(id)
                .bind(imp.lifecycle_status.as_str())
                .bind(imp.ended_by_kind.map(ActorKind::as_str))
                .bind(imp.ended_by_id)
                .bind(imp.ended_at)
                .bind(imp.end_reason)
                .bind(imp.updated_at)
                .execute(&mut *sp)
                .await
                .map_err(map_sqlx_err)?;

                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Updated));
            }

            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((id, UpsertOutcome::Unchanged));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO transaction_postings (
             id, company_id, imported_transaction_id, journal_entry_id,
             lifecycle_status, created_by_kind, created_by_id,
             ended_by_kind, ended_by_id, ended_at, end_reason,
             mutation_decision_id, rule_type, rule_id, rule_version, rule_version_id,
             evidence, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.imported_transaction_id)
    .bind(imp.journal_entry_id)
    .bind(imp.lifecycle_status.as_str())
    .bind(imp.created_by_kind.map(ActorKind::as_str))
    .bind(imp.created_by_id)
    .bind(imp.ended_by_kind.map(ActorKind::as_str))
    .bind(imp.ended_by_id)
    .bind(imp.ended_at)
    .bind(imp.end_reason)
    .bind(imp.mutation_decision_id)
    .bind(imp.rule_type)
    .bind(imp.rule_id)
    .bind(imp.rule_version)
    .bind(imp.rule_version_id)
    .bind(imp.evidence)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}

// ── Period close readiness queries ────────────────────────────────────────────

/// Compact summary of a pending imported bank/card transaction for
/// close-readiness evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingTransactionSummary {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
}

/// Counts `pending` imported bank/card transactions whose `posted_on` falls
/// within `[start_date, end_date]` (inclusive) for the current company.
pub async fn count_pending_in_date_range(
    tx: &mut Tx,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM imported_transactions
         WHERE status = 'pending'
           AND posted_on >= $1
           AND posted_on <= $2",
    )
    .bind(start_date)
    .bind(end_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(n)
}

/// Lists up to `limit` `pending` imported bank/card transactions whose
/// `posted_on` falls within `[start_date, end_date]` (inclusive), ordered by
/// `posted_on ASC, id ASC`.
pub async fn list_pending_in_date_range(
    tx: &mut Tx,
    start_date: NaiveDate,
    end_date: NaiveDate,
    limit: i64,
) -> anyhow::Result<Vec<PendingTransactionSummary>> {
    let rows = sqlx::query(
        "SELECT id, feed_account_id, posted_on, description, amount_cents
         FROM imported_transactions
         WHERE status = 'pending'
           AND posted_on >= $1
           AND posted_on <= $2
         ORDER BY posted_on ASC, id ASC
         LIMIT $3",
    )
    .bind(start_date)
    .bind(end_date)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| PendingTransactionSummary {
            id: r.get("id"),
            feed_account_id: r.get("feed_account_id"),
            posted_on: r.get("posted_on"),
            description: r.get("description"),
            amount_cents: Cents(r.get("amount_cents")),
        })
        .collect())
}

// ── Receipt match candidate queries (issue #106) ──────────────────────────────

/// Upper bound on rows loaded for one `receipt.match_candidates` call. A
/// receipt with neither a date nor a total has no window at all (Rails loads
/// every pending money-out row); this keeps that case bounded by taking the
/// newest rows. Ranking is done afterwards in the domain, so the order here only
/// decides which rows survive the cap.
pub const RECEIPT_MATCH_MAX_ROWS: i64 = 2_000;

/// Lists company-scoped `pending` and `categorized` negative (money-out)
/// imported transactions bounded by optional inclusive `posted_on` and
/// `amount_cents` windows for receipt matching (`receipt.match_candidates`).
pub async fn list_receipt_match_candidates(
    tx: &mut Tx,
    posted_on_range: Option<(NaiveDate, NaiveDate)>,
    amount_range: Option<(i64, i64)>,
) -> anyhow::Result<Vec<ImportedTransaction>> {
    let (from_date, to_date) = match posted_on_range {
        Some((from, to)) => (Some(from), Some(to)),
        None => (None, None),
    };
    let (min_amount, max_amount) = match amount_range {
        Some((min, max)) => (Some(min), Some(max)),
        None => (None, None),
    };

    let sql = format!(
        "{TXN_SELECT}
         WHERE t.status IN ('pending', 'categorized')
           AND t.amount_cents < 0
           AND ($1::date IS NULL OR t.posted_on >= $1)
           AND ($2::date IS NULL OR t.posted_on <= $2)
           AND ($3::bigint IS NULL OR t.amount_cents >= $3)
           AND ($4::bigint IS NULL OR t.amount_cents <= $4)
         ORDER BY t.posted_on DESC, t.id DESC
         LIMIT $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(from_date)
        .bind(to_date)
        .bind(min_amount)
        .bind(max_amount)
        .bind(RECEIPT_MATCH_MAX_ROWS)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(txn_from_row).collect()
}
