//! Transfer matching between bank/card feeds: pure matching engine,
//! card-direction guardrail, reversal-token exclusion, canonical pair ordering,
//! and transfer journal-entry planning.
//!
//! Pure domain rules: no I/O, no clock, and no database.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::connection::FeedAccountKind;
use crate::ledger::Side;
use crate::settings::{DEFAULT_TRANSFER_MATCH_WINDOW_DAYS, MAX_TRANSFER_MATCH_WINDOW_DAYS};

/// Default date window (inclusive, in calendar days) used when matching
/// opposite-signed transactions across feeds.
pub const DEFAULT_WINDOW_DAYS: i32 = DEFAULT_TRANSFER_MATCH_WINDOW_DAYS;

/// Maximum permitted match window (in calendar days).
pub const MAX_WINDOW_DAYS: i32 = MAX_TRANSFER_MATCH_WINDOW_DAYS;

/// Default page size for `transfer.list`.
pub const DEFAULT_LIST_LIMIT: usize = 100;

/// Maximum page size for `transfer.list`.
pub const MAX_LIST_LIMIT: usize = 500;

/// Maximum number of match IDs accepted in a single bulk confirm/reject call.
pub const MAX_BULK_IDS: usize = 500;

/// End reason recorded on `transaction_postings` and `transaction_matches` when
/// a confirmed transfer is unlinked via `transfer.unlink`.
pub const END_REASON_TRANSFER_UNLINKED: &str = "transfer_unlinked";

/// Substring tokens (matched ASCII case-insensitively) indicating a refund,
/// reversal, return, chargeback, or adjustment rather than an inter-account
/// transfer. Ported from Rails `Books::TransferMatcher::REVERSAL_TOKENS`.
pub const REVERSAL_TOKENS: &[&str] = &[
    "reversal",
    "reversed",
    "refund",
    "return",
    "chargeback",
    "dispute",
    "correction",
    "void",
    "credit adj",
];

/// Kind of transaction match stored in `transaction_matches`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchType {
    Transfer,
}

impl MatchType {
    pub const fn as_str(self) -> &'static str {
        match self {
            MatchType::Transfer => "transfer",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "transfer" => Some(MatchType::Transfer),
            _ => None,
        }
    }
}

impl fmt::Display for MatchType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MatchType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown match_type '{s}'"))
    }
}

/// Lifecycle state of a `transaction_matches` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchStatus {
    /// Proposed by the matcher or manually created; awaiting confirmation.
    Suggested,
    /// Confirmed by a person; transfer journal entry posted and both rows `matched`.
    Confirmed,
    /// Rejected by a person before confirmation; never re-suggested automatically.
    Rejected,
    /// Previously confirmed transfer was unlinked or its journal entry was reversed;
    /// both rows returned to `pending`, and the pair is never re-suggested automatically.
    Ended,
}

impl MatchStatus {
    pub const ALL: [MatchStatus; 4] = [
        MatchStatus::Suggested,
        MatchStatus::Confirmed,
        MatchStatus::Rejected,
        MatchStatus::Ended,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            MatchStatus::Suggested => "suggested",
            MatchStatus::Confirmed => "confirmed",
            MatchStatus::Rejected => "rejected",
            MatchStatus::Ended => "ended",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "suggested" => MatchStatus::Suggested,
            "confirmed" => MatchStatus::Confirmed,
            "rejected" => MatchStatus::Rejected,
            "ended" => MatchStatus::Ended,
            _ => return None,
        })
    }

    /// Whether this match currently claims both transactions.
    pub const fn is_active(self) -> bool {
        matches!(self, MatchStatus::Suggested | MatchStatus::Confirmed)
    }

    /// Whether this match suppresses automatic re-suggestion of the same pair.
    pub const fn suppresses_resuggestion(self) -> bool {
        matches!(self, MatchStatus::Rejected | MatchStatus::Ended)
    }
}

impl fmt::Display for MatchStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MatchStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown match status '{s}'"))
    }
}

/// Domain validation and rule-refusal errors for transfer matching.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransferError {
    #[error("cannot match a transaction with itself")]
    SameTransaction,
    #[error("both transactions must be pending (found {left} and {right})")]
    NotPending {
        left: TransactionStatus,
        right: TransactionStatus,
    },
    #[error("transfer amount must be non-zero")]
    ZeroAmount,
    #[error("amounts must be equal and opposite (found {left} and {right})")]
    AmountsNotOpposite { left: Cents, right: Cents },
    #[error("transactions must be from different feed accounts")]
    SameFeedAccount,
    #[error("one or both transactions already have an active transfer match")]
    TransactionAlreadyMatched,
    #[error("match is already confirmed")]
    MatchAlreadyConfirmed,
    #[error("a suggested transfer match already exists for this pair")]
    MatchAlreadyExists,
    #[error("only suggested matches can be confirmed or rejected (current status: {0})")]
    MatchNotSuggested(MatchStatus),
    #[error("only confirmed matches can be unlinked (current status: {0})")]
    MatchNotConfirmed(MatchStatus),
    #[error("one or both transactions are no longer eligible for this transfer match: {0}")]
    StaleMatch(String),
    #[error("{feed_account_name} has no GL account mapped")]
    FeedAccountUnmapped { feed_account_name: String },
    #[error("both feed accounts map to the same GL account")]
    SameGlAccount,
    #[error("transfer match window_days must be between 0 and {MAX_WINDOW_DAYS} (got {0})")]
    InvalidWindowDays(i32),
    #[error("at most {MAX_BULK_IDS} match IDs may be supplied per request (got {0})")]
    TooManyIds(usize),
}

