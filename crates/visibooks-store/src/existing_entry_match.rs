//! Store queries for matching an imported bank/card transaction to an existing
//! posted journal entry (issue #56).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. "Already claimed" is evaluated per feed GL account so an
//! inter-account entry (e.g. checking -> credit card payment) can be claimed
//! once by each side's feed, while two rows on the same GL account cannot claim
//! the same entry.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::existing_entry_match::{
    MatchDecision, MatchEntryInput, MatchEntryLine, MatchTransactionInput, evaluate_match, match_date_window,
    required_line_side_and_amount,
};
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryStatus, EntryType, Side};

use crate::Tx;
use crate::bank_transactions::ImportedTransaction;
use crate::journal::AccountSummary;

/// One candidate journal entry hydrated with its totals, account summaries,
/// date distance from the bank row, and pure `MATCH_EXISTING_ENTRY_V1`
/// eligibility decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluatedMatchCandidate {
    pub id: Uuid,
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub source: EntrySource,
    pub kind: EntryKind,
    pub contact_id: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub total_debits: Cents,
    pub total_credits: Cents,
    pub account_summaries: Vec<AccountSummary>,
    pub date_distance_days: i64,
    pub decision: MatchDecision,
}

/// Returns true if `journal_entry_id` is already claimed by another imported
/// transaction whose feed account maps to `feed_gl_account_id` (via an active
/// `transaction_postings` link or an `imported_transactions.journal_entry_id`
/// reference), excluding `excluding_transaction_id`.
pub async fn is_claimed_on_gl_account(
    tx: &mut Tx,
    journal_entry_id: Uuid,
    feed_gl_account_id: Uuid,
    excluding_transaction_id: Uuid,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT (
             EXISTS (
                 SELECT 1
                 FROM transaction_postings tp
                 JOIN imported_transactions other_t ON other_t.id = tp.imported_transaction_id
                 JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                 WHERE tp.journal_entry_id = $1
                   AND tp.lifecycle_status = 'active'
                   AND other_fa.account_id = $2
                   AND other_t.id <> $3
             )
             OR EXISTS (
                 SELECT 1
                 FROM imported_transactions other_t
                 JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                 WHERE other_t.journal_entry_id = $1
                   AND other_fa.account_id = $2
                   AND other_t.id <> $3
             )
         ) AS claimed",
    )
    .bind(journal_entry_id)
    .bind(feed_gl_account_id)
    .bind(excluding_transaction_id)
    .fetch_one(&mut **tx)
    .await?;

    Ok(row.get("claimed"))
}

struct CandidateHeader {
    id: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    memo: Option<String>,
    status: EntryStatus,
    entry_type: EntryType,
    source: EntrySource,
    kind: EntryKind,
    contact_id: Option<Uuid>,
    posted_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    date_distance_days: i64,
    claimed_on_feed_gl_account: bool,
}

