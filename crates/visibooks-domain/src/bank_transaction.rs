//! Imported bank/card transactions: statuses, allowed transitions, durable
//! posting-link lifecycle, cursor pagination, and pure suggestion engines.
//!
//! Pure domain rules: no I/O, no clock, and no database.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::connection::Provider;

/// Maximum number of explicit transaction IDs accepted by list, suggestions,
/// and bulk commands.
pub const MAX_TRANSACTION_IDS: usize = 1_000;

/// Default page size for `bank_transaction.list`.
pub const DEFAULT_LIST_LIMIT: usize = 100;

/// Maximum page size for `bank_transaction.list`.
pub const MAX_LIST_LIMIT: usize = 500;

/// Maximum character length for transaction memos.
pub const MAX_MEMO_CHARS: usize = 500;

/// Maximum character length for a sign-flip correction reason.
pub const MAX_INVERT_REASON_CHARS: usize = 500;

/// Maximum calendar-day distance between a posted check journal entry and a
/// pending negative bank transaction for `check_match`.
pub const CHECK_MATCH_MAX_DAYS: i64 = 30;

/// End reason recorded on `transaction_postings` when unlinked via
/// `bank_transaction.unlink` or `bank_transaction.bulk_unlink`.
pub const END_REASON_TRANSACTION_UNLINKED: &str = "transaction_unlinked";

/// Lifecycle status of an imported bank/card transaction row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionStatus {
    /// Sitting in the bank inbox awaiting categorization, match, ignore, or resolution.
    Pending,
    /// Categorized into a journal entry owned by this bank transaction.
    Categorized,
    /// Matched to an independently existing journal entry (check, transfer, manual entry, etc.).
    Matched,
    /// Explicitly excluded from the inbox without posting to the ledger.
    Ignored,
    /// Personal owner-ledger allocation resolved across companies.
    Resolved,
}

impl TransactionStatus {
    pub const ALL: [TransactionStatus; 5] = [
        TransactionStatus::Pending,
        TransactionStatus::Categorized,
        TransactionStatus::Matched,
        TransactionStatus::Ignored,
        TransactionStatus::Resolved,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            TransactionStatus::Pending => "pending",
            TransactionStatus::Categorized => "categorized",
            TransactionStatus::Matched => "matched",
            TransactionStatus::Ignored => "ignored",
            TransactionStatus::Resolved => "resolved",
        }
    }

    pub fn parse(s: &str) -> Option<TransactionStatus> {
        Some(match s {
            "pending" => TransactionStatus::Pending,
            "categorized" => TransactionStatus::Categorized,
            "matched" => TransactionStatus::Matched,
            "ignored" => TransactionStatus::Ignored,
            "resolved" => TransactionStatus::Resolved,
            _ => return None,
        })
    }

    /// Whether transitioning from `self` to `next` is permitted.
    ///
    /// Mirrors the database trigger `imported_transactions_guard_update`:
    /// staying in the same status is allowed (e.g. metadata edits), `pending`
    /// may transition to any status, and every non-pending status must return
    /// through `pending` before moving to another state.
    pub const fn can_transition_to(self, next: TransactionStatus) -> bool {
        matches!(
            (self, next),
            (a, b) if a as u8 == b as u8
        ) || matches!(self, TransactionStatus::Pending)
            || matches!(next, TransactionStatus::Pending)
    }

    /// Whether a row in this status requires a non-null `journal_entry_id`.
    pub const fn requires_journal_entry(self) -> bool {
        matches!(self, TransactionStatus::Categorized | TransactionStatus::Matched)
    }

    /// Whether a row in this status must have a null `journal_entry_id`.
    pub const fn forbids_journal_entry(self) -> bool {
        matches!(self, TransactionStatus::Pending | TransactionStatus::Ignored)
    }

    /// Whether this row owns its linked journal entry (so unlinking deletes a
    /// draft or reverses a posted entry, rather than merely detaching).
    pub const fn owns_journal_entry(self) -> bool {
        matches!(self, TransactionStatus::Categorized)
    }

    /// Whether this row may be ignored (`pending -> ignored`).
    pub const fn can_ignore(self) -> bool {
        matches!(self, TransactionStatus::Pending)
    }

    /// Whether this row may be restored (`ignored -> pending`).
    pub const fn can_restore(self) -> bool {
        matches!(self, TransactionStatus::Ignored)
    }

    /// Whether this row may be unlinked (`categorized | matched -> pending`).
    pub const fn can_unlink(self) -> bool {
        matches!(self, TransactionStatus::Categorized | TransactionStatus::Matched)
    }

    /// Whether this row's amount sign may be inverted (`pending` only).
    pub const fn can_invert(self) -> bool {
        matches!(self, TransactionStatus::Pending)
    }

    /// Whether this row may be hard-deleted given whether any durable posting
    /// history exists for it.
    pub const fn can_delete(self, has_posting_history: bool) -> bool {
        matches!(self, TransactionStatus::Pending | TransactionStatus::Ignored) && !has_posting_history
    }
}