impl TransferError {
    pub const fn code(&self) -> &'static str {
        match self {
            TransferError::SameTransaction => "same_transaction",
            TransferError::NotPending { .. } => "transaction_not_pending",
            TransferError::ZeroAmount => "zero_amount",
            TransferError::AmountsNotOpposite { .. } => "amounts_not_opposite",
            TransferError::SameFeedAccount => "same_feed_account",
            TransferError::TransactionAlreadyMatched => "transaction_already_matched",
            TransferError::MatchAlreadyConfirmed => "match_already_confirmed",
            TransferError::MatchAlreadyExists => "match_already_exists",
            TransferError::MatchNotSuggested(_) => "match_not_suggested",
            TransferError::MatchNotConfirmed(_) => "match_not_confirmed",
            TransferError::StaleMatch(_) => "stale_match",
            TransferError::FeedAccountUnmapped { .. } => "feed_account_unmapped",
            TransferError::SameGlAccount => "same_gl_account",
            TransferError::InvalidWindowDays(_) => "invalid_window_days",
            TransferError::TooManyIds(_) => "too_many_ids",
        }
    }
}

/// Validates a transfer match date window (`0..=MAX_WINDOW_DAYS`).
pub fn validate_window_days(days: i32) -> Result<i32, TransferError> {
    if (0..=MAX_WINDOW_DAYS).contains(&days) {
        Ok(days)
    } else {
        Err(TransferError::InvalidWindowDays(days))
    }
}

/// Orders two distinct transaction UUIDs canonically (`left < right`).
///
/// Rust's `Uuid::Ord` compares the 16 bytes lexicographically, matching
/// Postgres `uuid < uuid` so the database CHECK constraint always holds.
pub fn canonical_pair(a: Uuid, b: Uuid) -> Result<(Uuid, Uuid), TransferError> {
    if a == b {
        return Err(TransferError::SameTransaction);
    }
    if a < b { Ok((a, b)) } else { Ok((b, a)) }
}

/// Returns true when `description` looks like a refund, reversal, return,
/// chargeback, dispute, correction, void, credit adjustment, or NSF item.
///
/// `"nsf"` is matched only as a standalone ASCII word so `"transfer"` (which
/// contains the substring `"nsf"`) is never misclassified.
pub fn is_reversal_description(description: Option<&str>) -> bool {
    let Some(raw) = description else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    if REVERSAL_TOKENS.iter().any(|token| lower.contains(token)) {
        return true;
    }
    contains_ascii_word(&lower, "nsf")
}

fn contains_ascii_word(haystack_lower: &str, needle_lower: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let needle = needle_lower.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack_lower[start..].find(needle_lower) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Card-direction guardrail for automatic transfer matching.
///
/// Paying off a credit card shows up as money out of the bank (`neg`, `Bank`)
/// and a positive payment received on the card (`pos`, `CreditCard`). The
/// inverse — a card charge (`neg`, `CreditCard`) alongside a bank deposit
/// (`pos`, `Bank`) — is the reimbursement pattern and must never be matched as
/// a transfer. Bank-to-bank and card-to-card pairs are unrestricted.
pub const fn is_plausible_card_direction(pos_kind: FeedAccountKind, neg_kind: FeedAccountKind) -> bool {
    match (pos_kind, neg_kind) {
        (FeedAccountKind::Bank, FeedAccountKind::Bank)
        | (FeedAccountKind::CreditCard, FeedAccountKind::CreditCard)
        | (FeedAccountKind::CreditCard, FeedAccountKind::Bank) => true,
        (FeedAccountKind::Bank, FeedAccountKind::CreditCard) => false,
    }
}

/// Checks whether two amounts are non-zero and exact additive inverses without
/// overflowing on `i64::MIN`.
pub fn are_opposite_nonzero(a: Cents, b: Cents) -> bool {
    a.0 != 0 && a.0.checked_neg() == Some(b.0)
}

/// Minimal representation of an imported bank/card transaction for pure domain
/// matching and pair validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchCandidate {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_kind: FeedAccountKind,
    pub posted_on: NaiveDate,
    pub amount: Cents,
    pub description: Option<String>,
    pub status: TransactionStatus,
}

