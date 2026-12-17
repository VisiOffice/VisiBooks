//! Transfer matches storage (`transaction_matches`).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Canonical ordering (`left_transaction_id <
//! right_transaction_id`), pair uniqueness, status consistency, and
//! at-most-one-active-match-per-transaction are enforced in Postgres
//! constraints/triggers in addition to domain validation.

use std::collections::HashSet;
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::FeedAccountKind;
use visibooks_domain::transfer::{MatchCandidate, MatchStatus, MatchType};

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Compact hydrated view of one imported transaction side of a [`TransactionMatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchTransactionSummary {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
    pub feed_account_kind: FeedAccountKind,
    pub feed_account_gl_account_id: Option<Uuid>,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub status: TransactionStatus,
    pub journal_entry_id: Option<Uuid>,
}

/// Hydrated `transaction_matches` row joined with both imported transactions
/// and their feed accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TransactionMatch {
    pub id: Uuid,
    pub match_type: MatchType,
    pub status: MatchStatus,
    pub journal_entry_id: Option<Uuid>,
    pub matched_at: Option<DateTime<Utc>>,
    pub matched_by_kind: Option<ActorKind>,
    pub matched_by_id: Option<Uuid>,
    pub rejected_at: Option<DateTime<Utc>>,
    pub rejected_by_kind: Option<ActorKind>,
    pub rejected_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub end_reason: Option<String>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub date_distance_days: i64,
    pub amount_cents: Cents,
    pub left_transaction: MatchTransactionSummary,
    pub right_transaction: MatchTransactionSummary,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Filter criteria for [`list`].
#[derive(Debug, Default)]
pub struct ListFilter {
    pub status: Option<MatchStatus>,
    pub match_type: Option<MatchType>,
    pub feed_account_id: Option<Uuid>,
    pub transaction_id: Option<Uuid>,
    pub limit: usize,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicatePair,
    TransactionAlreadyMatched,
    CanonicalOrderViolation,
    ForeignKeyViolation(String),
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicatePair => f.write_str("a transfer match already exists for this transaction pair"),
            WriteError::TransactionAlreadyMatched => {
                f.write_str("one or both transactions already have an active transfer match")
            }
            WriteError::CanonicalOrderViolation => {
                f.write_str("left_transaction_id must be less than right_transaction_id")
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
                Some("transaction_matches_unique_pair") => return WriteError::DuplicatePair,
                Some("transaction_matches_left_active")
                | Some("transaction_matches_right_active")
                | Some("transaction_matches_one_active_per_txn") => {
                    return WriteError::TransactionAlreadyMatched;
                }
                _ => {}
            },
            Some("23503") => {
                return WriteError::ForeignKeyViolation(db_err.constraint().unwrap_or("unknown").to_owned());
            }
            Some("23514") if db_err.constraint() == Some("transaction_matches_canonical_order") => {
                return WriteError::CanonicalOrderViolation;
            }
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

const MATCH_SELECT: &str = "SELECT m.id,
         m.match_type,
         m.status,
         m.journal_entry_id,
         m.matched_at,
         m.matched_by_kind,
         m.matched_by_id,
         m.rejected_at,
         m.rejected_by_kind,
         m.rejected_by_id,
         m.ended_at,
         m.ended_by_kind,
         m.ended_by_id,
         m.end_reason,
         m.created_by_kind,
         m.created_by_id,
         m.mutation_decision_id,
         m.created_at,
         m.updated_at,
         lt.id AS left_id,
         lt.feed_account_id AS left_feed_account_id,
         lfa.name AS left_feed_account_name,
         lfa.kind AS left_feed_account_kind,
         lfa.account_id AS left_feed_account_gl_account_id,
         lt.posted_on AS left_posted_on,
         lt.description AS left_description,
         lt.amount_cents AS left_amount_cents,
         lt.status AS left_status,
         lt.journal_entry_id AS left_journal_entry_id,
         rt.id AS right_id,
         rt.feed_account_id AS right_feed_account_id,
         rfa.name AS right_feed_account_name,
         rfa.kind AS right_feed_account_kind,
         rfa.account_id AS right_feed_account_gl_account_id,
         rt.posted_on AS right_posted_on,
         rt.description AS right_description,
         rt.amount_cents AS right_amount_cents,
         rt.status AS right_status,
         rt.journal_entry_id AS right_journal_entry_id
     FROM transaction_matches m
     JOIN imported_transactions lt ON lt.id = m.left_transaction_id
     JOIN feed_accounts lfa ON lfa.id = lt.feed_account_id
     JOIN imported_transactions rt ON rt.id = m.right_transaction_id
     JOIN feed_accounts rfa ON rfa.id = rt.feed_account_id";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor_kind in db: {other}")),
    }
}

fn match_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<TransactionMatch> {
    let raw_type: &str = r.get("match_type");
    let match_type = MatchType::parse(raw_type)
        .ok_or_else(|| anyhow::anyhow!("invalid transaction_matches.match_type: {raw_type}"))?;
    let raw_status: &str = r.get("status");
    let status = MatchStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid transaction_matches.status: {raw_status}"))?;

    let left_kind_raw: &str = r.get("left_feed_account_kind");
    let left_feed_account_kind = FeedAccountKind::parse(left_kind_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid left feed_account kind: {left_kind_raw}"))?;
    let left_status_raw: &str = r.get("left_status");
    let left_status = TransactionStatus::parse(left_status_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid left imported_transaction status: {left_status_raw}"))?;

    let right_kind_raw: &str = r.get("right_feed_account_kind");
    let right_feed_account_kind = FeedAccountKind::parse(right_kind_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid right feed_account kind: {right_kind_raw}"))?;
    let right_status_raw: &str = r.get("right_status");
    let right_status = TransactionStatus::parse(right_status_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid right imported_transaction status: {right_status_raw}"))?;

    let left_posted_on: NaiveDate = r.get("left_posted_on");
    let right_posted_on: NaiveDate = r.get("right_posted_on");
    let left_amount: i64 = r.get("left_amount_cents");
    let right_amount: i64 = r.get("right_amount_cents");

    let left_transaction = MatchTransactionSummary {
        id: r.get("left_id"),
        feed_account_id: r.get("left_feed_account_id"),
        feed_account_name: r.get("left_feed_account_name"),
        feed_account_kind: left_feed_account_kind,
        feed_account_gl_account_id: r.get("left_feed_account_gl_account_id"),
        posted_on: left_posted_on,
        description: r.get("left_description"),
        amount_cents: Cents(left_amount),
        status: left_status,
        journal_entry_id: r.get("left_journal_entry_id"),
    };
    let right_transaction = MatchTransactionSummary {
        id: r.get("right_id"),
        feed_account_id: r.get("right_feed_account_id"),
        feed_account_name: r.get("right_feed_account_name"),
        feed_account_kind: right_feed_account_kind,
        feed_account_gl_account_id: r.get("right_feed_account_gl_account_id"),
        posted_on: right_posted_on,
        description: r.get("right_description"),
        amount_cents: Cents(right_amount),
        status: right_status,
        journal_entry_id: r.get("right_journal_entry_id"),
    };

    let date_distance_days = (left_posted_on - right_posted_on).num_days().abs();
    let amount_cents = Cents(left_amount.saturating_abs());

    Ok(TransactionMatch {
        id: r.get("id"),
        match_type,
        status,
        journal_entry_id: r.get("journal_entry_id"),
        matched_at: r.get("matched_at"),
        matched_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("matched_by_kind"))?,
        matched_by_id: r.get("matched_by_id"),
        rejected_at: r.get("rejected_at"),
        rejected_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("rejected_by_kind"))?,
        rejected_by_id: r.get("rejected_by_id"),
        ended_at: r.get("ended_at"),
        ended_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("ended_by_kind"))?,
        ended_by_id: r.get("ended_by_id"),
        end_reason: r.get("end_reason"),
        created_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("created_by_kind"))?,
        created_by_id: r.get("created_by_id"),
        mutation_decision_id: r.get("mutation_decision_id"),
        date_distance_days,
        amount_cents,
        left_transaction,
        right_transaction,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

// ── Queries ───────────────────────────────────────────────────────────────────

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<TransactionMatch>> {
    let sql = format!("{MATCH_SELECT} WHERE m.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(match_from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<TransactionMatch>> {
    let locked = sqlx::query("SELECT id FROM transaction_matches WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    if locked.is_none() {
        return Ok(None);
    }
    get(tx, id).await
}

pub async fn find_by_pair(
    tx: &mut Tx,
    left_id: Uuid,
    right_id: Uuid,
    match_type: MatchType,
) -> anyhow::Result<Option<TransactionMatch>> {
    let sql = format!(
        "{MATCH_SELECT}
         WHERE m.left_transaction_id = $1
           AND m.right_transaction_id = $2
           AND m.match_type = $3"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(left_id)
        .bind(right_id)
        .bind(match_type.as_str())
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(match_from_row).transpose()
}

pub async fn find_by_pair_for_update(
    tx: &mut Tx,
    left_id: Uuid,
    right_id: Uuid,
    match_type: MatchType,
) -> anyhow::Result<Option<TransactionMatch>> {
    let locked = sqlx::query(
        "SELECT id FROM transaction_matches
         WHERE left_transaction_id = $1
           AND right_transaction_id = $2
           AND match_type = $3
         FOR UPDATE",
    )
    .bind(left_id)
    .bind(right_id)
    .bind(match_type.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = locked else {
        return Ok(None);
    };
    let id: Uuid = row.get("id");
    get(tx, id).await
}

pub async fn list(tx: &mut Tx, filter: &ListFilter) -> anyhow::Result<Vec<TransactionMatch>> {
    let sql = format!(
        "{MATCH_SELECT}
         WHERE ($1::text IS NULL OR m.status = $1)
           AND ($2::text IS NULL OR m.match_type = $2)
           AND ($3::uuid IS NULL OR lt.feed_account_id = $3 OR rt.feed_account_id = $3)
           AND ($4::uuid IS NULL OR m.left_transaction_id = $4 OR m.right_transaction_id = $4)
         ORDER BY m.created_at DESC, m.id DESC
         LIMIT $5"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(MatchStatus::as_str))
        .bind(filter.match_type.map(MatchType::as_str))
        .bind(filter.feed_account_id)
        .bind(filter.transaction_id)
        .bind(filter.limit as i64)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(match_from_row).collect()
}

/// Returns all `imported_transaction` IDs currently participating in an active
/// (`suggested` or `confirmed`) transfer match for this company.
///
/// Exposed for both the transfer matcher and the post-import processor (#55).
pub async fn list_active_transaction_ids(tx: &mut Tx) -> anyhow::Result<HashSet<Uuid>> {
    let rows = sqlx::query(
        "SELECT left_transaction_id, right_transaction_id
         FROM transaction_matches
         WHERE status IN ('suggested', 'confirmed')",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut ids = HashSet::with_capacity(rows.len() * 2);
    for r in rows {
        ids.insert(r.get::<Uuid, _>("left_transaction_id"));
        ids.insert(r.get::<Uuid, _>("right_transaction_id"));
    }
    Ok(ids)
}

/// Returns all canonical `(left_transaction_id, right_transaction_id)` pairs
/// that were previously rejected or ended and must not be automatically
/// re-suggested.
pub async fn list_suppressed_pairs(tx: &mut Tx) -> anyhow::Result<HashSet<(Uuid, Uuid)>> {
    let rows = sqlx::query(
        "SELECT left_transaction_id, right_transaction_id
         FROM transaction_matches
         WHERE status IN ('rejected', 'ended')",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get("left_transaction_id"), r.get("right_transaction_id")))
        .collect())
}

/// Returns true if any transaction in `txn_ids` participates in an active
/// (`suggested` or `confirmed`) transfer match other than `exclude_match_id`.
pub async fn has_active_match_for_any(
    tx: &mut Tx,
    txn_ids: &[Uuid],
    exclude_match_id: Option<Uuid>,
) -> anyhow::Result<bool> {
    if txn_ids.is_empty() {
        return Ok(false);
    }
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM transaction_matches
             WHERE status IN ('suggested', 'confirmed')
               AND ($2::uuid IS NULL OR id <> $2)
               AND (left_transaction_id = ANY($1) OR right_transaction_id = ANY($1))
         )",
    )
    .bind(txn_ids)
    .bind(exclude_match_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(found)
}

/// Loads all pending imported transactions (with their feed account kind)
/// excluding `exclude_ids`, ordered deterministically by `(posted_on ASC, id ASC)`.
pub async fn list_pending_candidates(tx: &mut Tx, exclude_ids: &[Uuid]) -> anyhow::Result<Vec<MatchCandidate>> {
    let rows = sqlx::query(
        "SELECT t.id,
                t.feed_account_id,
                fa.kind AS feed_account_kind,
                t.posted_on,
                t.amount_cents,
                t.description,
                t.status
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         WHERE t.status = 'pending'
           AND (cardinality($1::uuid[]) = 0 OR NOT (t.id = ANY($1)))
         ORDER BY t.posted_on ASC, t.id ASC",
    )
    .bind(exclude_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let kind_raw: &str = r.get("feed_account_kind");
        let feed_account_kind =
            FeedAccountKind::parse(kind_raw).ok_or_else(|| anyhow::anyhow!("invalid feed_account kind: {kind_raw}"))?;
        let status_raw: &str = r.get("status");
        let status = TransactionStatus::parse(status_raw)
            .ok_or_else(|| anyhow::anyhow!("invalid imported_transaction status: {status_raw}"))?;
        out.push(MatchCandidate {
            id: r.get("id"),
            feed_account_id: r.get("feed_account_id"),
            feed_account_kind,
            posted_on: r.get("posted_on"),
            amount: Cents(r.get("amount_cents")),
            description: r.get("description"),
            status,
        });
    }
    Ok(out)
}

/// Locks and returns all `confirmed` transfer matches pointing at
/// `journal_entry_id` in deterministic UUID order.
pub async fn list_confirmed_for_journal_entry_for_update(
    tx: &mut Tx,
    journal_entry_id: Uuid,
) -> anyhow::Result<Vec<TransactionMatch>> {
    let ids: Vec<Uuid> = sqlx::query(
        "SELECT id
         FROM transaction_matches
         WHERE journal_entry_id = $1
           AND status = 'confirmed'
         ORDER BY id ASC
         FOR UPDATE",
    )
    .bind(journal_entry_id)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|r| r.get("id"))
    .collect();

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(m) = get(tx, id).await? {
            out.push(m);
        }
    }
    Ok(out)
}

// ── Mutations ─────────────────────────────────────────────────────────────────

pub async fn create_suggested(
    tx: &mut Tx,
    company_id: Uuid,
    left_transaction_id: Uuid,
    right_transaction_id: Uuid,
    created_by_kind: Option<ActorKind>,
    created_by_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<TransactionMatch, WriteError> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO transaction_matches (
             id, company_id, left_transaction_id, right_transaction_id,
             match_type, status, created_by_kind, created_by_id,
             created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'transfer', 'suggested', $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(company_id)
    .bind(left_transaction_id)
    .bind(right_transaction_id)
    .bind(created_by_kind.map(ActorKind::as_str))
    .bind(created_by_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    get(tx, id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("newly inserted transaction_match missing")))
}

/// Re-opens a previously `rejected` or `ended` match back to `suggested` when a
/// person manually re-creates that exact pair.
pub async fn reopen_as_suggested(
    tx: &mut Tx,
    id: Uuid,
    created_by_kind: Option<ActorKind>,
    created_by_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<TransactionMatch>, WriteError> {
    let updated = sqlx::query(
        "UPDATE transaction_matches
         SET status = 'suggested',
             journal_entry_id = NULL,
             matched_at = NULL,
             matched_by_kind = NULL,
             matched_by_id = NULL,
             rejected_at = NULL,
             rejected_by_kind = NULL,
             rejected_by_id = NULL,
             ended_at = NULL,
             ended_by_kind = NULL,
             ended_by_id = NULL,
             end_reason = NULL,
             created_by_kind = $2,
             created_by_id = $3,
             mutation_decision_id = NULL,
             updated_at = $4
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(created_by_kind.map(ActorKind::as_str))
    .bind(created_by_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

pub async fn mark_confirmed(
    tx: &mut Tx,
    id: Uuid,
    journal_entry_id: Uuid,
    matched_by_kind: Option<ActorKind>,
    matched_by_id: Option<Uuid>,
    mutation_decision_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<TransactionMatch>, WriteError> {
    let updated = sqlx::query(
        "UPDATE transaction_matches
         SET status = 'confirmed',
             journal_entry_id = $2,
             matched_at = $6,
             matched_by_kind = $3,
             matched_by_id = $4,
             rejected_at = NULL,
             rejected_by_kind = NULL,
             rejected_by_id = NULL,
             ended_at = NULL,
             ended_by_kind = NULL,
             ended_by_id = NULL,
             end_reason = NULL,
             mutation_decision_id = $5,
             updated_at = $6
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(journal_entry_id)
    .bind(matched_by_kind.map(ActorKind::as_str))
    .bind(matched_by_id)
    .bind(mutation_decision_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

pub async fn mark_rejected(
    tx: &mut Tx,
    id: Uuid,
    rejected_by_kind: Option<ActorKind>,
    rejected_by_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<TransactionMatch>, WriteError> {
    let updated = sqlx::query(
        "UPDATE transaction_matches
         SET status = 'rejected',
             journal_entry_id = NULL,
             rejected_at = $4,
             rejected_by_kind = $2,
             rejected_by_id = $3,
             ended_at = NULL,
             ended_by_kind = NULL,
             ended_by_id = NULL,
             end_reason = NULL,
             updated_at = $4
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(rejected_by_kind.map(ActorKind::as_str))
    .bind(rejected_by_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

pub async fn mark_ended(
    tx: &mut Tx,
    id: Uuid,
    clear_journal_entry_id: bool,
    ended_by_kind: Option<ActorKind>,
    ended_by_id: Option<Uuid>,
    end_reason: &str,
    now: DateTime<Utc>,
) -> Result<Option<TransactionMatch>, WriteError> {
    let updated = sqlx::query(
        "UPDATE transaction_matches
         SET status = 'ended',
             journal_entry_id = CASE WHEN $2 THEN NULL ELSE journal_entry_id END,
             ended_at = $6,
             ended_by_kind = $3,
             ended_by_id = $4,
             end_reason = $5,
             updated_at = $6
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(clear_journal_entry_id)
    .bind(ended_by_kind.map(ActorKind::as_str))
    .bind(ended_by_id)
    .bind(end_reason)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if updated.is_none() {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

// ── Rails import upsert ───────────────────────────────────────────────────────

pub struct ImportMatchRow {
    pub left_transaction_id: Uuid,
    pub right_transaction_id: Uuid,
    pub match_type: MatchType,
    pub status: MatchStatus,
    pub journal_entry_id: Option<Uuid>,
    pub matched_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent upsert of an imported Rails `books_transaction_matches` row inside
/// a savepoint so constraint violations roll back only this row.
pub async fn upsert_transaction_match_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportMatchRow,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    let lookup_id = match existing_id {
        Some(id) => Some(id),
        None => sqlx::query_scalar::<_, Uuid>(
            "SELECT id
             FROM transaction_matches
             WHERE left_transaction_id = $1
               AND right_transaction_id = $2
               AND match_type = $3",
        )
        .bind(imp.left_transaction_id)
        .bind(imp.right_transaction_id)
        .bind(imp.match_type.as_str())
        .fetch_optional(&mut *sp)
        .await
        .map_err(map_sqlx_err)?,
    };

    if let Some(id) = lookup_id {
        let existing = sqlx::query(
            "SELECT status, journal_entry_id, matched_at
             FROM transaction_matches
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;

        if let Some(row) = existing {
            let cur_status: String = row.get("status");
            let cur_je: Option<Uuid> = row.get("journal_entry_id");
            let cur_matched_at: Option<DateTime<Utc>> = row.get("matched_at");

            if cur_status == imp.status.as_str() && cur_je == imp.journal_entry_id && cur_matched_at == imp.matched_at {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((id, UpsertOutcome::Unchanged));
            }

            sqlx::query(
                "UPDATE transaction_matches
                 SET status = $2,
                     journal_entry_id = $3,
                     matched_at = $4,
                     rejected_at = CASE WHEN $2 = 'rejected' THEN COALESCE(rejected_at, $5) ELSE NULL END,
                     ended_at = NULL,
                     ended_by_kind = NULL,
                     ended_by_id = NULL,
                     end_reason = NULL,
                     updated_at = $5
                 WHERE id = $1",
            )
            .bind(id)
            .bind(imp.status.as_str())
            .bind(imp.journal_entry_id)
            .bind(imp.matched_at)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((id, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let rejected_at = if imp.status == MatchStatus::Rejected {
        Some(imp.updated_at)
    } else {
        None
    };

    sqlx::query(
        "INSERT INTO transaction_matches (
             id, company_id, left_transaction_id, right_transaction_id,
             match_type, status, journal_entry_id, matched_at, rejected_at,
             created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.left_transaction_id)
    .bind(imp.right_transaction_id)
    .bind(imp.match_type.as_str())
    .bind(imp.status.as_str())
    .bind(imp.journal_entry_id)
    .bind(imp.matched_at)
    .bind(rejected_at)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}