impl fmt::Display for TransactionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TransactionStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown transaction status '{s}'"))
    }
}

/// Lifecycle state of a durable `transaction_postings` lineage link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostingLifecycleStatus {
    Active,
    Reversed,
    Voided,
}

impl PostingLifecycleStatus {
    pub const ALL: [PostingLifecycleStatus; 3] = [
        PostingLifecycleStatus::Active,
        PostingLifecycleStatus::Reversed,
        PostingLifecycleStatus::Voided,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PostingLifecycleStatus::Active => "active",
            PostingLifecycleStatus::Reversed => "reversed",
            PostingLifecycleStatus::Voided => "voided",
        }
    }

    pub fn parse(s: &str) -> Option<PostingLifecycleStatus> {
        Some(match s {
            "active" => PostingLifecycleStatus::Active,
            "reversed" => PostingLifecycleStatus::Reversed,
            "voided" => PostingLifecycleStatus::Voided,
            _ => return None,
        })
    }

    /// Posting links are append-only and transition at most once from `active`
    /// to either `reversed` or `voided`.
    pub const fn can_transition_to(self, next: PostingLifecycleStatus) -> bool {
        matches!(
            (self, next),
            (
                PostingLifecycleStatus::Active,
                PostingLifecycleStatus::Reversed | PostingLifecycleStatus::Voided
            )
        )
    }

    /// Terminal lifecycle status when ending a posting link: `reversed` if the
    /// linked journal entry is (or became) reversed, otherwise `voided`.
    pub const fn terminal_for(entry_is_reversed: bool) -> PostingLifecycleStatus {
        if entry_is_reversed {
            PostingLifecycleStatus::Reversed
        } else {
            PostingLifecycleStatus::Voided
        }
    }
}

impl fmt::Display for PostingLifecycleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PostingLifecycleStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown posting lifecycle status '{s}'"))
    }
}

/// Domain validation and rule-refusal errors for imported bank transactions.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BankTransactionError {
    #[error("cannot transition transaction status from {from} to {to}")]
    InvalidStatusTransition {
        from: TransactionStatus,
        to: TransactionStatus,
    },
    #[error("only pending transactions can be ignored (current status: {0})")]
    CannotIgnore(TransactionStatus),
    #[error("only ignored transactions can be restored (current status: {0})")]
    CannotRestore(TransactionStatus),
    #[error("only categorized or matched transactions can be unlinked (current status: {0})")]
    CannotUnlink(TransactionStatus),
    #[error("only pending transactions can be inverted (current status: {0})")]
    CannotInvert(TransactionStatus),
    #[error("cannot invert a zero-amount transaction")]
    ZeroAmountInvert,
    #[error("only pending or ignored transactions can be deleted (current status: {0})")]
    CannotDeleteStatus(TransactionStatus),
    #[error("cannot delete a transaction that has durable posting history")]
    CannotDeleteWithPostingHistory,
    #[error("too many transaction ids: {provided} exceeds maximum of {max}")]
    TooManyIds { provided: usize, max: usize },
    #[error("from date ({from}) must be on or before to date ({to})")]
    InvalidDateRange { from: NaiveDate, to: NaiveDate },
    #[error("memo exceeds maximum length of {MAX_MEMO_CHARS} characters")]
    MemoTooLong,
    #[error("reason exceeds maximum length of {MAX_INVERT_REASON_CHARS} characters")]
    ReasonTooLong,
    #[error("invalid continuation cursor")]
    InvalidCursor,
}