/// One newly suggested transfer pair produced by [`find_transfer_matches`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedPair {
    pub left_transaction_id: Uuid,
    pub right_transaction_id: Uuid,
    pub amount: Cents,
    pub date_distance_days: i64,
}

/// Result of running [`find_transfer_matches`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MatcherResult {
    pub pairs: Vec<SuggestedPair>,
    pub reversal_skipped_count: usize,
}

/// Pure transfer matcher.
///
/// Rules:
/// - Considers only `pending`, non-zero rows not in `exclude_ids` and not in
///   `already_matched_ids`.
/// - Groups by `|amount|` for deterministic O(n) bucketing.
/// - Pairs each positive (inflow) row with its closest-dated negative (outflow)
///   counterpart (tie-breaking by lowest UUID) across a different feed account
///   within `window_days` (inclusive).
/// - Excludes reversal-looking descriptions (both sides).
/// - Enforces [`is_plausible_card_direction`] when one side is a credit card.
/// - Never re-suggests pairs present in `suppressed_pairs` (rejected or ended).
/// - Produces at most one match per row, with canonical `(left < right)` IDs.
/// - When `focus_ids` is `Some(set)`, only emits pairs where at least one side
///   is in `set`.
pub fn find_transfer_matches(
    candidates: &[MatchCandidate],
    already_matched_ids: &HashSet<Uuid>,
    suppressed_pairs: &HashSet<(Uuid, Uuid)>,
    exclude_ids: &HashSet<Uuid>,
    focus_ids: Option<&HashSet<Uuid>>,
    window_days: i32,
) -> MatcherResult {
    let window = i64::from(window_days.max(0));

    let mut by_abs_amount: BTreeMap<u64, Vec<&MatchCandidate>> = BTreeMap::new();
    for txn in candidates {
        if txn.status != TransactionStatus::Pending {
            continue;
        }
        if txn.amount.0 == 0 || exclude_ids.contains(&txn.id) {
            continue;
        }
        by_abs_amount.entry(txn.amount.0.unsigned_abs()).or_default().push(txn);
    }

    let mut claimed: HashSet<Uuid> = already_matched_ids.clone();
    let mut reversal_skipped_ids: HashSet<Uuid> = HashSet::new();
    let mut pairs = Vec::new();

    for txns in by_abs_amount.values() {
        let mut positives: Vec<&MatchCandidate> = txns.iter().copied().filter(|t| t.amount.0 > 0).collect();
        let mut negatives: Vec<&MatchCandidate> = txns.iter().copied().filter(|t| t.amount.0 < 0).collect();

        if positives.is_empty() || negatives.is_empty() {
            continue;
        }

        positives.sort_by(|a, b| a.posted_on.cmp(&b.posted_on).then_with(|| a.id.cmp(&b.id)));
        negatives.sort_by(|a, b| a.posted_on.cmp(&b.posted_on).then_with(|| a.id.cmp(&b.id)));

        for pos in &positives {
            if claimed.contains(&pos.id) {
                continue;
            }
            if is_reversal_description(pos.description.as_deref()) {
                reversal_skipped_ids.insert(pos.id);
                continue;
            }

            let mut best: Option<(&MatchCandidate, i64)> = None;

            for neg in &negatives {
                if claimed.contains(&neg.id) {
                    continue;
                }
                if pos.feed_account_id == neg.feed_account_id {
                    continue;
                }
                if let Some(focus) = focus_ids
                    && !focus.contains(&pos.id)
                    && !focus.contains(&neg.id)
                {
                    continue;
                }
                if is_reversal_description(neg.description.as_deref()) {
                    reversal_skipped_ids.insert(neg.id);
                    continue;
                }
                if !is_plausible_card_direction(pos.feed_account_kind, neg.feed_account_kind) {
                    continue;
                }

                let distance = (pos.posted_on - neg.posted_on).num_days().abs();
                if distance > window {
                    continue;
                }

                let Ok((left_id, right_id)) = canonical_pair(pos.id, neg.id) else {
                    continue;
                };
                if suppressed_pairs.contains(&(left_id, right_id)) {
                    continue;
                }

                let is_better = match best {
                    None => true,
                    Some((cur_best, cur_dist)) => distance < cur_dist || (distance == cur_dist && neg.id < cur_best.id),
                };
                if is_better {
                    best = Some((neg, distance));
                }
            }

            if let Some((neg, distance)) = best {
                let (left_id, right_id) = canonical_pair(pos.id, neg.id).expect("distinct matched rows");
                pairs.push(SuggestedPair {
                    left_transaction_id: left_id,
                    right_transaction_id: right_id,
                    amount: pos.amount,
                    date_distance_days: distance,
                });
                claimed.insert(pos.id);
                claimed.insert(neg.id);
            }
        }
    }

    MatcherResult {
        pairs,
        reversal_skipped_count: reversal_skipped_ids.len(),
    }
}

