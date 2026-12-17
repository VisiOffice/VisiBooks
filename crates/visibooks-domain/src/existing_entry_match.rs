//! Match an imported bank/card transaction to an existing posted journal entry
//! (policy `MATCH_EXISTING_ENTRY_V1`, issue #56).
//!
//! Pure domain rules: no I/O, no clock, and no database.
//!
//! Matching links a pending bank row to a journal entry that was already booked
//! another way (manual entry, loan payment, check, transfer, invoice payment)
//! without creating a second journal entry.
//!
//! Eligibility invariants:
//! - The bank transaction is `pending`.
//! - The bank transaction's feed account is mapped to a GL account.
//! - The journal entry belongs to the same company.
//! - The journal entry is `posted` (neither `draft` nor `reversed`).
//! - The entry's `entry_date` is within ±7 calendar days of the row's
//!   `posted_on` (inclusive).
//! - The entry has a journal line on the feed's GL account, on the right side
//!   (`debit` for money in / positive row amount, `credit` for money out /
//!   negative row amount), for exactly `|amount|`.
//! - The entry is not already claimed by another active posting link on the
//!   same feed GL account (claims are per GL account so an inter-account entry
//!   such as a checking -> credit card payment can be claimed once by each side).

use std::fmt;

use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::ledger::{EntryStatus, Side};
use crate::mutation_policy::Outcome;

pub const MATCH_EXISTING_ENTRY_POLICY_NAME: &str = "MATCH_EXISTING_ENTRY";
pub const MATCH_EXISTING_ENTRY_POLICY_VERSION: i32 = 1;
pub const MATCH_EXISTING_ENTRY_V1: &str = "MATCH_EXISTING_ENTRY_V1";

/// Action recorded on `mutation_decisions` rows for existing-entry matching.
pub const MATCH_EXISTING_ENTRY_ACTION: &str = "match_existing_entry";

/// Relationship recorded in `transaction_postings.evidence` for existing-entry
/// matches.
pub const MATCH_LINEAGE_RELATIONSHIP: &str = "existing_entry_match";

/// Maximum calendar-day distance (`|entry_date - posted_on| <= 7`) between a
/// bank transaction and a candidate journal entry.
pub const MATCH_DATE_WINDOW_DAYS: i64 = 7;

/// Default candidate limit returned by `bank_transaction.match_candidates`.
pub const DEFAULT_MATCH_CANDIDATES_LIMIT: usize = 20;

/// Maximum candidate limit accepted by `bank_transaction.match_candidates`.
pub const MAX_MATCH_CANDIDATES_LIMIT: usize = 100;

/// Stable machine-readable reason why a bank transaction and journal entry
/// cannot be matched under `MATCH_EXISTING_ENTRY_V1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IneligibilityReason {
    TransactionNotPending,
    FeedAccountUnmapped,
    CompanyMismatch,
    NotPosted,
    Reversed,
    Date,
    Account,
    Side,
    Amount,
    AlreadyClaimed,
}

impl IneligibilityReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            IneligibilityReason::TransactionNotPending => "transaction_not_pending",
            IneligibilityReason::FeedAccountUnmapped => "feed_account_unmapped",
            IneligibilityReason::CompanyMismatch => "company_mismatch",
            IneligibilityReason::NotPosted => "not_posted",
            IneligibilityReason::Reversed => "reversed",
            IneligibilityReason::Date => "date",
            IneligibilityReason::Account => "account",
            IneligibilityReason::Side => "side",
            IneligibilityReason::Amount => "amount",
            IneligibilityReason::AlreadyClaimed => "already_claimed",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            IneligibilityReason::TransactionNotPending => "bank transaction is not pending",
            IneligibilityReason::FeedAccountUnmapped => "feed account is not mapped to a GL account",
            IneligibilityReason::CompanyMismatch => "journal entry belongs to a different company",
            IneligibilityReason::NotPosted => "journal entry is not posted",
            IneligibilityReason::Reversed => "journal entry has been reversed",
            IneligibilityReason::Date => "journal entry date is outside the ±7 day window",
            IneligibilityReason::Account => "journal entry has no line on the feed's GL account",
            IneligibilityReason::Side => "journal entry line on the feed's GL account is on the wrong side",
            IneligibilityReason::Amount => "journal entry line on the feed's GL account does not match |amount|",
            IneligibilityReason::AlreadyClaimed => {
                "journal entry is already claimed by another transaction on this GL account"
            }
        }
    }
}

