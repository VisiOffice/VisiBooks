//! Storage for CSV-to-live feed overlap review decisions (`feed_overlap_decisions`)
//! and persisted overlap holds (`feed_overlap_holds`, `feed_overlap_candidates`).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::Provider;
use visibooks_domain::feed_overlap::{
    DATE_WINDOW_DAYS, OverlapDecisionKind, OverlapHoldStatus, RESOLUTION_FEED_OVERLAP_DUPLICATE, RESOLUTION_PRE_LEDGER,
};

use crate::bank_transactions::{self, ImportedTransaction};
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// One persisted human overlap review decision in `feed_overlap_decisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedOverlapDecision {
    pub id: Uuid,
    pub incoming_transaction_id: Uuid,
    pub original_transaction_id: Option<Uuid>,
    pub actor_id: Option<Uuid>,
    pub decision: OverlapDecisionKind,
    pub snapshot_digest: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One persisted overlap hold row in `feed_overlap_holds`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedOverlapHold {
    pub incoming_transaction_id: Uuid,
    pub feed_account_id: Uuid,
    pub account_id: Uuid,
    pub hold_status: OverlapHoldStatus,
    pub evidence_digest: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// One pending, unposted live-feed transaction paired with its persisted hold
/// state (if any).
#[derive(Debug, Clone)]
pub struct PendingOverlapPageRow {
    pub transaction: ImportedTransaction,
    pub hold_status: Option<OverlapHoldStatus>,
}

/// Parameters for creating or updating a [`FeedOverlapDecision`].
pub struct UpsertDecision<'a> {
    pub incoming_transaction_id: Uuid,
    pub original_transaction_id: Option<Uuid>,
    pub actor_id: Option<Uuid>,
    pub decision: OverlapDecisionKind,
    pub snapshot_digest: &'a str,
}

/// Parameters for importing one Rails `books_feed_overlap_decisions` row.
pub struct ImportDecisionRow<'a> {
    pub incoming_transaction_id: Uuid,
    pub original_transaction_id: Option<Uuid>,
    pub actor_id: Option<Uuid>,
    pub decision: OverlapDecisionKind,
    pub snapshot_digest: &'a str,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateIncomingDecision,
    OriginalAlreadyExcluded,
    InvalidDecisionConstraint,
    ForeignKeyViolation(String),
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateIncomingDecision => f.write_str("a decision already exists for this incoming row"),
            WriteError::OriginalAlreadyExcluded => {
                f.write_str("this CSV original was already claimed by another exclusion")
            }
            WriteError::InvalidDecisionConstraint => f.write_str("invalid overlap decision constraint"),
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
                Some("feed_overlap_decisions_original_excluded_unique") => return WriteError::OriginalAlreadyExcluded,
                Some("feed_overlap_decisions_incoming_unique") => return WriteError::DuplicateIncomingDecision,
                _ => {}
            },
            Some("23503") => {
                return WriteError::ForeignKeyViolation(db_err.constraint().unwrap_or("unknown").to_owned());
            }
            Some("23514") => return WriteError::InvalidDecisionConstraint,
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

const DECISION_COLS: &str = "id, incoming_transaction_id, original_transaction_id, actor_id, \
     decision, snapshot_digest, created_at, updated_at";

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
         t.created_at,
         t.updated_at";