/// Validates a manual pair for `transfer.create` or `transfer_link` (same
/// invariants as the automatic matcher, without the date-window restriction).
pub fn validate_manual_pair(left: &MatchCandidate, right: &MatchCandidate) -> Result<(), TransferError> {
    if left.id == right.id {
        return Err(TransferError::SameTransaction);
    }
    if left.status != TransactionStatus::Pending || right.status != TransactionStatus::Pending {
        return Err(TransferError::NotPending {
            left: left.status,
            right: right.status,
        });
    }
    if left.amount.0 == 0 || right.amount.0 == 0 {
        return Err(TransferError::ZeroAmount);
    }
    if !are_opposite_nonzero(left.amount, right.amount) {
        return Err(TransferError::AmountsNotOpposite {
            left: left.amount,
            right: right.amount,
        });
    }
    if left.feed_account_id == right.feed_account_id {
        return Err(TransferError::SameFeedAccount);
    }
    Ok(())
}

/// One side of a transfer confirmation, hydrated with its feed account and
/// mapped GL account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSide {
    pub transaction_id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
    pub gl_account_id: Option<Uuid>,
    pub gl_account_name: Option<String>,
    pub posted_on: NaiveDate,
    pub amount: Cents,
    pub status: TransactionStatus,
}

/// One balanced line of a planned transfer journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTransferLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub position: i32,
}

/// Pure transfer journal entry plan produced by [`plan_transfer_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferEntryPlan {
    pub entry_date: NaiveDate,
    pub amount: Cents,
    pub from_account_id: Uuid,
    pub to_account_id: Uuid,
    pub memo: String,
    pub lines: [PlannedTransferLine; 2],
}