impl BankTransactionError {
    pub const fn code(&self) -> &'static str {
        match self {
            BankTransactionError::InvalidStatusTransition { .. } => "invalid_status_transition",
            BankTransactionError::CannotIgnore(_) => "transaction_not_pending",
            BankTransactionError::CannotRestore(_) => "transaction_not_ignored",
            BankTransactionError::CannotUnlink(_) => "transaction_not_linked",
            BankTransactionError::CannotInvert(_) => "transaction_not_pending",
            BankTransactionError::ZeroAmountInvert => "zero_amount_cannot_invert",
            BankTransactionError::CannotDeleteStatus(_) => "cannot_delete_transaction",
            BankTransactionError::CannotDeleteWithPostingHistory => "transaction_has_posting_history",
            BankTransactionError::TooManyIds { .. } => "too_many_ids",
            BankTransactionError::InvalidDateRange { .. } => "invalid_date_range",
            BankTransactionError::MemoTooLong => "invalid_memo",
            BankTransactionError::ReasonTooLong => "invalid_reason",
            BankTransactionError::InvalidCursor => "invalid_cursor",
        }
    }
}

pub fn validate_transition(from: TransactionStatus, to: TransactionStatus) -> Result<(), BankTransactionError> {
    if from.can_transition_to(to) {
        Ok(())
    } else {
        Err(BankTransactionError::InvalidStatusTransition { from, to })
    }
}

pub fn validate_ignore(status: TransactionStatus) -> Result<(), BankTransactionError> {
    if status.can_ignore() {
        Ok(())
    } else {
        Err(BankTransactionError::CannotIgnore(status))
    }
}

pub fn validate_restore(status: TransactionStatus) -> Result<(), BankTransactionError> {
    if status.can_restore() {
        Ok(())
    } else {
        Err(BankTransactionError::CannotRestore(status))
    }
}

pub fn validate_unlink(status: TransactionStatus) -> Result<(), BankTransactionError> {
    if status.can_unlink() {
        Ok(())
    } else {
        Err(BankTransactionError::CannotUnlink(status))
    }
}

pub fn validate_invert(status: TransactionStatus, amount: Cents) -> Result<Cents, BankTransactionError> {
    if !status.can_invert() {
        return Err(BankTransactionError::CannotInvert(status));
    }
    if amount == Cents::ZERO {
        return Err(BankTransactionError::ZeroAmountInvert);
    }
    amount
        .0
        .checked_neg()
        .map(Cents)
        .ok_or(BankTransactionError::ZeroAmountInvert)
}

pub fn validate_delete(status: TransactionStatus, has_posting_history: bool) -> Result<(), BankTransactionError> {
    if !matches!(status, TransactionStatus::Pending | TransactionStatus::Ignored) {
        return Err(BankTransactionError::CannotDeleteStatus(status));
    }
    if has_posting_history {
        return Err(BankTransactionError::CannotDeleteWithPostingHistory);
    }
    Ok(())
}

pub fn validate_id_count(count: usize) -> Result<(), BankTransactionError> {
    if count > MAX_TRANSACTION_IDS {
        Err(BankTransactionError::TooManyIds {
            provided: count,
            max: MAX_TRANSACTION_IDS,
        })
    } else {
        Ok(())
    }
}

pub fn validate_date_range(from: Option<NaiveDate>, to: Option<NaiveDate>) -> Result<(), BankTransactionError> {
    if let (Some(f), Some(t)) = (from, to)
        && f > t
    {
        return Err(BankTransactionError::InvalidDateRange { from: f, to: t });
    }
    Ok(())
}