fn header_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CandidateHeader> {
    let raw_status: &str = r.get("status");
    let status = EntryStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid journal entry status in db: {raw_status}"))?;
    let raw_type: &str = r.get("entry_type");
    let entry_type =
        EntryType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
    let raw_source: &str = r.get("source");
    let source =
        EntrySource::parse(raw_source).ok_or_else(|| anyhow::anyhow!("invalid journal source in db: {raw_source}"))?;
    let raw_kind: &str = r.get("kind");
    let kind = EntryKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid journal kind in db: {raw_kind}"))?;

    Ok(CandidateHeader {
        id: r.get("id"),
        period_id: r.get("period_id"),
        entry_date: r.get("entry_date"),
        memo: r.get("memo"),
        status,
        entry_type,
        source,
        kind,
        contact_id: r.get("contact_id"),
        posted_at: r.get("posted_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        date_distance_days: r.get("date_distance_days"),
        claimed_on_feed_gl_account: r.get("claimed_on_feed_gl_account"),
    })
}

/// Lists up to `limit` match candidate journal entries for `txn`, ordered
/// closest date first (`ABS(entry_date - posted_on) ASC, entry_date ASC, id ASC`),
/// each evaluated through the pure `MATCH_EXISTING_ENTRY_V1` domain rules.
///
/// When `include_ineligible` is `false` (default), returns only eligible
/// candidates (posted, ±7 days, matching line on the feed's GL account on the
/// right side for exact `|amount|`, not already claimed on the same GL account),
/// returning an empty list when the row is not pending or its feed account is
/// unmapped.
///
/// When `include_ineligible` is `true`, returns up to `limit` entries touching
/// the feed's GL account ordered closest date first, each carrying its
/// `eligible` flag and `reasons`.
pub async fn list_candidates(
    tx: &mut Tx,
    company_id: Uuid,
    txn: &ImportedTransaction,
    limit: usize,
    include_ineligible: bool,
) -> anyhow::Result<Vec<EvaluatedMatchCandidate>> {
    let Some(feed_gl_account_id) = txn.feed_account_gl_account_id else {
        return Ok(Vec::new());
    };

    let rows = if !include_ineligible {
        if txn.status != TransactionStatus::Pending {
            return Ok(Vec::new());
        }
        let Some((req_side, req_amount)) = required_line_side_and_amount(txn.amount_cents) else {
            return Ok(Vec::new());
        };
        let (min_date, max_date) = match_date_window(txn.posted_on);

        sqlx::query(
            "SELECT je.id,
                    je.period_id,
                    je.entry_date,
                    je.memo,
                    je.status,
                    je.entry_type,
                    je.source,
                    je.kind,
                    je.contact_id,
                    je.posted_at,
                    je.created_at,
                    je.updated_at,
                    ABS(je.entry_date - $1::date)::bigint AS date_distance_days,
                    FALSE AS claimed_on_feed_gl_account
             FROM journal_entries je
             WHERE je.status = 'posted'
               AND je.entry_date >= $2
               AND je.entry_date <= $3
               AND EXISTS (
                   SELECT 1
                   FROM journal_lines jl
                   WHERE jl.journal_entry_id = je.id
                     AND jl.account_id = $4
                     AND jl.side = $5
                     AND jl.amount_cents = $6
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM transaction_postings tp
                   JOIN imported_transactions other_t ON other_t.id = tp.imported_transaction_id
                   JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                   WHERE tp.journal_entry_id = je.id
                     AND tp.lifecycle_status = 'active'
                     AND other_fa.account_id = $4
                     AND other_t.id <> $7
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM imported_transactions other_t
                   JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                   WHERE other_t.journal_entry_id = je.id
                     AND other_fa.account_id = $4
                     AND other_t.id <> $7
               )
             ORDER BY ABS(je.entry_date - $1::date) ASC, je.entry_date ASC, je.id ASC
             LIMIT $8",
        )
        .bind(txn.posted_on)
        .bind(min_date)
        .bind(max_date)
        .bind(feed_gl_account_id)
        .bind(req_side.as_str())
        .bind(req_amount.0)
        .bind(txn.id)
        .bind(limit as i64)
        .fetch_all(&mut **tx)
        .await?
    } else {
        sqlx::query(
            "SELECT je.id,
                    je.period_id,
                    je.entry_date,
                    je.memo,
                    je.status,
                    je.entry_type,
                    je.source,
                    je.kind,
                    je.contact_id,
                    je.posted_at,
                    je.created_at,
                    je.updated_at,
                    ABS(je.entry_date - $1::date)::bigint AS date_distance_days,
                    (
                        EXISTS (
                            SELECT 1
                            FROM transaction_postings tp
                            JOIN imported_transactions other_t ON other_t.id = tp.imported_transaction_id
                            JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                            WHERE tp.journal_entry_id = je.id
                              AND tp.lifecycle_status = 'active'
                              AND other_fa.account_id = $2
                              AND other_t.id <> $3
                        )
                        OR EXISTS (
                            SELECT 1
                            FROM imported_transactions other_t
                            JOIN feed_accounts other_fa ON other_fa.id = other_t.feed_account_id
                            WHERE other_t.journal_entry_id = je.id
                              AND other_fa.account_id = $2
                              AND other_t.id <> $3
                        )
                    ) AS claimed_on_feed_gl_account
             FROM journal_entries je
             WHERE EXISTS (
                 SELECT 1
                 FROM journal_lines jl
                 WHERE jl.journal_entry_id = je.id
                   AND jl.account_id = $2
             )
             ORDER BY ABS(je.entry_date - $1::date) ASC, je.entry_date ASC, je.id ASC
             LIMIT $4",
        )
        .bind(txn.posted_on)
        .bind(feed_gl_account_id)
        .bind(txn.id)
        .bind(limit as i64)
        .fetch_all(&mut **tx)
        .await?
    };

    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let headers: Vec<CandidateHeader> = rows.iter().map(header_from_row).collect::<anyhow::Result<_>>()?;
    let entry_ids: Vec<Uuid> = headers.iter().map(|h| h.id).collect();

    let line_rows = sqlx::query(
        "SELECT jl.journal_entry_id, jl.account_id, jl.side, jl.amount_cents,
                a.number AS account_number, a.name AS account_name
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.journal_entry_id = ANY($1)
         ORDER BY jl.position ASC, jl.id ASC",
    )
    .bind(&entry_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut lines_by_entry: HashMap<Uuid, Vec<MatchEntryLine>> = HashMap::new();
    let mut totals_by_entry: HashMap<Uuid, (Cents, Cents)> = HashMap::new();
    let mut accounts_by_entry: HashMap<Uuid, Vec<AccountSummary>> = HashMap::new();

    for r in line_rows {
        let entry_id: Uuid = r.get("journal_entry_id");
        let account_id: Uuid = r.get("account_id");
        let raw_side: &str = r.get("side");
        let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
        let amount = Cents(r.get("amount_cents"));

        lines_by_entry.entry(entry_id).or_default().push(MatchEntryLine {
            account_id,
            side,
            amount,
        });

        let totals = totals_by_entry.entry(entry_id).or_insert((Cents::ZERO, Cents::ZERO));
        match side {
            Side::Debit => totals.0 += amount,
            Side::Credit => totals.1 += amount,
        }

        let summaries = accounts_by_entry.entry(entry_id).or_default();
        if !summaries.iter().any(|s| s.id == account_id) {
            summaries.push(AccountSummary {
                id: account_id,
                number: r.get("account_number"),
                name: r.get("account_name"),
            });
        }
    }

    let txn_input = MatchTransactionInput {
        id: txn.id,
        company_id,
        status: txn.status,
        posted_on: txn.posted_on,
        amount_cents: txn.amount_cents,
        feed_gl_account_id: txn.feed_account_gl_account_id,
    };

    let mut out = Vec::with_capacity(headers.len());
    for h in headers {
        let entry_lines = lines_by_entry.remove(&h.id).unwrap_or_default();
        let (total_debits, total_credits) = totals_by_entry.remove(&h.id).unwrap_or((Cents::ZERO, Cents::ZERO));
        let account_summaries = accounts_by_entry.remove(&h.id).unwrap_or_default();

        let entry_input = MatchEntryInput {
            id: h.id,
            company_id,
            status: h.status,
            entry_date: h.entry_date,
            lines: entry_lines,
            claimed_on_feed_gl_account: h.claimed_on_feed_gl_account,
        };
        let decision = evaluate_match(&txn_input, &entry_input);
        if !include_ineligible && !decision.is_eligible() {
            continue;
        }

        out.push(EvaluatedMatchCandidate {
            id: h.id,
            period_id: h.period_id,
            entry_date: h.entry_date,
            memo: h.memo,
            status: h.status,
            entry_type: h.entry_type,
            source: h.source,
            kind: h.kind,
            contact_id: h.contact_id,
            posted_at: h.posted_at,
            created_at: h.created_at,
            updated_at: h.updated_at,
            total_debits,
            total_credits,
            account_summaries,
            date_distance_days: h.date_distance_days,
            decision,
        });
    }

    Ok(out)
}