impl fmt::Display for IneligibilityReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Input validation error for `bank_transaction.match_candidates`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MatchInputError {
    #[error("limit must be between 1 and {MAX_MATCH_CANDIDATES_LIMIT}")]
    InvalidLimit,
}

/// Validates and defaults the `limit` parameter for
/// `bank_transaction.match_candidates`.
pub fn validate_candidates_limit(limit: Option<usize>) -> Result<usize, MatchInputError> {
    let n = limit.unwrap_or(DEFAULT_MATCH_CANDIDATES_LIMIT);
    if n == 0 || n > MAX_MATCH_CANDIDATES_LIMIT {
        return Err(MatchInputError::InvalidLimit);
    }
    Ok(n)
}

/// Returns the required `(Side, Cents)` on the feed's GL account for a bank row
/// with signed `amount_cents`:
/// - negative (`amount < 0`, money out) -> `(Side::Credit, Cents(|amount|))`
/// - positive (`amount > 0`, money in) -> `(Side::Debit, Cents(amount))`
/// - zero or `i64::MIN` -> `None` (no positive journal line can match)
pub fn required_line_side_and_amount(amount_cents: Cents) -> Option<(Side, Cents)> {
    if amount_cents.0 == 0 {
        return None;
    }
    if amount_cents.0 < 0 {
        amount_cents.0.checked_neg().map(|abs| (Side::Credit, Cents(abs)))
    } else {
        Some((Side::Debit, amount_cents))
    }
}

/// Inclusive `[posted_on - 7 days, posted_on + 7 days]` date window.
pub fn match_date_window(posted_on: NaiveDate) -> (NaiveDate, NaiveDate) {
    let delta = Duration::days(MATCH_DATE_WINDOW_DAYS);
    (posted_on - delta, posted_on + delta)
}

/// Absolute calendar-day distance between `posted_on` and `entry_date`.
pub fn date_distance_days(posted_on: NaiveDate, entry_date: NaiveDate) -> i64 {
    (entry_date - posted_on).num_days().abs()
}

/// Checks row-level prerequisites before searching for match candidates.
pub fn check_row_prerequisites(
    status: TransactionStatus,
    feed_gl_account_id: Option<Uuid>,
) -> Vec<IneligibilityReason> {
    let mut reasons = Vec::new();
    if status != TransactionStatus::Pending {
        reasons.push(IneligibilityReason::TransactionNotPending);
    }
    if feed_gl_account_id.is_none() {
        reasons.push(IneligibilityReason::FeedAccountUnmapped);
    }
    reasons
}

/// Minimal bank transaction facts required for pure match evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchTransactionInput {
    pub id: Uuid,
    pub company_id: Uuid,
    pub status: TransactionStatus,
    pub posted_on: NaiveDate,
    pub amount_cents: Cents,
    pub feed_gl_account_id: Option<Uuid>,
}

/// One journal line on a candidate journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchEntryLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
}

/// Minimal journal entry facts required for pure match evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchEntryInput {
    pub id: Uuid,
    pub company_id: Uuid,
    pub status: EntryStatus,
    pub entry_date: NaiveDate,
    pub lines: Vec<MatchEntryLine>,
    /// True when another active posting link (or linked imported transaction)
    /// on the same feed GL account already claims this journal entry.
    pub claimed_on_feed_gl_account: bool,
}

/// Structured evidence persisted on `mutation_decisions` for
/// `MATCH_EXISTING_ENTRY_V1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchEvidence {
    pub policy_id: &'static str,
    pub transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub amount_cents: Cents,
    pub posted_on: NaiveDate,
    pub entry_date: NaiveDate,
    pub date_distance_days: i64,
    pub entry_status: EntryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feed_gl_account_id: Option<Uuid>,
    pub required_entry_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_side: Option<Side>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_amount_cents: Option<Cents>,
    pub date_window_days: i64,
    pub eligible: bool,
    pub reasons: Vec<IneligibilityReason>,
}

/// Result of evaluating `MATCH_EXISTING_ENTRY_V1` for one `(transaction, entry)`
/// pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchDecision {
    pub policy_id: &'static str,
    pub policy_name: &'static str,
    pub policy_version: i32,
    pub action: &'static str,
    pub outcome: Outcome,
    pub reason: &'static str,
    pub eligible: bool,
    pub reasons: Vec<IneligibilityReason>,
    pub evidence: MatchEvidence,
}