fn decision_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<FeedOverlapDecision> {
    let raw_decision: &str = r.get("decision");
    let decision = OverlapDecisionKind::parse(raw_decision)
        .ok_or_else(|| anyhow::anyhow!("invalid feed_overlap_decisions.decision in db: {raw_decision}"))?;
    Ok(FeedOverlapDecision {
        id: r.get("id"),
        incoming_transaction_id: r.get("incoming_transaction_id"),
        original_transaction_id: r.get("original_transaction_id"),
        actor_id: r.get("actor_id"),
        decision,
        snapshot_digest: r.get("snapshot_digest"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn hold_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<FeedOverlapHold> {
    let raw_status: &str = r.get("hold_status");
    let hold_status = OverlapHoldStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid feed_overlap_holds.hold_status in db: {raw_status}"))?;
    Ok(FeedOverlapHold {
        incoming_transaction_id: r.get("incoming_transaction_id"),
        feed_account_id: r.get("feed_account_id"),
        account_id: r.get("account_id"),
        hold_status,
        evidence_digest: r.get("evidence_digest"),
        updated_at: r.get("updated_at"),
    })
}

fn txn_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ImportedTransaction> {
    let raw_provider: &str = r.get("provider");
    let provider =
        Provider::parse(raw_provider).ok_or_else(|| anyhow::anyhow!("invalid provider in db: {raw_provider}"))?;
    let raw_status: &str = r.get("status");
    let status = TransactionStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid imported_transactions.status in db: {raw_status}"))?;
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
        applied_rule_id: None,
        applied_rule_name: None,
        applied_rule_version: None,
        applied_rule_version_id: None,
        categorization_attribution: None,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

// ── Locking helpers (canonical lock order: accounts -> feed_accounts -> txns) ─

/// Locks a GL account row `FOR UPDATE` to serialize overlap decisions and
/// restores across all feeds mapped to that GL account.
pub async fn lock_account(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(account_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

/// Locks all CSV feed accounts currently mapped to `account_id` in deterministic
/// `id ASC` order.
pub async fn lock_csv_feeds_for_account(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT fa.id
         FROM feed_accounts fa
         JOIN connections c ON c.id = fa.connection_id
         WHERE fa.account_id = $1
           AND c.provider = 'csv'
         ORDER BY fa.id ASC
         FOR UPDATE OF fa",
    )
    .bind(account_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Locks a single `feed_accounts` row `FOR UPDATE`.
pub async fn lock_feed_account(tx: &mut Tx, feed_account_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT id FROM feed_accounts WHERE id = $1 FOR UPDATE")
        .bind(feed_account_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

/// Locks `imported_transactions` rows in deterministic `id ASC` order.
pub async fn lock_transactions_ordered(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id
         FROM imported_transactions
         WHERE id = ANY($1)
         ORDER BY id ASC
         FOR UPDATE",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

// ── Preview pagination and candidate queries ──────────────────────────────────

/// Scans at most `page_size` pending, unposted rows on `feed_account_id` with
/// `id > after` ordered by `id ASC`, left-joined with persisted
/// `feed_overlap_holds` state. Returns `(rows, next_after)` where `next_after`
/// is `Some` whenever more pending unposted rows remain beyond this page.
pub async fn list_pending_page_for_feed(
    tx: &mut Tx,
    feed_account_id: Uuid,
    after: Option<Uuid>,
    page_size: usize,
) -> anyhow::Result<(Vec<PendingOverlapPageRow>, Option<Uuid>)> {
    let fetch_limit = (page_size as i64).saturating_add(1);
    let sql = format!(
        "{TXN_SELECT},
         h.hold_status AS hold_status
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         JOIN connections c ON c.id = t.connection_id
         LEFT JOIN contacts ct ON ct.id = t.contact_id
         LEFT JOIN feed_overlap_holds h ON h.incoming_transaction_id = t.id
         WHERE t.feed_account_id = $1
           AND t.status = 'pending'
           AND t.journal_entry_id IS NULL
           AND ($2::uuid IS NULL OR t.id > $2)
         ORDER BY t.id ASC
         LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(feed_account_id)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;

    let mut items = Vec::with_capacity(rows.len().min(page_size));
    for r in &rows {
        let transaction = txn_from_row(r)?;
        let raw_hold: Option<&str> = r.get("hold_status");
        let hold_status = match raw_hold {
            None => None,
            Some(s) => Some(
                OverlapHoldStatus::parse(s)
                    .ok_or_else(|| anyhow::anyhow!("invalid feed_overlap_holds.hold_status in db: {s}"))?,
            ),
        };
        items.push(PendingOverlapPageRow {
            transaction,
            hold_status,
        });
    }

    let next_after = if items.len() > page_size {
        items.truncate(page_size);
        items.last().map(|r| r.transaction.id)
    } else {
        None
    };

    Ok((items, next_after))
}

/// Fetches up to `limit` CSV candidate rows mapped to `account_id` matching
/// `incoming`'s exact signed amount, currency, and `±3`-day window, excluding
/// ordinary ignored rows (but keeping `pre_ledger` ignored rows) and excluding
/// any CSV original already claimed by another `exclude` decision.
///
/// Ordered deterministically by `(posted_on ASC, id ASC)`.
pub async fn list_candidates_for_incoming(
    tx: &mut Tx,
    account_id: Uuid,
    incoming_id: Uuid,
    posted_on: NaiveDate,
    amount_cents: Cents,
    currency: &str,
    limit: usize,
) -> anyhow::Result<Vec<ImportedTransaction>> {
    let window = DATE_WINDOW_DAYS as i32;
    let sql = format!(
        "{TXN_SELECT}
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         JOIN connections c ON c.id = t.connection_id
         LEFT JOIN contacts ct ON ct.id = t.contact_id
         WHERE c.provider = 'csv'
           AND fa.account_id = $1
           AND t.amount_cents = $2
           AND t.currency = $3
           AND t.posted_on BETWEEN ($4::date - $5::integer) AND ($4::date + $5::integer)
           AND (t.status <> 'ignored' OR t.resolution_type = $6)
           AND t.id <> $7
           AND NOT EXISTS (
               SELECT 1
               FROM feed_overlap_decisions d
               WHERE d.decision = 'exclude'
                 AND d.original_transaction_id = t.id
                 AND d.incoming_transaction_id <> $7
           )
         ORDER BY t.posted_on ASC, t.id ASC
         LIMIT $8"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(amount_cents.0)
        .bind(currency)
        .bind(posted_on)
        .bind(window)
        .bind(RESOLUTION_PRE_LEDGER)
        .bind(incoming_id)
        .bind(limit as i64)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter().map(txn_from_row).collect()
}

// ── Exclusion blockers ────────────────────────────────────────────────────────

/// Lists all linked-record blockers preventing exclusion of `incoming_id`.
///
/// Checks every blocking table that currently exists in VisiBooks; tables from
/// unbuilt Rails features are documented with `SEAM(...)` comments below.
pub async fn list_exclusion_blockers(tx: &mut Tx, incoming_id: Uuid) -> anyhow::Result<Vec<String>> {
    let row = sqlx::query(
        "SELECT
            EXISTS (
                SELECT 1
                FROM transaction_matches m
                WHERE m.status IN ('suggested', 'confirmed')
                  AND (m.left_transaction_id = $1 OR m.right_transaction_id = $1)
            ) AS has_transfer_match,
            EXISTS (
                SELECT 1
                FROM transaction_postings tp
                WHERE tp.imported_transaction_id = $1
            ) AS has_posting_history,
            EXISTS (
                SELECT 1
                FROM loan_payments lp
                WHERE lp.imported_transaction_id = $1
            ) AS has_loan_payment,
            EXISTS (
                SELECT 1
                FROM clearing_settlements cs
                WHERE cs.imported_transaction_id = $1
            ) AS has_clearing_settlement,
            EXISTS (
                SELECT 1
                FROM attachments a
                WHERE a.record_type = 'imported_transaction'
                  AND a.record_id = $1
            ) AS has_attachment,
            EXISTS (
                SELECT 1
                FROM agent_proposals p
                WHERE p.status = 'pending'
                  AND (
                      (
                          p.kind = 'categorization'
                          AND EXISTS (
                              SELECT 1
                              FROM jsonb_array_elements(COALESCE(p.payload->'items', '[]'::jsonb)) item
                              WHERE item->>'transaction_id' = $1::text
                          )
                      )
                      OR (
                          p.kind = 'transfer_link'
                          AND (
                              p.payload->>'left_transaction_id' = $1::text
                              OR p.payload->>'right_transaction_id' = $1::text
                          )
                      )
                  )
            ) AS has_agent_proposal",
    )
    .bind(incoming_id)
    .fetch_one(&mut **tx)
    .await?;

    let mut blockers = Vec::new();
    if row.get::<bool, _>("has_transfer_match") {
        blockers.push("transfer match".to_owned());
    }
    if row.get::<bool, _>("has_posting_history") {
        // Covers durable posting history as well as rule / merchant-mapping
        // lineage stored on `transaction_postings`.
        blockers.push("posting history".to_owned());
    }
    if row.get::<bool, _>("has_loan_payment") {
        blockers.push("loan payment".to_owned());
    }
    if row.get::<bool, _>("has_clearing_settlement") {
        blockers.push("clearing settlement".to_owned());
    }
    if row.get::<bool, _>("has_attachment") {
        blockers.push("attachment".to_owned());
    }
    if row.get::<bool, _>("has_agent_proposal") {
        blockers.push("agent proposal".to_owned());
    }

    // SEAM(receipts): check `receipt_documents` ("receipt") once receipt OCR/documents land.
    // SEAM(#54): check `ai_suggestions` ("AI suggestion") once batch AI suggestions land.
    // SEAM(checks): check `checks` ("check") once printed checks land.
    // SEAM(#74/#86): check `payment_matches` ("payment match") once customer/vendor payment matching lands.
    // SEAM(payroll): check `payroll_cash_matches` ("payroll match") once payroll matching lands.
    // SEAM(allocations): check `transaction_allocations` ("allocation") once owner allocations land.
    // Issue #59 intentionally does not add a `payouts` table: settled Stripe
    // Connect payouts are already protected above by `has_clearing_settlement`
    // and `has_posting_history`.

    Ok(blockers)
}

// ── Decisions CRUD & transaction status mutations ─────────────────────────────

pub async fn find_decision_for_incoming(
    tx: &mut Tx,
    incoming_transaction_id: Uuid,
) -> anyhow::Result<Option<FeedOverlapDecision>> {
    let sql = format!("SELECT {DECISION_COLS} FROM feed_overlap_decisions WHERE incoming_transaction_id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(incoming_transaction_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decision_from_row).transpose()
}

pub async fn upsert_decision(
    tx: &mut Tx,
    company_id: Uuid,
    input: &UpsertDecision<'_>,
    now: DateTime<Utc>,
) -> Result<FeedOverlapDecision, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO feed_overlap_decisions (
             id, company_id, incoming_transaction_id, original_transaction_id,
             actor_id, decision, snapshot_digest, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         ON CONFLICT (company_id, incoming_transaction_id) DO UPDATE
         SET original_transaction_id = EXCLUDED.original_transaction_id,
             actor_id = EXCLUDED.actor_id,
             decision = EXCLUDED.decision,
             snapshot_digest = EXCLUDED.snapshot_digest,
             updated_at = EXCLUDED.updated_at
         RETURNING {DECISION_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.incoming_transaction_id)
        .bind(input.original_transaction_id)
        .bind(input.actor_id)
        .bind(input.decision.as_str())
        .bind(input.snapshot_digest)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;

    decision_from_row(&row).map_err(WriteError::Db)
}

pub async fn delete_decision_for_incoming(
    tx: &mut Tx,
    incoming_transaction_id: Uuid,
) -> anyhow::Result<Option<FeedOverlapDecision>> {
    let sql =
        format!("DELETE FROM feed_overlap_decisions WHERE incoming_transaction_id = $1 RETURNING {DECISION_COLS}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(incoming_transaction_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decision_from_row).transpose()
}

/// Sets a pending incoming transaction to `ignored` with
/// `resolution_type = 'feed_overlap_duplicate'`.
pub async fn mark_transaction_excluded(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, bank_transactions::WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET status = 'ignored',
             resolution_type = $2,
             updated_at = $3
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(RESOLUTION_FEED_OVERLAP_DUPLICATE)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| bank_transactions::WriteError::Db(e.into()))?;

    if updated.is_none() {
        return Ok(None);
    }
    bank_transactions::get(tx, id)
        .await
        .map_err(bank_transactions::WriteError::Db)
}

/// Clears `resolution_type = 'feed_overlap_duplicate'` on a pending row when
/// saving a `keep` decision.
pub async fn clear_overlap_resolution_type(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, bank_transactions::WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET resolution_type = NULL,
             updated_at = $2
         WHERE id = $1
           AND resolution_type = $3
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .bind(RESOLUTION_FEED_OVERLAP_DUPLICATE)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| bank_transactions::WriteError::Db(e.into()))?;

    if updated.is_none() {
        return Ok(None);
    }
    bank_transactions::get(tx, id)
        .await
        .map_err(bank_transactions::WriteError::Db)
}

/// Restores an ignored transaction to `pending`, clearing `resolution_type`
/// only when it is `'feed_overlap_duplicate'`.
pub async fn restore_transaction_clearing_overlap(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ImportedTransaction>, bank_transactions::WriteError> {
    let updated = sqlx::query(
        "UPDATE imported_transactions
         SET status = 'pending',
             resolution_type = CASE
                 WHEN resolution_type = $3 THEN NULL
                 ELSE resolution_type
             END,
             updated_at = $2
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .bind(RESOLUTION_FEED_OVERLAP_DUPLICATE)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| bank_transactions::WriteError::Db(e.into()))?;

    if updated.is_none() {
        return Ok(None);
    }
    bank_transactions::get(tx, id)
        .await
        .map_err(bank_transactions::WriteError::Db)
}

// ── Persisted overlap holds ───────────────────────────────────────────────────

/// Lists only `feed_overlap_holds` rows whose evidence changed since the last
/// digest evaluation (`hold_status = 'dirty'`).
pub async fn list_dirty_holds(tx: &mut Tx) -> anyhow::Result<Vec<FeedOverlapHold>> {
    let rows = sqlx::query(
        "SELECT incoming_transaction_id, feed_account_id, account_id,
                hold_status, evidence_digest, updated_at
         FROM feed_overlap_holds
         WHERE hold_status = 'dirty'
         ORDER BY incoming_transaction_id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(hold_from_row).collect()
}

/// Lists all persisted overlap holds for the current company (for diagnostics
/// and tests).
pub async fn list_holds(tx: &mut Tx) -> anyhow::Result<Vec<FeedOverlapHold>> {
    let rows = sqlx::query(
        "SELECT incoming_transaction_id, feed_account_id, account_id,
                hold_status, evidence_digest, updated_at
         FROM feed_overlap_holds
         ORDER BY incoming_transaction_id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(hold_from_row).collect()
}

/// Updates a persisted hold's evaluated status (`held` or `kept`) and its
/// corresponding `evidence_digest`.
pub async fn set_hold_status(
    tx: &mut Tx,
    incoming_transaction_id: Uuid,
    hold_status: OverlapHoldStatus,
    evidence_digest: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE feed_overlap_holds
         SET hold_status = $2,
             evidence_digest = $3,
             updated_at = $4
         WHERE incoming_transaction_id = $1",
    )
    .bind(incoming_transaction_id)
    .bind(hold_status.as_str())
    .bind(evidence_digest)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// Cheap persisted query returning both sides of every unresolved overlap:
/// - every live `incoming_transaction_id` with `hold_status = 'held'`, and
/// - every `pending` CSV `candidate_transaction_id` linked to a `'held'` row.
pub async fn list_held_deferred_transaction_ids(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT txn_id
         FROM (
             SELECT h.incoming_transaction_id AS txn_id
             FROM feed_overlap_holds h
             WHERE h.hold_status = 'held'
             UNION
             SELECT c.candidate_transaction_id AS txn_id
             FROM feed_overlap_holds h
             JOIN feed_overlap_candidates c
               ON c.company_id = h.company_id
              AND c.incoming_transaction_id = h.incoming_transaction_id
             JOIN imported_transactions orig
               ON orig.company_id = c.company_id
              AND orig.id = c.candidate_transaction_id
             WHERE h.hold_status = 'held'
               AND orig.status = 'pending'
         ) deferred
         ORDER BY txn_id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows.into_iter().map(|r| r.get("txn_id")).collect())
}

// ── Rails importer upsert ─────────────────────────────────────────────────────

/// Idempotently upserts one Rails `books_feed_overlap_decisions` row inside a
/// savepoint so constraint conflicts can be flagged by the importer without
/// aborting the company transaction.
pub async fn upsert_decision_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportDecisionRow<'_>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(target_id) = existing_id {
        let cur = sqlx::query(
            "SELECT incoming_transaction_id, original_transaction_id, actor_id,
                    decision, snapshot_digest
             FROM feed_overlap_decisions
             WHERE id = $1",
        )
        .bind(target_id)
        .fetch_optional(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;

        if let Some(row) = cur {
            let cur_incoming: Uuid = row.get("incoming_transaction_id");
            let cur_original: Option<Uuid> = row.get("original_transaction_id");
            let cur_actor: Option<Uuid> = row.get("actor_id");
            let cur_decision: String = row.get("decision");
            let cur_digest: String = row.get("snapshot_digest");

            if cur_incoming == imp.incoming_transaction_id
                && cur_original == imp.original_transaction_id
                && cur_actor == imp.actor_id
                && cur_decision == imp.decision.as_str()
                && cur_digest == imp.snapshot_digest
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((target_id, UpsertOutcome::Unchanged));
            }

            sqlx::query(
                "UPDATE feed_overlap_decisions
                 SET incoming_transaction_id = $2,
                     original_transaction_id = $3,
                     actor_id = $4,
                     decision = $5,
                     snapshot_digest = $6,
                     updated_at = $7
                 WHERE id = $1",
            )
            .bind(target_id)
            .bind(imp.incoming_transaction_id)
            .bind(imp.original_transaction_id)
            .bind(imp.actor_id)
            .bind(imp.decision.as_str())
            .bind(imp.snapshot_digest)
            .bind(imp.updated_at)
            .execute(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;

            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((target_id, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO feed_overlap_decisions (
             id, company_id, incoming_transaction_id, original_transaction_id,
             actor_id, decision, snapshot_digest, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.incoming_transaction_id)
    .bind(imp.original_transaction_id)
    .bind(imp.actor_id)
    .bind(imp.decision.as_str())
    .bind(imp.snapshot_digest)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *sp)
    .await
    .map_err(map_sqlx_err)?;

    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((id, UpsertOutcome::Inserted))
}