pub fn normalize_memo(raw: Option<&str>) -> Result<Option<String>, BankTransactionError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_MEMO_CHARS {
        return Err(BankTransactionError::MemoTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn normalize_invert_reason(raw: Option<&str>) -> Result<Option<String>, BankTransactionError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_INVERT_REASON_CHARS {
        return Err(BankTransactionError::ReasonTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

/// Keyset pagination cursor for `bank_transaction.list`, matching its
/// deterministic ordering: `(posted_on DESC, created_at DESC, id DESC)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankTransactionCursor {
    pub posted_on: NaiveDate,
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

impl BankTransactionCursor {
    pub fn encode(self) -> String {
        format!(
            "{}|{}|{}",
            self.posted_on,
            self.created_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            self.id
        )
    }

    pub fn decode(raw: &str) -> Result<Self, BankTransactionError> {
        let mut parts = raw.trim().split('|');
        let date_str = parts.next().ok_or(BankTransactionError::InvalidCursor)?;
        let ts_str = parts.next().ok_or(BankTransactionError::InvalidCursor)?;
        let id_str = parts.next().ok_or(BankTransactionError::InvalidCursor)?;
        if parts.next().is_some() {
            return Err(BankTransactionError::InvalidCursor);
        }
        let posted_on =
            NaiveDate::parse_from_str(date_str, "%Y-%m-%d").map_err(|_| BankTransactionError::InvalidCursor)?;
        let created_at = DateTime::parse_from_rfc3339(ts_str)
            .map_err(|_| BankTransactionError::InvalidCursor)?
            .with_timezone(&Utc);
        let id = Uuid::parse_str(id_str).map_err(|_| BankTransactionError::InvalidCursor)?;
        Ok(Self {
            posted_on,
            created_at,
            id,
        })
    }
}

// ── Pure suggestion engines ───────────────────────────────────────────────────

/// Suggestion engine names implemented today in `bank_transaction.suggestions`.
pub const IMPLEMENTED_SUGGESTION_ENGINES: &[&str] = &["possible_duplicate_import", "check_match", "clearing_match"];

/// Suggestion engines deferred to later issues (documented in responses & PR).
pub const UNIMPLEMENTED_SUGGESTION_ENGINES: &[&str] = &[
    "transfer_candidate",
    "invoice_match",
    "payment_return_match",
    "loan_match",
    "ai_suggestion",
];

/// Normalizes a transaction description for CSV duplicate-import detection:
/// lowercase, collapse runs of whitespace to a single space, trim. Returns
/// `None` when blank.
pub fn normalize_duplicate_description(description: Option<&str>) -> Option<String> {
    let raw = description?;
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word.to_lowercase());
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Minimal transaction facts needed by the pure suggestion engines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionTransaction {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub provider: Provider,
    pub feed_account_id: Uuid,
    pub bank_gl_account_id: Option<Uuid>,
    pub posted_on: NaiveDate,
    pub amount: Cents,
    pub description: Option<String>,
    pub status: TransactionStatus,
    pub created_at: DateTime<Utc>,
}

/// A `possible_duplicate_import` suggestion for a later CSV import row that
/// matches an earlier row on connection, feed account, date, amount, and
/// normalized description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateImportSuggestion {
    pub transaction_id: Uuid,
    pub reason: String,
    pub original_imported_at: DateTime<Utc>,
}

/// Computes `possible_duplicate_import` flags across `candidates` (which must
/// include all CSV rows sharing `(feed_account_id, posted_on, amount)` with
/// the requested page so pagination does not hide earlier originals), returning
/// entries only for IDs in `target_ids`.
pub fn detect_possible_duplicate_imports(
    candidates: &[SuggestionTransaction],
    target_ids: &HashSet<Uuid>,
) -> HashMap<Uuid, DuplicateImportSuggestion> {
    let mut groups: HashMap<(Uuid, Uuid, NaiveDate, i64, String), Vec<&SuggestionTransaction>> = HashMap::new();

    for txn in candidates {
        if txn.provider != Provider::Csv {
            continue;
        }
        let Some(norm_desc) = normalize_duplicate_description(txn.description.as_deref()) else {
            continue;
        };
        let key = (
            txn.connection_id,
            txn.feed_account_id,
            txn.posted_on,
            txn.amount.0,
            norm_desc,
        );
        groups.entry(key).or_default().push(txn);
    }

    let mut out = HashMap::new();
    for mut group in groups.into_values() {
        if group.len() < 2 {
            continue;
        }
        group.sort_by_key(|t| (t.created_at, t.id));
        let original = group[0];
        for duplicate in &group[1..] {
            if target_ids.contains(&duplicate.id) {
                out.insert(
                    duplicate.id,
                    DuplicateImportSuggestion {
                        transaction_id: original.id,
                        reason: "Same date, amount, account, and description as an earlier import".to_owned(),
                        original_imported_at: original.created_at,
                    },
                );
            }
        }
    }
    out
}

/// Candidate unlinked posted check journal entry loaded by the store for
/// `check_match` evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckMatchCandidate {
    pub journal_entry_id: Uuid,
    pub bank_gl_account_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: String,
    /// Positive credit amount on the bank GL account.
    pub credit_amount: Cents,
}

/// A `check_match` suggestion pairing a pending negative bank transaction with
/// an unlinked posted `"Check #..."` journal entry crediting the same bank
/// account for the exact same amount within 30 days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckMatchSuggestion {
    pub journal_entry_id: Uuid,
    pub memo: String,
    pub entry_date: NaiveDate,
    pub amount_cents: Cents,
}

/// Computes `check_match` suggestions for pending negative transactions.
///
/// Oldest transactions claim candidates first (`posted_on ASC, created_at ASC,
/// id ASC`), each candidate journal entry is claimed at most once, and matches
/// more than [`CHECK_MATCH_MAX_DAYS`] (30) days apart are skipped.
pub fn compute_check_matches(
    transactions: &[SuggestionTransaction],
    candidates: &[CheckMatchCandidate],
) -> HashMap<Uuid, CheckMatchSuggestion> {
    let mut by_acct_amount: HashMap<(Uuid, i64), Vec<&CheckMatchCandidate>> = HashMap::new();
    for c in candidates {
        if !c.memo.starts_with("Check #") || c.credit_amount.0 <= 0 {
            continue;
        }
        by_acct_amount
            .entry((c.bank_gl_account_id, c.credit_amount.0))
            .or_default()
            .push(c);
    }

    let mut pending_outflows: Vec<&SuggestionTransaction> = transactions
        .iter()
        .filter(|t| t.status == TransactionStatus::Pending && t.amount.0 < 0 && t.bank_gl_account_id.is_some())
        .collect();
    pending_outflows.sort_by_key(|t| (t.posted_on, t.created_at, t.id));

    let mut claimed: HashSet<Uuid> = HashSet::new();
    let mut out = HashMap::new();

    for txn in pending_outflows {
        let Some(bank_gl_id) = txn.bank_gl_account_id else {
            continue;
        };
        let Some(abs_amount) = txn.amount.0.checked_neg() else {
            continue;
        };
        let Some(pool) = by_acct_amount.get(&(bank_gl_id, abs_amount)) else {
            continue;
        };

        let best = pool
            .iter()
            .copied()
            .filter(|c| !claimed.contains(&c.journal_entry_id))
            .map(|c| {
                let distance = (c.entry_date - txn.posted_on).num_days().abs();
                (distance, c)
            })
            .filter(|(dist, _)| *dist <= CHECK_MATCH_MAX_DAYS)
            .min_by_key(|(dist, c)| (*dist, c.entry_date, c.journal_entry_id));

        if let Some((_, matched)) = best {
            claimed.insert(matched.journal_entry_id);
            out.insert(
                txn.id,
                CheckMatchSuggestion {
                    journal_entry_id: matched.journal_entry_id,
                    memo: matched.memo.clone(),
                    entry_date: matched.entry_date,
                    amount_cents: Cents(abs_amount),
                },
            );
        }
    }

    out
}

/// Combined suggestions returned per transaction id by `bank_transaction.suggestions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionSuggestions {
    pub possible_duplicate_import: Option<DuplicateImportSuggestion>,
    pub check_match: Option<CheckMatchSuggestion>,
    pub clearing_match: Option<crate::clearing::ClearingMatchSuggestion>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn arb_status() -> impl Strategy<Value = TransactionStatus> {
        prop_oneof![
            Just(TransactionStatus::Pending),
            Just(TransactionStatus::Categorized),
            Just(TransactionStatus::Matched),
            Just(TransactionStatus::Ignored),
            Just(TransactionStatus::Resolved),
        ]
    }

    fn arb_posting_status() -> impl Strategy<Value = PostingLifecycleStatus> {
        prop_oneof![
            Just(PostingLifecycleStatus::Active),
            Just(PostingLifecycleStatus::Reversed),
            Just(PostingLifecycleStatus::Voided),
        ]
    }

    #[test]
    fn status_roundtrip_and_transition_matrix() {
        for s in TransactionStatus::ALL {
            assert_eq!(TransactionStatus::parse(s.as_str()), Some(s));
            assert_eq!(s.to_string().parse::<TransactionStatus>().unwrap(), s);
        }
        assert_eq!(TransactionStatus::parse("posted"), None);

        // Pending can reach every status.
        for to in TransactionStatus::ALL {
            assert!(TransactionStatus::Pending.can_transition_to(to));
        }
        // Every status can return to pending or remain itself.
        for from in TransactionStatus::ALL {
            assert!(from.can_transition_to(from));
            assert!(from.can_transition_to(TransactionStatus::Pending));
        }
        // Direct transitions between distinct non-pending statuses are forbidden.
        let non_pending = [
            TransactionStatus::Categorized,
            TransactionStatus::Matched,
            TransactionStatus::Ignored,
            TransactionStatus::Resolved,
        ];
        for &from in &non_pending {
            for &to in &non_pending {
                if from != to {
                    assert!(!from.can_transition_to(to), "transition {from} -> {to} must be refused");
                    assert_eq!(
                        validate_transition(from, to).unwrap_err().code(),
                        "invalid_status_transition"
                    );
                }
            }
        }
    }

    #[test]
    fn action_guards_match_issue_50_rules() {
        // Ignore: pending only.
        assert!(validate_ignore(TransactionStatus::Pending).is_ok());
        for s in [
            TransactionStatus::Categorized,
            TransactionStatus::Matched,
            TransactionStatus::Ignored,
            TransactionStatus::Resolved,
        ] {
            assert_eq!(validate_ignore(s).unwrap_err().code(), "transaction_not_pending");
        }

        // Restore: ignored only.
        assert!(validate_restore(TransactionStatus::Ignored).is_ok());
        for s in [
            TransactionStatus::Pending,
            TransactionStatus::Categorized,
            TransactionStatus::Matched,
            TransactionStatus::Resolved,
        ] {
            assert_eq!(validate_restore(s).unwrap_err().code(), "transaction_not_ignored");
        }

        // Unlink: categorized or matched only.
        assert!(validate_unlink(TransactionStatus::Categorized).is_ok());
        assert!(validate_unlink(TransactionStatus::Matched).is_ok());
        for s in [
            TransactionStatus::Pending,
            TransactionStatus::Ignored,
            TransactionStatus::Resolved,
        ] {
            assert_eq!(validate_unlink(s).unwrap_err().code(), "transaction_not_linked");
        }

        // Invert: pending and non-zero only.
        assert_eq!(
            validate_invert(TransactionStatus::Pending, Cents(-5_000)),
            Ok(Cents(5_000))
        );
        assert_eq!(
            validate_invert(TransactionStatus::Pending, Cents(1_234)),
            Ok(Cents(-1_234))
        );
        assert_eq!(
            validate_invert(TransactionStatus::Pending, Cents::ZERO)
                .unwrap_err()
                .code(),
            "zero_amount_cannot_invert"
        );
        assert_eq!(
            validate_invert(TransactionStatus::Categorized, Cents(-5_000))
                .unwrap_err()
                .code(),
            "transaction_not_pending"
        );

        // Delete: pending or ignored with no posting history.
        assert!(validate_delete(TransactionStatus::Pending, false).is_ok());
        assert!(validate_delete(TransactionStatus::Ignored, false).is_ok());
        assert_eq!(
            validate_delete(TransactionStatus::Pending, true).unwrap_err().code(),
            "transaction_has_posting_history"
        );
        assert_eq!(
            validate_delete(TransactionStatus::Ignored, true).unwrap_err().code(),
            "transaction_has_posting_history"
        );
        for s in [
            TransactionStatus::Categorized,
            TransactionStatus::Matched,
            TransactionStatus::Resolved,
        ] {
            assert_eq!(
                validate_delete(s, false).unwrap_err().code(),
                "cannot_delete_transaction"
            );
        }
    }

    #[test]
    fn posting_lifecycle_transitions_only_once_from_active() {
        assert!(PostingLifecycleStatus::Active.can_transition_to(PostingLifecycleStatus::Reversed));
        assert!(PostingLifecycleStatus::Active.can_transition_to(PostingLifecycleStatus::Voided));
        assert!(!PostingLifecycleStatus::Active.can_transition_to(PostingLifecycleStatus::Active));
        for from in [PostingLifecycleStatus::Reversed, PostingLifecycleStatus::Voided] {
            for to in PostingLifecycleStatus::ALL {
                assert!(!from.can_transition_to(to));
            }
        }
        assert_eq!(
            PostingLifecycleStatus::terminal_for(true),
            PostingLifecycleStatus::Reversed
        );
        assert_eq!(
            PostingLifecycleStatus::terminal_for(false),
            PostingLifecycleStatus::Voided
        );
    }

    #[test]
    fn duplicate_import_flags_only_later_csv_rows_with_non_blank_description() {
        let conn = Uuid::now_v7();
        let feed = Uuid::now_v7();
        let orig_id = Uuid::now_v7();
        let dup_id = Uuid::now_v7();
        let mercury_a = Uuid::now_v7();
        let mercury_b = Uuid::now_v7();
        let blank_a = Uuid::now_v7();
        let blank_b = Uuid::now_v7();

        let date = NaiveDate::from_ymd_opt(2026, 1, 10).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 1, 10, 8, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 1, 10, 9, 0, 0).unwrap();

        let txns = vec![
            SuggestionTransaction {
                id: orig_id,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(53_851),
                description: Some("AUTOPAY PAYMENT - THANK YOU".into()),
                status: TransactionStatus::Pending,
                created_at: t1,
            },
            SuggestionTransaction {
                id: dup_id,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(53_851),
                description: Some("  autopay   payment - thank you ".into()),
                status: TransactionStatus::Pending,
                created_at: t2,
            },
            // Provider feed (Mercury): identical rows are NOT flagged.
            SuggestionTransaction {
                id: mercury_a,
                connection_id: Uuid::now_v7(),
                provider: Provider::Mercury,
                feed_account_id: Uuid::now_v7(),
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(10_000),
                description: Some("Rent deposit".into()),
                status: TransactionStatus::Pending,
                created_at: t1,
            },
            SuggestionTransaction {
                id: mercury_b,
                connection_id: conn,
                provider: Provider::Mercury,
                feed_account_id: feed,
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(10_000),
                description: Some("Rent deposit".into()),
                status: TransactionStatus::Pending,
                created_at: t2,
            },
            // Blank descriptions are never flagged.
            SuggestionTransaction {
                id: blank_a,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(2_000),
                description: Some("   ".into()),
                status: TransactionStatus::Pending,
                created_at: t1,
            },
            SuggestionTransaction {
                id: blank_b,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: None,
                posted_on: date,
                amount: Cents(2_000),
                description: Some("".into()),
                status: TransactionStatus::Pending,
                created_at: t2,
            },
        ];

        let targets: HashSet<Uuid> = txns.iter().map(|t| t.id).collect();
        let flags = detect_possible_duplicate_imports(&txns, &targets);

        assert!(!flags.contains_key(&orig_id));
        assert!(!flags.contains_key(&mercury_a));
        assert!(!flags.contains_key(&mercury_b));
        assert!(!flags.contains_key(&blank_a));
        assert!(!flags.contains_key(&blank_b));

        let dup = flags.get(&dup_id).expect("duplicate row must be flagged");
        assert_eq!(dup.transaction_id, orig_id);
        assert_eq!(dup.original_imported_at, t1);
        assert!(dup.reason.contains("earlier import"));
    }

    #[test]
    fn check_match_claims_closest_within_30_days_oldest_row_first_at_most_once() {
        let bank = Uuid::now_v7();
        let other_bank = Uuid::now_v7();
        let conn = Uuid::now_v7();
        let feed = Uuid::now_v7();
        let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 10, 0, 0).unwrap();

        let txn_old = Uuid::now_v7();
        let txn_new = Uuid::now_v7();
        let txn_too_far = Uuid::now_v7();
        let txn_inflow = Uuid::now_v7();
        let je_101 = Uuid::now_v7();
        let je_other_bank = Uuid::now_v7();
        let je_not_check = Uuid::now_v7();

        let txns = vec![
            SuggestionTransaction {
                id: txn_new,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: Some(bank),
                posted_on: NaiveDate::from_ymd_opt(2026, 2, 15).unwrap(),
                amount: Cents(-12_500),
                description: Some("CHECK 101".into()),
                status: TransactionStatus::Pending,
                created_at: t0,
            },
            SuggestionTransaction {
                id: txn_old,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: Some(bank),
                posted_on: NaiveDate::from_ymd_opt(2026, 2, 12).unwrap(),
                amount: Cents(-12_500),
                description: Some("CHECK 101".into()),
                status: TransactionStatus::Pending,
                created_at: t0,
            },
            SuggestionTransaction {
                id: txn_too_far,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: Some(bank),
                posted_on: NaiveDate::from_ymd_opt(2026, 4, 1).unwrap(),
                amount: Cents(-12_500),
                description: Some("CHECK LATE".into()),
                status: TransactionStatus::Pending,
                created_at: t0,
            },
            SuggestionTransaction {
                id: txn_inflow,
                connection_id: conn,
                provider: Provider::Csv,
                feed_account_id: feed,
                bank_gl_account_id: Some(bank),
                posted_on: NaiveDate::from_ymd_opt(2026, 2, 12).unwrap(),
                amount: Cents(12_500),
                description: Some("DEPOSIT".into()),
                status: TransactionStatus::Pending,
                created_at: t0,
            },
        ];

        let candidates = vec![
            CheckMatchCandidate {
                journal_entry_id: je_101,
                bank_gl_account_id: bank,
                entry_date: NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
                memo: "Check #101 - Plumber".into(),
                credit_amount: Cents(12_500),
            },
            CheckMatchCandidate {
                journal_entry_id: je_other_bank,
                bank_gl_account_id: other_bank,
                entry_date: NaiveDate::from_ymd_opt(2026, 2, 14).unwrap(),
                memo: "Check #102 - Other Bank".into(),
                credit_amount: Cents(12_500),
            },
            CheckMatchCandidate {
                journal_entry_id: je_not_check,
                bank_gl_account_id: bank,
                entry_date: NaiveDate::from_ymd_opt(2026, 2, 15).unwrap(),
                memo: "Wire #99".into(),
                credit_amount: Cents(12_500),
            },
        ];

        let matches = compute_check_matches(&txns, &candidates);
        assert_eq!(matches.len(), 1);
        let m = matches.get(&txn_old).expect("oldest pending outflow claims je_101");
        assert_eq!(m.journal_entry_id, je_101);
        assert_eq!(m.amount_cents, Cents(12_500));
        assert!(!matches.contains_key(&txn_new));
        assert!(!matches.contains_key(&txn_too_far));
        assert!(!matches.contains_key(&txn_inflow));
    }

    proptest! {
        #[test]
        fn status_transition_is_valid_iff_same_or_via_pending(from in arb_status(), to in arb_status()) {
            let expected = from == to || from == TransactionStatus::Pending || to == TransactionStatus::Pending;
            prop_assert_eq!(from.can_transition_to(to), expected);
            prop_assert_eq!(validate_transition(from, to).is_ok(), expected);
        }

        #[test]
        fn posting_lifecycle_never_transitions_from_terminal_state(
            from in arb_posting_status(),
            to in arb_posting_status(),
        ) {
            if from != PostingLifecycleStatus::Active {
                prop_assert!(!from.can_transition_to(to));
            }
        }

        #[test]
        fn cursor_roundtrip(
            days_offset in -3650i64..3650i64,
            secs in 0i64..86400i64,
            micros in 0u32..1_000_000u32,
        ) {
            let base = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            let posted_on = base + chrono::Duration::days(days_offset);
            let ts = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
                + chrono::Duration::seconds(secs)
                + chrono::Duration::microseconds(i64::from(micros));
            let cursor = BankTransactionCursor {
                posted_on,
                created_at: ts,
                id: Uuid::now_v7(),
            };
            let decoded = BankTransactionCursor::decode(&cursor.encode()).unwrap();
            prop_assert_eq!(decoded, cursor);
        }

        #[test]
        fn check_match_never_claims_same_journal_entry_twice(
            txn_days in prop::collection::vec(0i64..20i64, 1..10),
            je_days in prop::collection::vec(0i64..20i64, 1..6),
        ) {
            let bank = Uuid::now_v7();
            let conn = Uuid::now_v7();
            let feed = Uuid::now_v7();
            let base = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
            let t0 = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();

            let txns: Vec<SuggestionTransaction> = txn_days
                .into_iter()
                .map(|d| SuggestionTransaction {
                    id: Uuid::now_v7(),
                    connection_id: conn,
                    provider: Provider::Csv,
                    feed_account_id: feed,
                    bank_gl_account_id: Some(bank),
                    posted_on: base + chrono::Duration::days(d),
                    amount: Cents(-5_000),
                    description: Some("CHECK".into()),
                    status: TransactionStatus::Pending,
                    created_at: t0,
                })
                .collect();

            let candidates: Vec<CheckMatchCandidate> = je_days
                .into_iter()
                .enumerate()
                .map(|(i, d)| CheckMatchCandidate {
                    journal_entry_id: Uuid::now_v7(),
                    bank_gl_account_id: bank,
                    entry_date: base + chrono::Duration::days(d),
                    memo: format!("Check #{i}"),
                    credit_amount: Cents(5_000),
                })
                .collect();

            let matches = compute_check_matches(&txns, &candidates);
            let unique_jes: HashSet<Uuid> = matches.values().map(|m| m.journal_entry_id).collect();
            prop_assert_eq!(unique_jes.len(), matches.len());
            prop_assert!(matches.len() <= candidates.len());
            prop_assert!(matches.len() <= txns.len());
        }
    }
}