/// Validates staleness and GL mappings for a transfer match and computes the
/// exact journal entry to post:
/// - `entry_date`: earlier of the two `posted_on` dates
/// - `memo`: `"Transfer: <from GL account> → <to GL account>"`
/// - Line 1: Debit receiving GL account (`inflow`, positive row)
/// - Line 2: Credit sending GL account (`outflow`, negative row)
pub fn plan_transfer_entry(left: &TransferSide, right: &TransferSide) -> Result<TransferEntryPlan, TransferError> {
    if left.transaction_id == right.transaction_id {
        return Err(TransferError::StaleMatch(
            "match references the same transaction twice".into(),
        ));
    }
    if left.status != TransactionStatus::Pending || right.status != TransactionStatus::Pending {
        return Err(TransferError::StaleMatch(
            "one or both transactions are no longer pending".into(),
        ));
    }
    if !are_opposite_nonzero(left.amount, right.amount) {
        return Err(TransferError::StaleMatch(
            "transaction amounts are no longer equal and opposite".into(),
        ));
    }
    if left.feed_account_id == right.feed_account_id {
        return Err(TransferError::StaleMatch(
            "transactions belong to the same feed account".into(),
        ));
    }

    let (from_side, to_side) = if left.amount.0 < 0 {
        (left, right)
    } else {
        (right, left)
    };

    let from_gl_id = from_side
        .gl_account_id
        .ok_or_else(|| TransferError::FeedAccountUnmapped {
            feed_account_name: from_side.feed_account_name.clone(),
        })?;
    let to_gl_id = to_side
        .gl_account_id
        .ok_or_else(|| TransferError::FeedAccountUnmapped {
            feed_account_name: to_side.feed_account_name.clone(),
        })?;

    if from_gl_id == to_gl_id {
        return Err(TransferError::SameGlAccount);
    }

    let from_name = from_side
        .gl_account_name
        .as_deref()
        .unwrap_or(&from_side.feed_account_name);
    let to_name = to_side.gl_account_name.as_deref().unwrap_or(&to_side.feed_account_name);

    let entry_date = left.posted_on.min(right.posted_on);
    let amount = to_side.amount;
    debug_assert!(amount.0 > 0);

    Ok(TransferEntryPlan {
        entry_date,
        amount,
        from_account_id: from_gl_id,
        to_account_id: to_gl_id,
        memo: format!("Transfer: {from_name} → {to_name}"),
        lines: [
            PlannedTransferLine {
                account_id: to_gl_id,
                side: Side::Debit,
                amount,
                position: 1,
            },
            PlannedTransferLine {
                account_id: from_gl_id,
                side: Side::Credit,
                amount,
                position: 2,
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn candidate(
        id: Uuid,
        feed: Uuid,
        kind: FeedAccountKind,
        on: NaiveDate,
        amount: i64,
        desc: Option<&str>,
    ) -> MatchCandidate {
        MatchCandidate {
            id,
            feed_account_id: feed,
            feed_account_kind: kind,
            posted_on: on,
            amount: Cents(amount),
            description: desc.map(str::to_owned),
            status: TransactionStatus::Pending,
        }
    }

    fn run_matcher(candidates: &[MatchCandidate], window_days: i32) -> MatcherResult {
        find_transfer_matches(
            candidates,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            None,
            window_days,
        )
    }

    // ── Ported from Rails spec/services/books/transfer_matcher_spec.rb ────────

    #[test]
    fn matches_same_day_opposite_sign_same_amount_across_different_accounts() {
        let checking = Uuid::from_u128(1);
        let savings = Uuid::from_u128(2);
        let outflow = candidate(
            Uuid::from_u128(10),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            -50_000,
            Some("Online Transfer to Savings"),
        );
        let inflow = candidate(
            Uuid::from_u128(20),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            50_000,
            Some("Online Transfer from Checking"),
        );

        let res = run_matcher(&[outflow.clone(), inflow.clone()], DEFAULT_WINDOW_DAYS);
        assert_eq!(res.pairs.len(), 1);
        assert_eq!(res.reversal_skipped_count, 0);
        assert_eq!(res.pairs[0].left_transaction_id, outflow.id);
        assert_eq!(res.pairs[0].right_transaction_id, inflow.id);
        assert_eq!(res.pairs[0].amount, Cents(50_000));
        assert_eq!(res.pairs[0].date_distance_days, 0);
    }

    #[test]
    fn matches_within_window_and_refuses_beyond_window() {
        let checking = Uuid::from_u128(1);
        let savings = Uuid::from_u128(2);
        let outflow = candidate(
            Uuid::from_u128(10),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 10),
            -10_000,
            Some("ACH Transfer"),
        );
        let inflow_day_3 = candidate(
            Uuid::from_u128(20),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 13),
            10_000,
            Some("ACH Transfer"),
        );
        let inflow_day_4 = candidate(
            Uuid::from_u128(21),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 14),
            10_000,
            Some("ACH Transfer"),
        );

        let within = run_matcher(&[outflow.clone(), inflow_day_3], 3);
        assert_eq!(within.pairs.len(), 1);
        assert_eq!(within.pairs[0].date_distance_days, 3);

        let beyond = run_matcher(&[outflow.clone(), inflow_day_4.clone()], 3);
        assert!(beyond.pairs.is_empty());

        // Configurable window: increasing window to 4 days matches day 4.
        let wider = run_matcher(&[outflow, inflow_day_4], 4);
        assert_eq!(wider.pairs.len(), 1);
        assert_eq!(wider.pairs[0].date_distance_days, 4);
    }

    #[test]
    fn does_not_match_same_account() {
        let checking = Uuid::from_u128(1);
        let a = candidate(
            Uuid::from_u128(10),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            -10_000,
            None,
        );
        let b = candidate(
            Uuid::from_u128(20),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            10_000,
            None,
        );

        assert!(run_matcher(&[a, b], DEFAULT_WINDOW_DAYS).pairs.is_empty());
    }

    #[test]
    fn tie_breaks_by_nearest_date_then_lowest_id() {
        let checking = Uuid::from_u128(1);
        let savings = Uuid::from_u128(2);
        let outflow = candidate(
            Uuid::from_u128(10),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            -10_000,
            None,
        );
        let near = candidate(
            Uuid::from_u128(20),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            10_000,
            None,
        );
        let far = candidate(
            Uuid::from_u128(21),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 17),
            10_000,
            None,
        );

        let res = run_matcher(&[outflow.clone(), far.clone(), near.clone()], DEFAULT_WINDOW_DAYS);
        assert_eq!(res.pairs.len(), 1);
        assert_eq!(res.pairs[0].left_transaction_id, outflow.id);
        assert_eq!(res.pairs[0].right_transaction_id, near.id);

        // Same distance on either side: picks lowest neg ID.
        let inflow = candidate(
            Uuid::from_u128(50),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            10_000,
            None,
        );
        let neg_low = candidate(
            Uuid::from_u128(11),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 14),
            -10_000,
            None,
        );
        let neg_high = candidate(
            Uuid::from_u128(12),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 16),
            -10_000,
            None,
        );
        let tie = run_matcher(&[inflow.clone(), neg_high, neg_low.clone()], DEFAULT_WINDOW_DAYS);
        assert_eq!(tie.pairs.len(), 1);
        assert_eq!(tie.pairs[0].left_transaction_id, neg_low.id);
        assert_eq!(tie.pairs[0].right_transaction_id, inflow.id);
    }

    #[test]
    fn skips_already_matched_and_suppressed_pairs() {
        let checking = Uuid::from_u128(1);
        let savings = Uuid::from_u128(2);
        let a = candidate(
            Uuid::from_u128(10),
            checking,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            -10_000,
            None,
        );
        let b = candidate(
            Uuid::from_u128(20),
            savings,
            FeedAccountKind::Bank,
            d(2026, 1, 15),
            10_000,
            None,
        );

        let already = HashSet::from([a.id, b.id]);
        let r1 = find_transfer_matches(
            &[a.clone(), b.clone()],
            &already,
            &HashSet::new(),
            &HashSet::new(),
            None,
            3,
        );
        assert!(r1.pairs.is_empty());

        let suppressed = HashSet::from([(a.id, b.id)]);
        let r2 = find_transfer_matches(&[a, b], &HashSet::new(), &suppressed, &HashSet::new(), None, 3);
        assert!(r2.pairs.is_empty());
    }

    #[test]
    fn excludes_reversal_descriptions_and_nsf_without_excluding_transfer() {
        let checking = Uuid::from_u128(1);
        let savings = Uuid::from_u128(2);

        for token in [
            "REVERSAL",
            "REVERSED",
            "REFUND",
            "RETURN",
            "CHARGEBACK",
            "DISPUTE",
            "CORRECTION",
            "VOID",
            "CREDIT ADJ",
            "NSF",
        ] {
            let out = candidate(
                Uuid::from_u128(10),
                checking,
                FeedAccountKind::Bank,
                d(2026, 1, 15),
                -10_000,
                Some("Payment"),
            );
            let desc = format!("Payment {token} from vendor");
            let inc = candidate(
                Uuid::from_u128(20),
                savings,
                FeedAccountKind::Bank,
                d(2026, 1, 15),
                10_000,
                Some(&desc),
            );
            let res = run_matcher(&[out, inc], DEFAULT_WINDOW_DAYS);
            assert!(res.pairs.is_empty(), "token {token} must exclude match");
            assert_eq!(res.reversal_skipped_count, 1, "token {token} must count as skipped");
        }

        // `"transfer"` contains the letters `n-s-f`, so it must NOT trigger NSF exclusion.
        assert!(!is_reversal_description(Some("Online Transfer from Checking")));
        assert!(!is_reversal_description(Some("ACH TRANSFER TO SAVINGS")));
        assert!(is_reversal_description(Some("NSF Fee")));
        assert!(is_reversal_description(Some("Returned item (NSF)")));
    }

    // ── Ported from Rails spec/services/books/transfer_matcher_direction_spec.rb

    #[test]
    fn card_direction_matches_payoff_and_rejects_reimbursement_pattern() {
        let card = Uuid::from_u128(1);
        let bank = Uuid::from_u128(2);

        // Card payoff: money out of bank (-), payment received on card (+).
        let payoff_card = candidate(
            Uuid::from_u128(10),
            card,
            FeedAccountKind::CreditCard,
            d(2026, 4, 20),
            1_578_570,
            Some("ONLINE PAYMENT FROM CHK 9201"),
        );
        let payoff_bank = candidate(
            Uuid::from_u128(11),
            bank,
            FeedAccountKind::Bank,
            d(2026, 4, 20),
            -1_578_570,
            Some("Online Banking payment to CRD"),
        );
        assert_eq!(run_matcher(&[payoff_card, payoff_bank], 3).pairs.len(), 1);

        // Reimbursement pattern: card charge (-) + bank deposit (+) -> NOT a transfer.
        let charge_card = candidate(
            Uuid::from_u128(20),
            card,
            FeedAccountKind::CreditCard,
            d(2026, 4, 15),
            -1_578_570,
            Some("ACME ENVIRONMENTAL CORP"),
        );
        let deposit_bank = candidate(
            Uuid::from_u128(21),
            bank,
            FeedAccountKind::Bank,
            d(2026, 4, 17),
            1_578_570,
            Some("RIVER LLC DES:PAYROLL"),
        );
        assert!(run_matcher(&[charge_card, deposit_bank], 3).pairs.is_empty());

        // Bank-to-bank in either direction still matches.
        let bank2 = Uuid::from_u128(3);
        let b1 = candidate(
            Uuid::from_u128(30),
            bank,
            FeedAccountKind::Bank,
            d(2026, 4, 23),
            -3_000_000,
            Some("To Joint Checking"),
        );
        let b2 = candidate(
            Uuid::from_u128(31),
            bank2,
            FeedAccountKind::Bank,
            d(2026, 4, 23),
            3_000_000,
            Some("From Savings"),
        );
        assert_eq!(run_matcher(&[b1, b2], 3).pairs.len(), 1);

        // Picks the payoff when a purchase and a payoff share an amount.
        let p_card = candidate(
            Uuid::from_u128(40),
            card,
            FeedAccountKind::CreditCard,
            d(2026, 5, 10),
            500_000,
            Some("ONLINE PAYMENT FROM CHK"),
        );
        let charge = candidate(
            Uuid::from_u128(41),
            card,
            FeedAccountKind::CreditCard,
            d(2026, 5, 9),
            -500_000,
            Some("SOME VENDOR"),
        );
        let p_bank = candidate(
            Uuid::from_u128(42),
            bank,
            FeedAccountKind::Bank,
            d(2026, 5, 10),
            -500_000,
            Some("payment to CRD"),
        );
        let reimb = candidate(
            Uuid::from_u128(43),
            bank,
            FeedAccountKind::Bank,
            d(2026, 5, 11),
            500_000,
            Some("REIMBURSEMENT"),
        );
        let res = run_matcher(&[p_card.clone(), charge, p_bank.clone(), reimb], 3);
        assert_eq!(res.pairs.len(), 1);
        assert_eq!(res.pairs[0].left_transaction_id, p_card.id);
        assert_eq!(res.pairs[0].right_transaction_id, p_bank.id);
    }

    #[test]
    fn focus_ids_and_exclude_ids_filter_matcher_results() {
        let f1 = Uuid::from_u128(1);
        let f2 = Uuid::from_u128(2);
        let a1 = candidate(
            Uuid::from_u128(10),
            f1,
            FeedAccountKind::Bank,
            d(2026, 2, 1),
            -5_000,
            None,
        );
        let a2 = candidate(
            Uuid::from_u128(11),
            f2,
            FeedAccountKind::Bank,
            d(2026, 2, 1),
            5_000,
            None,
        );
        let b1 = candidate(
            Uuid::from_u128(20),
            f1,
            FeedAccountKind::Bank,
            d(2026, 2, 2),
            -7_000,
            None,
        );
        let b2 = candidate(
            Uuid::from_u128(21),
            f2,
            FeedAccountKind::Bank,
            d(2026, 2, 2),
            7_000,
            None,
        );

        // focus_ids containing only a1 matches (a1, a2) but skips unrelated (b1, b2).
        let focus = HashSet::from([a1.id]);
        let res = find_transfer_matches(
            &[a1.clone(), a2.clone(), b1.clone(), b2.clone()],
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            Some(&focus),
            3,
        );
        assert_eq!(res.pairs.len(), 1);
        assert_eq!(res.pairs[0].left_transaction_id, a1.id);
        assert_eq!(res.pairs[0].right_transaction_id, a2.id);

        // exclude_ids prevents an overlap-held row from matching.
        let excl = HashSet::from([a1.id]);
        let res2 = find_transfer_matches(
            &[a1, a2, b1.clone(), b2.clone()],
            &HashSet::new(),
            &HashSet::new(),
            &excl,
            None,
            3,
        );
        assert_eq!(res2.pairs.len(), 1);
        assert_eq!(res2.pairs[0].left_transaction_id, b1.id);
        assert_eq!(res2.pairs[0].right_transaction_id, b2.id);
    }

    #[test]
    fn plan_transfer_entry_uses_earlier_date_memo_and_balanced_dr_cr() {
        let checking_gl = Uuid::from_u128(100);
        let savings_gl = Uuid::from_u128(200);
        let left = TransferSide {
            transaction_id: Uuid::from_u128(10),
            feed_account_id: Uuid::from_u128(1),
            feed_account_name: "Checking Feed".into(),
            gl_account_id: Some(checking_gl),
            gl_account_name: Some("Checking".into()),
            posted_on: d(2026, 3, 12),
            amount: Cents(-25_000),
            status: TransactionStatus::Pending,
        };
        let right = TransferSide {
            transaction_id: Uuid::from_u128(20),
            feed_account_id: Uuid::from_u128(2),
            feed_account_name: "Savings Feed".into(),
            gl_account_id: Some(savings_gl),
            gl_account_name: Some("Savings".into()),
            posted_on: d(2026, 3, 10),
            amount: Cents(25_000),
            status: TransactionStatus::Pending,
        };

        let plan = plan_transfer_entry(&left, &right).unwrap();
        assert_eq!(plan.entry_date, d(2026, 3, 10));
        assert_eq!(plan.amount, Cents(25_000));
        assert_eq!(plan.from_account_id, checking_gl);
        assert_eq!(plan.to_account_id, savings_gl);
        assert_eq!(plan.memo, "Transfer: Checking → Savings");
        assert_eq!(plan.lines[0].account_id, savings_gl);
        assert_eq!(plan.lines[0].side, Side::Debit);
        assert_eq!(plan.lines[0].amount, Cents(25_000));
        assert_eq!(plan.lines[1].account_id, checking_gl);
        assert_eq!(plan.lines[1].side, Side::Credit);
        assert_eq!(plan.lines[1].amount, Cents(25_000));
    }

    #[test]
    fn plan_transfer_entry_detects_stale_and_unmapped_cases() {
        let base_left = TransferSide {
            transaction_id: Uuid::from_u128(10),
            feed_account_id: Uuid::from_u128(1),
            feed_account_name: "Checking Feed".into(),
            gl_account_id: Some(Uuid::from_u128(100)),
            gl_account_name: Some("Checking".into()),
            posted_on: d(2026, 3, 10),
            amount: Cents(-10_000),
            status: TransactionStatus::Pending,
        };
        let base_right = TransferSide {
            transaction_id: Uuid::from_u128(20),
            feed_account_id: Uuid::from_u128(2),
            feed_account_name: "Savings Feed".into(),
            gl_account_id: Some(Uuid::from_u128(200)),
            gl_account_name: Some("Savings".into()),
            posted_on: d(2026, 3, 10),
            amount: Cents(10_000),
            status: TransactionStatus::Pending,
        };

        let mut categorized = base_left.clone();
        categorized.status = TransactionStatus::Categorized;
        assert_eq!(
            plan_transfer_entry(&categorized, &base_right).unwrap_err().code(),
            "stale_match"
        );

        let mut flipped = base_left.clone();
        flipped.amount = Cents(10_000);
        assert_eq!(
            plan_transfer_entry(&flipped, &base_right).unwrap_err().code(),
            "stale_match"
        );

        let mut unmapped = base_right.clone();
        unmapped.gl_account_id = None;
        assert_eq!(
            plan_transfer_entry(&base_left, &unmapped).unwrap_err().code(),
            "feed_account_unmapped"
        );

        let mut same_gl = base_right.clone();
        same_gl.gl_account_id = base_left.gl_account_id;
        assert_eq!(
            plan_transfer_entry(&base_left, &same_gl).unwrap_err().code(),
            "same_gl_account"
        );
    }

    proptest! {
        #[test]
        fn matcher_always_enforces_invariants(
            rows in prop::collection::vec(
                (
                    1u128..50u128,
                    0u8..4u8,
                    any::<bool>(),
                    0i64..15i64,
                    prop_oneof![-50_000i64..0i64, 1i64..50_000i64, Just(0i64)],
                    prop_oneof![Just(None), Just(Some("Transfer".to_string())), Just(Some("Refund".to_string()))],
                ),
                0..30
            ),
            window in 0i32..10i32,
        ) {
            let base = d(2026, 1, 1);
            let mut seen_ids = HashSet::new();
            let mut candidates = Vec::new();
            for (raw_id, feed_idx, is_card, day_offset, amt, desc) in rows {
                let id = Uuid::from_u128(raw_id);
                if !seen_ids.insert(id) {
                    continue;
                }
                candidates.push(MatchCandidate {
                    id,
                    feed_account_id: Uuid::from_u128(1000 + u128::from(feed_idx)),
                    feed_account_kind: if is_card { FeedAccountKind::CreditCard } else { FeedAccountKind::Bank },
                    posted_on: base + chrono::Duration::days(day_offset),
                    amount: Cents(amt),
                    description: desc,
                    status: TransactionStatus::Pending,
                });
            }

            let by_id: std::collections::HashMap<Uuid, &MatchCandidate> =
                candidates.iter().map(|c| (c.id, c)).collect();
            let res = run_matcher(&candidates, window);

            let mut used = HashSet::new();
            for p in &res.pairs {
                // Canonical order.
                prop_assert!(p.left_transaction_id < p.right_transaction_id);
                // One match per row.
                prop_assert!(used.insert(p.left_transaction_id));
                prop_assert!(used.insert(p.right_transaction_id));

                let l = by_id[&p.left_transaction_id];
                let r = by_id[&p.right_transaction_id];
                // Different feeds, exact opposite non-zero amounts, within window.
                prop_assert_ne!(l.feed_account_id, r.feed_account_id);
                prop_assert!(are_opposite_nonzero(l.amount, r.amount));
                prop_assert_eq!(p.amount.0, l.amount.0.abs());
                let dist = (l.posted_on - r.posted_on).num_days().abs();
                prop_assert_eq!(dist, p.date_distance_days);
                prop_assert!(dist <= i64::from(window));
                // No reversals.
                prop_assert!(!is_reversal_description(l.description.as_deref()));
                prop_assert!(!is_reversal_description(r.description.as_deref()));
                // Card direction respected.
                let (pos, neg) = if l.amount.0 > 0 { (l, r) } else { (r, l) };
                prop_assert!(is_plausible_card_direction(pos.feed_account_kind, neg.feed_account_kind));
            }
        }

        #[test]
        fn canonical_pair_is_symmetric_and_strictly_ordered(a in 1u128..10_000u128, b in 1u128..10_000u128) {
            let ua = Uuid::from_u128(a);
            let ub = Uuid::from_u128(b);
            if ua == ub {
                prop_assert_eq!(canonical_pair(ua, ub), Err(TransferError::SameTransaction));
            } else {
                let p1 = canonical_pair(ua, ub).unwrap();
                let p2 = canonical_pair(ub, ua).unwrap();
                prop_assert_eq!(p1, p2);
                prop_assert!(p1.0 < p1.1);
            }
        }
    }
}