impl MatchDecision {
    pub fn is_eligible(&self) -> bool {
        self.eligible
    }

    /// Human-readable summary of all ineligibility reasons for error messages.
    pub fn refusal_detail(&self) -> String {
        if self.reasons.is_empty() {
            return "match invariants satisfied".to_owned();
        }
        let parts: Vec<String> = self
            .reasons
            .iter()
            .map(|r| format!("{} ({})", r.as_str(), r.description()))
            .collect();
        format!("cannot match transaction to journal entry: {}", parts.join("; "))
    }
}

/// Pure eligibility evaluator for `MATCH_EXISTING_ENTRY_V1`.
///
/// Collects every violated invariant into `reasons` in deterministic order so
/// callers, UI, and audit records always see the full explanation.
pub fn evaluate_match(txn: &MatchTransactionInput, entry: &MatchEntryInput) -> MatchDecision {
    let mut reasons = Vec::new();

    if txn.status != TransactionStatus::Pending {
        reasons.push(IneligibilityReason::TransactionNotPending);
    }
    if txn.feed_gl_account_id.is_none() {
        reasons.push(IneligibilityReason::FeedAccountUnmapped);
    }
    if entry.company_id != txn.company_id {
        reasons.push(IneligibilityReason::CompanyMismatch);
    }

    match entry.status {
        EntryStatus::Posted => {}
        EntryStatus::Reversed => reasons.push(IneligibilityReason::Reversed),
        EntryStatus::Draft => reasons.push(IneligibilityReason::NotPosted),
    }

    let distance = date_distance_days(txn.posted_on, entry.entry_date);
    if distance > MATCH_DATE_WINDOW_DAYS {
        reasons.push(IneligibilityReason::Date);
    }

    let required = required_line_side_and_amount(txn.amount_cents);
    if let Some(gl_id) = txn.feed_gl_account_id {
        let lines_on_gl: Vec<&MatchEntryLine> = entry.lines.iter().filter(|l| l.account_id == gl_id).collect();
        if lines_on_gl.is_empty() {
            reasons.push(IneligibilityReason::Account);
        } else {
            match required {
                None => reasons.push(IneligibilityReason::Amount),
                Some((req_side, req_amount)) => {
                    let has_exact = lines_on_gl.iter().any(|l| l.side == req_side && l.amount == req_amount);
                    if !has_exact {
                        let has_right_side = lines_on_gl.iter().any(|l| l.side == req_side);
                        if has_right_side {
                            reasons.push(IneligibilityReason::Amount);
                        } else {
                            reasons.push(IneligibilityReason::Side);
                            if !lines_on_gl.iter().any(|l| l.amount == req_amount) {
                                reasons.push(IneligibilityReason::Amount);
                            }
                        }
                    }
                }
            }
        }
    }

    if entry.claimed_on_feed_gl_account {
        reasons.push(IneligibilityReason::AlreadyClaimed);
    }

    let eligible = reasons.is_empty();
    let outcome = if eligible {
        Outcome::AutoExecute
    } else {
        Outcome::Reject
    };
    let primary_reason = reasons.first().map_or("invariants_satisfied", |r| r.as_str());

    let evidence = MatchEvidence {
        policy_id: MATCH_EXISTING_ENTRY_V1,
        transaction_id: txn.id,
        journal_entry_id: entry.id,
        amount_cents: txn.amount_cents,
        posted_on: txn.posted_on,
        entry_date: entry.entry_date,
        date_distance_days: distance,
        entry_status: entry.status,
        feed_gl_account_id: txn.feed_gl_account_id,
        required_entry_status: EntryStatus::Posted.as_str(),
        required_side: required.map(|(s, _)| s),
        required_amount_cents: required.map(|(_, a)| a),
        date_window_days: MATCH_DATE_WINDOW_DAYS,
        eligible,
        reasons: reasons.clone(),
    };

    MatchDecision {
        policy_id: MATCH_EXISTING_ENTRY_V1,
        policy_name: MATCH_EXISTING_ENTRY_POLICY_NAME,
        policy_version: MATCH_EXISTING_ENTRY_POLICY_VERSION,
        action: MATCH_EXISTING_ENTRY_ACTION,
        outcome,
        reason: primary_reason,
        eligible,
        reasons,
        evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn base_pair() -> (MatchTransactionInput, MatchEntryInput, Uuid, Uuid) {
        let company = Uuid::now_v7();
        let bank_gl = Uuid::now_v7();
        let expense_gl = Uuid::now_v7();
        let txn = MatchTransactionInput {
            id: Uuid::now_v7(),
            company_id: company,
            status: TransactionStatus::Pending,
            posted_on: d(2026, 1, 15),
            amount_cents: Cents(-5_790),
            feed_gl_account_id: Some(bank_gl),
        };
        let entry = MatchEntryInput {
            id: Uuid::now_v7(),
            company_id: company,
            status: EntryStatus::Posted,
            entry_date: d(2026, 1, 15),
            lines: vec![
                MatchEntryLine {
                    account_id: expense_gl,
                    side: Side::Debit,
                    amount: Cents(5_790),
                },
                MatchEntryLine {
                    account_id: bank_gl,
                    side: Side::Credit,
                    amount: Cents(5_790),
                },
            ],
            claimed_on_feed_gl_account: false,
        };
        (txn, entry, bank_gl, expense_gl)
    }

    #[test]
    fn eligible_outflow_and_inflow_satisfy_policy() {
        let (txn, entry, bank_gl, expense_gl) = base_pair();
        let dec = evaluate_match(&txn, &entry);
        assert!(dec.is_eligible());
        assert_eq!(dec.policy_id, "MATCH_EXISTING_ENTRY_V1");
        assert_eq!(dec.policy_name, "MATCH_EXISTING_ENTRY");
        assert_eq!(dec.policy_version, 1);
        assert_eq!(dec.action, "match_existing_entry");
        assert_eq!(dec.outcome, Outcome::AutoExecute);
        assert_eq!(dec.reason, "invariants_satisfied");
        assert!(dec.reasons.is_empty());
        assert_eq!(dec.evidence.required_side, Some(Side::Credit));
        assert_eq!(dec.evidence.required_amount_cents, Some(Cents(5_790)));

        // Positive inflow requires Debit on feed GL account.
        let inflow_txn = MatchTransactionInput {
            amount_cents: Cents(4_200),
            ..txn
        };
        let inflow_entry = MatchEntryInput {
            lines: vec![
                MatchEntryLine {
                    account_id: bank_gl,
                    side: Side::Debit,
                    amount: Cents(4_200),
                },
                MatchEntryLine {
                    account_id: expense_gl,
                    side: Side::Credit,
                    amount: Cents(4_200),
                },
            ],
            ..entry
        };
        let inflow_dec = evaluate_match(&inflow_txn, &inflow_entry);
        assert!(inflow_dec.is_eligible());
        assert_eq!(inflow_dec.evidence.required_side, Some(Side::Debit));
        assert_eq!(inflow_dec.evidence.required_amount_cents, Some(Cents(4_200)));
    }

    #[test]
    fn date_window_is_inclusive_at_plus_or_minus_7_days() {
        let (txn, mut entry, _, _) = base_pair();

        for offset in [-7, -1, 0, 1, 7] {
            entry.entry_date = txn.posted_on + Duration::days(offset);
            let dec = evaluate_match(&txn, &entry);
            assert!(dec.is_eligible(), "offset {offset} must be eligible");
            assert_eq!(dec.evidence.date_distance_days, offset.abs());
        }

        for offset in [-8, 8, -30, 30] {
            entry.entry_date = txn.posted_on + Duration::days(offset);
            let dec = evaluate_match(&txn, &entry);
            assert!(!dec.is_eligible(), "offset {offset} must be rejected");
            assert_eq!(dec.outcome, Outcome::Reject);
            assert_eq!(dec.reasons, vec![IneligibilityReason::Date]);
            assert_eq!(dec.reason, "date");
        }
    }

    #[test]
    fn distinguishes_draft_and_reversed_entries() {
        let (txn, mut entry, _, _) = base_pair();

        entry.status = EntryStatus::Draft;
        let draft = evaluate_match(&txn, &entry);
        assert!(!draft.is_eligible());
        assert_eq!(draft.reasons, vec![IneligibilityReason::NotPosted]);
        assert_eq!(draft.reason, "not_posted");

        entry.status = EntryStatus::Reversed;
        let reversed = evaluate_match(&txn, &entry);
        assert!(!reversed.is_eligible());
        assert_eq!(reversed.reasons, vec![IneligibilityReason::Reversed]);
        assert_eq!(reversed.reason, "reversed");
    }

    #[test]
    fn distinguishes_account_side_and_amount_mismatches() {
        let (txn, mut entry, bank_gl, expense_gl) = base_pair();

        // Wrong GL account altogether.
        let other_bank = Uuid::now_v7();
        entry.lines = vec![
            MatchEntryLine {
                account_id: expense_gl,
                side: Side::Debit,
                amount: Cents(5_790),
            },
            MatchEntryLine {
                account_id: other_bank,
                side: Side::Credit,
                amount: Cents(5_790),
            },
        ];
        let wrong_acct = evaluate_match(&txn, &entry);
        assert_eq!(wrong_acct.reasons, vec![IneligibilityReason::Account]);

        // Right account, right side, wrong amount.
        entry.lines = vec![
            MatchEntryLine {
                account_id: expense_gl,
                side: Side::Debit,
                amount: Cents(5_791),
            },
            MatchEntryLine {
                account_id: bank_gl,
                side: Side::Credit,
                amount: Cents(5_791),
            },
        ];
        let wrong_amt = evaluate_match(&txn, &entry);
        assert_eq!(wrong_amt.reasons, vec![IneligibilityReason::Amount]);

        // Right account, right amount, wrong side (reversal-shaped).
        entry.lines = vec![
            MatchEntryLine {
                account_id: bank_gl,
                side: Side::Debit,
                amount: Cents(5_790),
            },
            MatchEntryLine {
                account_id: expense_gl,
                side: Side::Credit,
                amount: Cents(5_790),
            },
        ];
        let wrong_side = evaluate_match(&txn, &entry);
        assert_eq!(wrong_side.reasons, vec![IneligibilityReason::Side]);

        // Right account, wrong side AND wrong amount.
        entry.lines = vec![
            MatchEntryLine {
                account_id: bank_gl,
                side: Side::Debit,
                amount: Cents(1_000),
            },
            MatchEntryLine {
                account_id: expense_gl,
                side: Side::Credit,
                amount: Cents(1_000),
            },
        ];
        let both = evaluate_match(&txn, &entry);
        assert_eq!(
            both.reasons,
            vec![IneligibilityReason::Side, IneligibilityReason::Amount]
        );
    }

    #[test]
    fn rejects_already_claimed_non_pending_unmapped_company_mismatch_and_zero_amount() {
        let (mut txn, mut entry, _, _) = base_pair();

        entry.claimed_on_feed_gl_account = true;
        assert_eq!(
            evaluate_match(&txn, &entry).reasons,
            vec![IneligibilityReason::AlreadyClaimed]
        );
        entry.claimed_on_feed_gl_account = false;

        txn.status = TransactionStatus::Matched;
        assert_eq!(
            evaluate_match(&txn, &entry).reasons,
            vec![IneligibilityReason::TransactionNotPending]
        );
        txn.status = TransactionStatus::Pending;

        let saved_gl = txn.feed_gl_account_id;
        txn.feed_gl_account_id = None;
        assert_eq!(
            evaluate_match(&txn, &entry).reasons,
            vec![IneligibilityReason::FeedAccountUnmapped]
        );
        txn.feed_gl_account_id = saved_gl;

        entry.company_id = Uuid::now_v7();
        assert_eq!(
            evaluate_match(&txn, &entry).reasons,
            vec![IneligibilityReason::CompanyMismatch]
        );
        entry.company_id = txn.company_id;

        txn.amount_cents = Cents::ZERO;
        assert_eq!(evaluate_match(&txn, &entry).reasons, vec![IneligibilityReason::Amount]);
    }

    #[test]
    fn inter_account_entry_is_eligible_for_both_sides_independently() {
        let company = Uuid::now_v7();
        let checking = Uuid::now_v7();
        let card = Uuid::now_v7();
        let entry_id = Uuid::now_v7();

        // Checking -> Card payment: Dr Card $42.00 / Cr Checking $42.00
        let entry_for_checking = MatchEntryInput {
            id: entry_id,
            company_id: company,
            status: EntryStatus::Posted,
            entry_date: d(2026, 2, 10),
            lines: vec![
                MatchEntryLine {
                    account_id: card,
                    side: Side::Debit,
                    amount: Cents(4_200),
                },
                MatchEntryLine {
                    account_id: checking,
                    side: Side::Credit,
                    amount: Cents(4_200),
                },
            ],
            claimed_on_feed_gl_account: false,
        };
        let checking_txn = MatchTransactionInput {
            id: Uuid::now_v7(),
            company_id: company,
            status: TransactionStatus::Pending,
            posted_on: d(2026, 2, 10),
            amount_cents: Cents(-4_200),
            feed_gl_account_id: Some(checking),
        };
        let card_txn = MatchTransactionInput {
            id: Uuid::now_v7(),
            company_id: company,
            status: TransactionStatus::Pending,
            posted_on: d(2026, 2, 9),
            amount_cents: Cents(4_200),
            feed_gl_account_id: Some(card),
        };

        assert!(evaluate_match(&checking_txn, &entry_for_checking).is_eligible());
        // Card side sees claimed_on_feed_gl_account = false even after checking claimed its side.
        assert!(evaluate_match(&card_txn, &entry_for_checking).is_eligible());
    }

    #[test]
    fn validate_candidates_limit_bounds() {
        assert_eq!(validate_candidates_limit(None), Ok(20));
        assert_eq!(validate_candidates_limit(Some(1)), Ok(1));
        assert_eq!(validate_candidates_limit(Some(100)), Ok(100));
        assert_eq!(validate_candidates_limit(Some(0)), Err(MatchInputError::InvalidLimit));
        assert_eq!(validate_candidates_limit(Some(101)), Err(MatchInputError::InvalidLimit));
    }

    proptest! {
        #[test]
        fn eligible_iff_all_invariants_hold(
            amount_abs in 1i64..10_000_000i64,
            outflow in any::<bool>(),
            day_offset in -30i64..=30i64,
            status_idx in 0u8..3,
            same_company in any::<bool>(),
            pending in any::<bool>(),
            mapped in any::<bool>(),
            claimed in any::<bool>(),
            flip_side in any::<bool>(),
            amount_delta in -2i64..=2i64,
        ) {
            let company = Uuid::now_v7();
            let bank_gl = Uuid::now_v7();
            let offset_gl = Uuid::now_v7();
            let posted_on = d(2026, 6, 15);
            let signed_amount = if outflow { -amount_abs } else { amount_abs };
            let expected_side = if outflow { Side::Credit } else { Side::Debit };
            let flip = |s: Side| match s {
                Side::Debit => Side::Credit,
                Side::Credit => Side::Debit,
            };
            let line_side = if flip_side { flip(expected_side) } else { expected_side };
            let line_amount = (amount_abs + amount_delta).max(1);

            let entry_status = match status_idx {
                0 => EntryStatus::Draft,
                1 => EntryStatus::Posted,
                _ => EntryStatus::Reversed,
            };

            let txn = MatchTransactionInput {
                id: Uuid::now_v7(),
                company_id: company,
                status: if pending { TransactionStatus::Pending } else { TransactionStatus::Ignored },
                posted_on,
                amount_cents: Cents(signed_amount),
                feed_gl_account_id: mapped.then_some(bank_gl),
            };
            let entry = MatchEntryInput {
                id: Uuid::now_v7(),
                company_id: if same_company { company } else { Uuid::now_v7() },
                status: entry_status,
                entry_date: posted_on + Duration::days(day_offset),
                lines: vec![
                    MatchEntryLine {
                        account_id: bank_gl,
                        side: line_side,
                        amount: Cents(line_amount),
                    },
                    MatchEntryLine {
                        account_id: offset_gl,
                        side: flip(line_side),
                        amount: Cents(line_amount),
                    },
                ],
                claimed_on_feed_gl_account: claimed,
            };

            let dec = evaluate_match(&txn, &entry);
            let expected_ok = pending
                && mapped
                && same_company
                && entry_status == EntryStatus::Posted
                && day_offset.abs() <= MATCH_DATE_WINDOW_DAYS
                && !flip_side
                && line_amount == amount_abs
                && !claimed;

            prop_assert_eq!(dec.is_eligible(), expected_ok);
            prop_assert_eq!(dec.reasons.is_empty(), expected_ok);
            prop_assert_eq!(
                dec.outcome,
                if expected_ok { Outcome::AutoExecute } else { Outcome::Reject }
            );
        }
    }
}
