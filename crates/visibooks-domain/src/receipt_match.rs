//! Pure domain rules for receipt-to-transaction candidate matching and
//! possible-duplicate receipt detection (issue #106).
//!
//! No I/O, no clock, no database. Every threshold, weight, cap, ordering, and
//! tie-breaker lives here and is tested without Postgres.
//!
//! Reuses [`crate::merchant_mapping`] for merchant normalization and token
//! overlap so every matcher in VisiBooks shares a single normalizer.

use std::cmp::Reverse;
use std::fmt;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::merchant_mapping;
use crate::receipt::ReceiptDocumentType;

// ── Receipt-to-transaction matching constants ────────────────────────────────

/// Inclusive calendar-day window around `extracted_transaction_date` (`±7 days`).
pub const MATCH_DATE_WINDOW_DAYS: i64 = 7;

/// Near-date window for the higher date score (`±2 days`).
pub const MATCH_NEAR_DATE_DAYS: i64 = 2;

/// Amount difference (inclusive) that still receives the tolerance weight.
pub const MATCH_AMOUNT_TOLERANCE_CENTS: i64 = 150;

/// Minimum allowed amount gap floor when outside tolerance (`max(20%, $25.00)`).
pub const MATCH_MAX_AMOUNT_GAP_FLOOR_CENTS: i64 = 2_500;

/// Minimum candidate score in hundredths (`0.20`) required to keep a match.
pub const MATCH_MIN_SCORE_HUNDREDTHS: u32 = 20;

/// Maximum confidence in hundredths (`0.99`) reported for a transaction match.
pub const MATCH_MAX_CONFIDENCE_HUNDREDTHS: u32 = 99;

/// Maximum number of ranked candidates returned by `receipt.match_candidates`.
pub const MATCH_MAX_CANDIDATES: usize = 5;

const WEIGHT_EXACT_AMOUNT: u32 = 50;
const WEIGHT_AMOUNT_TOLERANCE: u32 = 25;
const WEIGHT_SAME_DAY: u32 = 20;
const WEIGHT_NEAR_DATE: u32 = 15;
const WEIGHT_DATE_WINDOW: u32 = 5;
const WEIGHT_MERCHANT_OVERLAP: u32 = 25;
const WEIGHT_MERCHANT_PARTIAL: u32 = 10;
const WEIGHT_CARD_LAST4: u32 = 20;

// ── Possible-duplicate receipt detection constants ───────────────────────────

/// Lookback window (in days) for candidate receipt documents.
pub const DUPLICATE_WINDOW_DAYS: i64 = 120;

/// Maximum amount delta (inclusive) for duplicate candidate selection and scoring.
pub const DUPLICATE_AMOUNT_TOLERANCE_CENTS: i64 = 5;

/// Maximum date delta (inclusive) for the `near date` duplicate signal.
pub const DUPLICATE_DATE_TOLERANCE_DAYS: i64 = 3;

/// Maximum number of recent receipt rows examined for duplicate detection.
pub const DUPLICATE_MAX_CANDIDATES: i64 = 40;

/// Minimum integer score required to flag a possible duplicate.
pub const DUPLICATE_MIN_SCORE: u32 = 6;

/// Maximum confidence in hundredths (`0.98`) reported for a possible duplicate.
pub const DUPLICATE_MAX_CONFIDENCE_HUNDREDTHS: u32 = 98;

const DUP_SCORE_EXACT_AMOUNT: u32 = 4;
const DUP_SCORE_AMOUNT_TOLERANCE: u32 = 2;
const DUP_SCORE_SAME_DATE: u32 = 3;
const DUP_SCORE_NEAR_DATE: u32 = 1;
const DUP_SCORE_MERCHANT_MATCH: u32 = 3;
const DUP_SCORE_PARTIAL_MERCHANT: u32 = 1;
const DUP_SCORE_CARD_LAST4: u32 = 2;

// ── Receipt-to-transaction matching types & rules ────────────────────────────

/// Machine-readable reason contributing to a receipt-to-transaction match score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchReason {
    ExactAmount,
    AmountWithinTolerance,
    SameDay,
    NearDate,
    DateWindow,
    MerchantOverlap,
    MerchantPartial,
    CardLast4Match,
}

impl MatchReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            MatchReason::ExactAmount => "exact_amount",
            MatchReason::AmountWithinTolerance => "amount_within_tolerance",
            MatchReason::SameDay => "same_day",
            MatchReason::NearDate => "near_date",
            MatchReason::DateWindow => "date_window",
            MatchReason::MerchantOverlap => "merchant_overlap",
            MatchReason::MerchantPartial => "merchant_partial",
            MatchReason::CardLast4Match => "card_last4_match",
        }
    }
}

impl fmt::Display for MatchReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Receipt fields used to score imported transaction match candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptMatchInput<'a> {
    pub merchant_name: Option<&'a str>,
    pub total: Option<Cents>,
    pub transaction_date: Option<NaiveDate>,
    pub card_last4: Option<&'a str>,
}

/// Minimal imported bank/card transaction projection needed for match scoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionMatchCandidate {
    pub transaction_id: Uuid,
    pub posted_on: NaiveDate,
    pub amount: Cents,
    pub status: TransactionStatus,
    pub description: Option<String>,
    pub memo: Option<String>,
    pub contact_name: Option<String>,
}

/// Scored transaction candidate returned by [`score_transaction_match`] and
/// [`rank_transaction_matches`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredTransactionMatch {
    pub transaction_id: Uuid,
    pub posted_on: NaiveDate,
    /// Confidence in integer hundredths (`20..=99`, representing `0.20..=0.99`).
    pub confidence_hundredths: u32,
    pub reasons: Vec<MatchReason>,
}

impl ScoredTransactionMatch {
    /// Confidence as a 2-decimal `f64` in `[0.20, 0.99]`.
    pub fn confidence(&self) -> f64 {
        f64::from(self.confidence_hundredths) / 100.0
    }
}

/// Maximum permitted gap between `|txn.amount|` and `receipt_total` when outside
/// the 150-cent tolerance: `max(round(20% of receipt_total), 2_500)`.
///
/// Uses exact integer arithmetic (`(total + 2) / 5` for positive totals).
/// Because the denominator 5 is odd, there is never an exact half-way `.5` tie:
/// remainders 0, 1, 2 round down and remainders 3, 4 round up, matching Ruby's
/// `(amount * 0.2).round`. Non-positive totals always clamp to the 2,500-cent
/// floor.
pub fn max_amount_gap_cents(receipt_total: Cents) -> i128 {
    let twenty_percent = if receipt_total.0 > 0 {
        (i128::from(receipt_total.0) + 2) / 5
    } else {
        0
    };
    twenty_percent.max(i128::from(MATCH_MAX_AMOUNT_GAP_FLOOR_CENTS))
}

/// Inclusive `(from, to)` `posted_on` bounds (`±7 days`) for loading transaction
/// candidates when a receipt has an `extracted_transaction_date`.
pub fn match_date_bounds(receipt_date: NaiveDate) -> (NaiveDate, NaiveDate) {
    let window = Duration::days(MATCH_DATE_WINDOW_DAYS);
    (receipt_date - window, receipt_date + window)
}

/// Inclusive `(min_amount_cents, max_amount_cents)` bounds on negative
/// `imported_transactions.amount_cents` for a receipt with `receipt_total`.
///
/// Any negative transaction outside this range has `|(-amount) - receipt_total| > max_gap`
/// and would unconditionally be dropped by [`score_transaction_match`].
pub fn match_amount_bounds(receipt_total: Cents) -> (i64, i64) {
    let total = i128::from(receipt_total.0);
    let max_gap = max_amount_gap_cents(receipt_total);
    let min_amt = (-(total + max_gap)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let max_amt = (-(total - max_gap))
        .min(-1)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    (min_amt, max_amt)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Returns `true` if `needle` appears in `haystack` bounded by word boundaries
/// (`\bneedle\b`). Scans all occurrences so an embedded occurrence like `14242`
/// does not mask a later whole-word occurrence `4242`.
fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let first_is_word = needle.chars().next().is_some_and(is_word_char);
    let last_is_word = needle.chars().next_back().is_some_and(is_word_char);

    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let before_is_word = haystack[..start].chars().next_back().is_some_and(is_word_char);
        let after_is_word = haystack[end..].chars().next().is_some_and(is_word_char);
        if before_is_word != first_is_word && after_is_word != last_is_word {
            return true;
        }
        // Advance past the first character at `start` to find any later occurrence.
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Joins optional `memo`, `description`, and `contact_name` with spaces,
/// matching Rails `[txn.memo, txn.description, txn.contact&.name].compact.join(" ")`.
fn build_transaction_text(memo: Option<&str>, description: Option<&str>, contact_name: Option<&str>) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(m) = memo {
        parts.push(m);
    }
    if let Some(d) = description {
        parts.push(d);
    }
    if let Some(c) = contact_name {
        parts.push(c);
    }
    parts.join(" ")
}

/// Scores one imported transaction against a receipt.
///
/// Returns `None` when the transaction is ineligible (status not
/// `pending`/`categorized`, non-negative amount, outside the ±7-day window when
/// the receipt has a date), when the amount gap exceeds
/// `max(round(20% of receipt total), 2_500)`, or when total score is `< 0.20`.
pub fn score_transaction_match(
    receipt: &ReceiptMatchInput<'_>,
    txn: &TransactionMatchCandidate,
) -> Option<ScoredTransactionMatch> {
    if !matches!(txn.status, TransactionStatus::Pending | TransactionStatus::Categorized) {
        return None;
    }
    if txn.amount.0 >= 0 {
        return None;
    }

    let normalized_merchant = merchant_mapping::normalize_opt(receipt.merchant_name);
    let receipt_tokens = merchant_mapping::fuzzy_tokens(&normalized_merchant);
    let card_last4 = receipt.card_last4.map(str::trim).filter(|s| !s.is_empty());

    score_transaction_match_prepared(
        receipt.total,
        receipt.transaction_date,
        &receipt_tokens,
        card_last4,
        txn,
    )
}

fn score_transaction_match_prepared(
    receipt_total: Option<Cents>,
    receipt_date: Option<NaiveDate>,
    receipt_tokens: &[&str],
    card_last4: Option<&str>,
    txn: &TransactionMatchCandidate,
) -> Option<ScoredTransactionMatch> {
    let mut reasons = Vec::with_capacity(4);
    let mut score: u32 = 0;

    if let Some(total) = receipt_total {
        let txn_abs = i128::from(txn.amount.0).abs();
        let rec_total = i128::from(total.0);
        let diff = (txn_abs - rec_total).abs();
        if diff == 0 {
            score += WEIGHT_EXACT_AMOUNT;
            reasons.push(MatchReason::ExactAmount);
        } else if diff <= i128::from(MATCH_AMOUNT_TOLERANCE_CENTS) {
            score += WEIGHT_AMOUNT_TOLERANCE;
            reasons.push(MatchReason::AmountWithinTolerance);
        } else if diff > max_amount_gap_cents(total) {
            return None;
        }
    }

    if let Some(r_date) = receipt_date {
        let delta_days = (txn.posted_on - r_date).num_days().abs();
        if delta_days > MATCH_DATE_WINDOW_DAYS {
            return None;
        }
        if delta_days == 0 {
            score += WEIGHT_SAME_DAY;
            reasons.push(MatchReason::SameDay);
        } else if delta_days <= MATCH_NEAR_DATE_DAYS {
            score += WEIGHT_NEAR_DATE;
            reasons.push(MatchReason::NearDate);
        } else {
            score += WEIGHT_DATE_WINDOW;
            reasons.push(MatchReason::DateWindow);
        }
    }

    let txn_text = build_transaction_text(
        txn.memo.as_deref(),
        txn.description.as_deref(),
        txn.contact_name.as_deref(),
    );

    if !receipt_tokens.is_empty() {
        let txn_norm = merchant_mapping::normalize(&txn_text);
        if !txn_norm.is_empty() {
            let matched = merchant_mapping::token_overlap(receipt_tokens, &txn_norm);
            let total_tokens = receipt_tokens.len();
            // Exact integer comparisons:
            //   matched / total >= 0.75  <=>  matched * 4 >= total * 3
            //   matched / total >= 0.40  <=>  matched * 5 >= total * 2
            if matched * 4 >= total_tokens * 3 {
                score += WEIGHT_MERCHANT_OVERLAP;
                reasons.push(MatchReason::MerchantOverlap);
            } else if matched * 5 >= total_tokens * 2 {
                score += WEIGHT_MERCHANT_PARTIAL;
                reasons.push(MatchReason::MerchantPartial);
            }
        }
    }

    if let Some(last4) = card_last4
        && contains_whole_word(&txn_text, last4)
    {
        score += WEIGHT_CARD_LAST4;
        reasons.push(MatchReason::CardLast4Match);
    }

    if score < MATCH_MIN_SCORE_HUNDREDTHS {
        return None;
    }

    Some(ScoredTransactionMatch {
        transaction_id: txn.transaction_id,
        posted_on: txn.posted_on,
        confidence_hundredths: score.min(MATCH_MAX_CONFIDENCE_HUNDREDTHS),
        reasons,
    })
}

/// Scores, filters, sorts (capped confidence descending, `posted_on` ascending,
/// `transaction_id` ascending), and returns up to [`MATCH_MAX_CANDIDATES`] (5)
/// transaction match candidates for `receipt`.
pub fn rank_transaction_matches(
    receipt: &ReceiptMatchInput<'_>,
    candidates: &[TransactionMatchCandidate],
) -> Vec<ScoredTransactionMatch> {
    let normalized_merchant = merchant_mapping::normalize_opt(receipt.merchant_name);
    let receipt_tokens = merchant_mapping::fuzzy_tokens(&normalized_merchant);
    let card_last4 = receipt.card_last4.map(str::trim).filter(|s| !s.is_empty());

    let mut scored: Vec<ScoredTransactionMatch> = candidates
        .iter()
        .filter(|txn| {
            matches!(txn.status, TransactionStatus::Pending | TransactionStatus::Categorized) && txn.amount.0 < 0
        })
        .filter_map(|txn| {
            score_transaction_match_prepared(
                receipt.total,
                receipt.transaction_date,
                &receipt_tokens,
                card_last4,
                txn,
            )
        })
        .collect();

    scored.sort_by_key(|c| (Reverse(c.confidence_hundredths), c.posted_on, c.transaction_id));
    scored.truncate(MATCH_MAX_CANDIDATES);
    scored
}

// ── Possible-duplicate receipt detection types & rules ───────────────────────

/// Human-readable reason contributing to a possible-duplicate receipt match.
/// Serializes to the exact Rails string values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DuplicateReason {
    #[serde(rename = "exact amount")]
    ExactAmount,
    #[serde(rename = "amount within tolerance")]
    AmountWithinTolerance,
    #[serde(rename = "same date")]
    SameDate,
    #[serde(rename = "near date")]
    NearDate,
    #[serde(rename = "merchant match")]
    MerchantMatch,
    #[serde(rename = "partial merchant match")]
    PartialMerchantMatch,
    #[serde(rename = "card last4 match")]
    CardLast4Match,
}

impl DuplicateReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            DuplicateReason::ExactAmount => "exact amount",
            DuplicateReason::AmountWithinTolerance => "amount within tolerance",
            DuplicateReason::SameDate => "same date",
            DuplicateReason::NearDate => "near date",
            DuplicateReason::MerchantMatch => "merchant match",
            DuplicateReason::PartialMerchantMatch => "partial merchant match",
            DuplicateReason::CardLast4Match => "card last4 match",
        }
    }

    const fn is_amount(self) -> bool {
        matches!(
            self,
            DuplicateReason::ExactAmount | DuplicateReason::AmountWithinTolerance
        )
    }

    const fn is_merchant_or_card(self) -> bool {
        matches!(
            self,
            DuplicateReason::MerchantMatch | DuplicateReason::PartialMerchantMatch | DuplicateReason::CardLast4Match
        )
    }
}

impl fmt::Display for DuplicateReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fields of the subject receipt document being checked for duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplicateReceiptInput<'a> {
    pub id: Uuid,
    pub total: Option<Cents>,
    pub transaction_date: Option<NaiveDate>,
    pub merchant_name: Option<&'a str>,
    pub card_last4: Option<&'a str>,
}

/// Minimal projection of another receipt document in the company used as a
/// duplicate candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCandidate {
    pub id: Uuid,
    pub document_type: ReceiptDocumentType,
    pub total: Option<Cents>,
    pub transaction_date: Option<NaiveDate>,
    pub merchant_name: Option<String>,
    pub card_last4: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Winning possible-duplicate match recorded on `extraction_result.possible_duplicate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMatch {
    pub receipt_document_id: Uuid,
    pub score: u32,
    /// Confidence in integer hundredths (`60..=98`, representing `0.60..=0.98`).
    pub confidence_hundredths: u32,
    pub reasons: Vec<DuplicateReason>,
}

impl DuplicateMatch {
    /// Confidence as a 2-decimal `f64` (`min(score / 10, 0.98)`).
    pub fn confidence(&self) -> f64 {
        f64::from(self.confidence_hundredths) / 100.0
    }

    /// Human-readable warning message matching Rails
    /// `"Possible duplicate of receipt #<id> (<reasons joined by ' + '>)"`.
    pub fn message(&self) -> String {
        let joined = self.reasons.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(" + ");
        format!("Possible duplicate of receipt #{} ({joined})", self.receipt_document_id)
    }

    /// Serializes to the JSON object persisted under
    /// `receipt_documents.extraction_result["possible_duplicate"]`.
    pub fn to_json(&self) -> Value {
        json!({
            "receipt_document_id": self.receipt_document_id,
            "confidence": self.confidence(),
            "reasons": self.reasons,
            "message": self.message(),
        })
    }
}

/// Returns `true` when `receipt` has enough extracted signal to run duplicate
/// detection: a total AND at least one of date, non-blank normalized merchant,
/// or non-blank card last 4.
pub fn is_duplicate_eligible(receipt: &DuplicateReceiptInput<'_>) -> bool {
    if receipt.total.is_none() {
        return false;
    }
    let has_date = receipt.transaction_date.is_some();
    let has_merchant = !merchant_mapping::normalize_opt(receipt.merchant_name).is_empty();
    let has_card = receipt.card_last4.is_some_and(|s| !s.trim().is_empty());
    has_date || has_merchant || has_card
}

/// Earliest `created_at` timestamp (inclusive) for duplicate candidate queries
/// (`now - 120 days`).
pub fn duplicate_window_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - Duration::days(DUPLICATE_WINDOW_DAYS)
}

/// Inclusive `(min_total_cents, max_total_cents)` bounds (`total ± 5 cents`)
/// for duplicate candidate queries.
pub fn duplicate_total_bounds(total: Cents) -> (i64, i64) {
    (
        total.0.saturating_sub(DUPLICATE_AMOUNT_TOLERANCE_CENTS),
        total.0.saturating_add(DUPLICATE_AMOUNT_TOLERANCE_CENTS),
    )
}

/// Scores one candidate receipt as a possible duplicate of `receipt`.
pub fn score_duplicate_candidate(
    receipt: &DuplicateReceiptInput<'_>,
    candidate: &DuplicateCandidate,
) -> Option<DuplicateMatch> {
    let rec_total = receipt.total?;
    let rec_merchant = merchant_mapping::normalize_opt(receipt.merchant_name);
    let rec_card = receipt.card_last4.map(str::trim).filter(|s| !s.is_empty());
    if receipt.transaction_date.is_none() && rec_merchant.is_empty() && rec_card.is_none() {
        return None;
    }
    score_duplicate_candidate_prepared(
        receipt.id,
        rec_total,
        receipt.transaction_date,
        &rec_merchant,
        rec_card,
        candidate,
    )
}

fn score_duplicate_candidate_prepared(
    receipt_id: Uuid,
    rec_total: Cents,
    rec_date: Option<NaiveDate>,
    rec_merchant: &str,
    rec_card: Option<&str>,
    candidate: &DuplicateCandidate,
) -> Option<DuplicateMatch> {
    if candidate.id == receipt_id || candidate.document_type != ReceiptDocumentType::Receipt {
        return None;
    }
    let cand_total = candidate.total?;

    let mut reasons = Vec::with_capacity(4);
    let mut score: u32 = 0;

    let amount_delta = (i128::from(cand_total.0) - i128::from(rec_total.0)).abs();
    if amount_delta == 0 {
        reasons.push(DuplicateReason::ExactAmount);
        score += DUP_SCORE_EXACT_AMOUNT;
    } else if amount_delta <= i128::from(DUPLICATE_AMOUNT_TOLERANCE_CENTS) {
        reasons.push(DuplicateReason::AmountWithinTolerance);
        score += DUP_SCORE_AMOUNT_TOLERANCE;
    }

    if let (Some(r_date), Some(c_date)) = (rec_date, candidate.transaction_date) {
        let days = (r_date - c_date).num_days().abs();
        if days == 0 {
            reasons.push(DuplicateReason::SameDate);
            score += DUP_SCORE_SAME_DATE;
        } else if days <= DUPLICATE_DATE_TOLERANCE_DAYS {
            reasons.push(DuplicateReason::NearDate);
            score += DUP_SCORE_NEAR_DATE;
        }
    }

    let cand_merchant = merchant_mapping::normalize_opt(candidate.merchant_name.as_deref());
    if !rec_merchant.is_empty() && !cand_merchant.is_empty() {
        if rec_merchant == cand_merchant {
            reasons.push(DuplicateReason::MerchantMatch);
            score += DUP_SCORE_MERCHANT_MATCH;
        } else if rec_merchant.contains(&cand_merchant) || cand_merchant.contains(rec_merchant) {
            reasons.push(DuplicateReason::PartialMerchantMatch);
            score += DUP_SCORE_PARTIAL_MERCHANT;
        }
    }

    if let (Some(r_card), Some(c_card)) = (
        rec_card,
        candidate.card_last4.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) && r_card == c_card
    {
        reasons.push(DuplicateReason::CardLast4Match);
        score += DUP_SCORE_CARD_LAST4;
    }

    if score < DUPLICATE_MIN_SCORE {
        return None;
    }
    if !reasons.iter().any(|r| r.is_amount()) {
        return None;
    }
    if !reasons.iter().any(|r| r.is_merchant_or_card()) {
        return None;
    }

    let confidence_hundredths = (score * 10).min(DUPLICATE_MAX_CONFIDENCE_HUNDREDTHS);
    Some(DuplicateMatch {
        receipt_document_id: candidate.id,
        score,
        confidence_hundredths,
        reasons,
    })
}

/// Evaluates `candidates` and returns the highest-confidence possible duplicate
/// match for `receipt`.
///
/// Ties on capped confidence prefer the newest candidate (`created_at DESC`,
/// then `id DESC`), matching Rails' `order(created_at: :desc)` combined with
/// `Enumerable#max_by(&:confidence)` (which keeps the first maximum).
pub fn detect_possible_duplicate(
    receipt: &DuplicateReceiptInput<'_>,
    candidates: &[DuplicateCandidate],
) -> Option<DuplicateMatch> {
    let rec_total = receipt.total?;
    let rec_merchant = merchant_mapping::normalize_opt(receipt.merchant_name);
    let rec_card = receipt.card_last4.map(str::trim).filter(|s| !s.is_empty());
    if receipt.transaction_date.is_none() && rec_merchant.is_empty() && rec_card.is_none() {
        return None;
    }

    let mut best: Option<(DuplicateMatch, DateTime<Utc>, Uuid)> = None;
    for candidate in candidates {
        let Some(m) = score_duplicate_candidate_prepared(
            receipt.id,
            rec_total,
            receipt.transaction_date,
            &rec_merchant,
            rec_card,
            candidate,
        ) else {
            continue;
        };
        let key = (m.confidence_hundredths, candidate.created_at, candidate.id);
        match &best {
            None => best = Some((m, candidate.created_at, candidate.id)),
            Some((cur, cur_created, cur_id)) if key > (cur.confidence_hundredths, *cur_created, *cur_id) => {
                best = Some((m, candidate.created_at, candidate.id));
            }
            _ => {}
        }
    }
    best.map(|(m, _, _)| m)
}

/// Returns a copy of `extraction_result` with `"possible_duplicate"` set to
/// `dup` when `Some`, or removed when `None`. Preserves all other keys (such as
/// extracted field objects and `_meta`).
pub fn apply_possible_duplicate_to_extraction_result(extraction_result: &Value, dup: Option<&DuplicateMatch>) -> Value {
    let mut map = extraction_result.as_object().cloned().unwrap_or_else(Map::new);
    match dup {
        Some(m) => {
            map.insert("possible_duplicate".into(), m.to_json());
        }
        None => {
            map.remove("possible_duplicate");
        }
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use proptest::prelude::*;

    use super::*;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn ts(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap()
    }

    fn uuid_n(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn txn(id: u128, posted_on: NaiveDate, amount_cents: i64, description: Option<&str>) -> TransactionMatchCandidate {
        TransactionMatchCandidate {
            transaction_id: uuid_n(id),
            posted_on,
            amount: Cents(amount_cents),
            status: TransactionStatus::Pending,
            description: description.map(ToOwned::to_owned),
            memo: None,
            contact_name: None,
        }
    }

    // ── Receipt matcher: table tests pinning every threshold & boundary ──────

    #[test]
    fn matcher_amount_thresholds_and_20_percent_integer_rounding_boundaries() {
        // Verify integer arithmetic for max(round(20% of total), 2_500):
        // remainders 0,1,2 round down; remainders 3,4 round up; floor is 2_500.
        assert_eq!(max_amount_gap_cents(Cents(0)), 2_500);
        assert_eq!(max_amount_gap_cents(Cents(-10_000)), 2_500);
        assert_eq!(max_amount_gap_cents(Cents(5_000)), 2_500);
        assert_eq!(max_amount_gap_cents(Cents(12_500)), 2_500);
        assert_eq!(max_amount_gap_cents(Cents(12_502)), 2_500); // 2500.4 -> 2500
        assert_eq!(max_amount_gap_cents(Cents(12_503)), 2_501); // 2500.6 -> 2501
        assert_eq!(max_amount_gap_cents(Cents(12_504)), 2_501); // 2500.8 -> 2501
        assert_eq!(max_amount_gap_cents(Cents(20_000)), 4_000);

        struct Case {
            label: &'static str,
            receipt_total: i64,
            txn_amount: i64,
            // Same-day date (+0.20) ensures non-dropped rows survive the 0.20 floor.
            expected_hundredths: Option<u32>,
            expected_amount_reason: Option<MatchReason>,
        }

        let cases = [
            Case {
                label: "exact amount (+0.50 + 0.20 same_day = 0.70)",
                receipt_total: 10_000,
                txn_amount: -10_000,
                expected_hundredths: Some(70),
                expected_amount_reason: Some(MatchReason::ExactAmount),
            },
            Case {
                label: "1 cent off -> tolerance (+0.25 + 0.20 = 0.45)",
                receipt_total: 10_000,
                txn_amount: -10_001,
                expected_hundredths: Some(45),
                expected_amount_reason: Some(MatchReason::AmountWithinTolerance),
            },
            Case {
                label: "150 cents off -> tolerance boundary (+0.25 + 0.20 = 0.45)",
                receipt_total: 10_000,
                txn_amount: -10_150,
                expected_hundredths: Some(45),
                expected_amount_reason: Some(MatchReason::AmountWithinTolerance),
            },
            Case {
                label: "150 cents below -> tolerance boundary (+0.25 + 0.20 = 0.45)",
                receipt_total: 10_000,
                txn_amount: -9_850,
                expected_hundredths: Some(45),
                expected_amount_reason: Some(MatchReason::AmountWithinTolerance),
            },
            Case {
                label: "151 cents off -> outside tolerance, within 2500 floor (+0.00 + 0.20 = 0.20)",
                receipt_total: 10_000,
                txn_amount: -10_151,
                expected_hundredths: Some(20),
                expected_amount_reason: None,
            },
            Case {
                label: "at 2500-cent floor boundary -> kept (+0.00 + 0.20 = 0.20)",
                receipt_total: 10_000,
                txn_amount: -12_500,
                expected_hundredths: Some(20),
                expected_amount_reason: None,
            },
            Case {
                label: "1 cent past 2500-cent floor -> dropped",
                receipt_total: 10_000,
                txn_amount: -12_501,
                expected_hundredths: None,
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 12502 -> max_gap 2500, diff 2500 kept",
                receipt_total: 12_502,
                txn_amount: -15_002,
                expected_hundredths: Some(20),
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 12502 -> max_gap 2500, diff 2501 dropped",
                receipt_total: 12_502,
                txn_amount: -15_003,
                expected_hundredths: None,
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 12503 -> max_gap 2501, diff 2501 kept",
                receipt_total: 12_503,
                txn_amount: -15_004,
                expected_hundredths: Some(20),
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 12503 -> max_gap 2501, diff 2502 dropped",
                receipt_total: 12_503,
                txn_amount: -15_005,
                expected_hundredths: None,
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 20000 -> max_gap 4000, diff 4000 kept",
                receipt_total: 20_000,
                txn_amount: -24_000,
                expected_hundredths: Some(20),
                expected_amount_reason: None,
            },
            Case {
                label: "20% rule: 20000 -> max_gap 4000, diff 4001 dropped",
                receipt_total: 20_000,
                txn_amount: -24_001,
                expected_hundredths: None,
                expected_amount_reason: None,
            },
        ];

        for c in cases {
            let receipt = ReceiptMatchInput {
                merchant_name: None,
                total: Some(Cents(c.receipt_total)),
                transaction_date: Some(d(2026, 4, 10)),
                card_last4: None,
            };
            let cand = txn(1, d(2026, 4, 10), c.txn_amount, Some("UNRELATED"));
            let res = score_transaction_match(&receipt, &cand);
            assert_eq!(
                res.as_ref().map(|r| r.confidence_hundredths),
                c.expected_hundredths,
                "case failed: {}",
                c.label
            );
            if let Some(reason) = c.expected_amount_reason {
                assert!(
                    res.as_ref().unwrap().reasons.contains(&reason),
                    "missing reason {reason:?} in case: {}",
                    c.label
                );
            } else if let Some(r) = res {
                assert!(
                    !r.reasons.contains(&MatchReason::ExactAmount)
                        && !r.reasons.contains(&MatchReason::AmountWithinTolerance),
                    "unexpected amount reason in case: {}",
                    c.label
                );
            }
        }
    }

    #[test]
    fn matcher_date_window_thresholds_at_every_boundary() {
        // Exact amount (+0.50) isolates date weights across every day delta.
        let receipt = ReceiptMatchInput {
            merchant_name: None,
            total: Some(Cents(5_000)),
            transaction_date: Some(d(2026, 4, 10)),
            card_last4: None,
        };

        let table: &[(NaiveDate, Option<(u32, MatchReason)>)] = &[
            (d(2026, 4, 2), None),                                 // -8 days -> excluded
            (d(2026, 4, 3), Some((55, MatchReason::DateWindow))),  // -7 days -> +0.05
            (d(2026, 4, 7), Some((55, MatchReason::DateWindow))),  // -3 days -> +0.05
            (d(2026, 4, 8), Some((65, MatchReason::NearDate))),    // -2 days -> +0.15
            (d(2026, 4, 9), Some((65, MatchReason::NearDate))),    // -1 day  -> +0.15
            (d(2026, 4, 10), Some((70, MatchReason::SameDay))),    //  0 days -> +0.20
            (d(2026, 4, 11), Some((65, MatchReason::NearDate))),   // +1 day  -> +0.15
            (d(2026, 4, 12), Some((65, MatchReason::NearDate))),   // +2 days -> +0.15
            (d(2026, 4, 13), Some((55, MatchReason::DateWindow))), // +3 days -> +0.05
            (d(2026, 4, 17), Some((55, MatchReason::DateWindow))), // +7 days -> +0.05
            (d(2026, 4, 18), None),                                // +8 days -> excluded
        ];

        for &(posted_on, expected) in table {
            let res = score_transaction_match(&receipt, &txn(1, posted_on, -5_000, None));
            match expected {
                None => assert!(res.is_none(), "expected exclusion for {posted_on}"),
                Some((score, reason)) => {
                    let r = res.unwrap_or_else(|| panic!("expected match for {posted_on}"));
                    assert_eq!(r.confidence_hundredths, score, "score mismatch for {posted_on}");
                    assert_eq!(r.reasons, vec![MatchReason::ExactAmount, reason]);
                }
            }
        }
    }

    #[test]
    fn matcher_merchant_overlap_thresholds_and_sources() {
        struct MerchantCase<'a> {
            merchant: &'a str,
            desc: Option<&'a str>,
            memo: Option<&'a str>,
            contact: Option<&'a str>,
            expected_score: u32,
            expected_reason: Option<MatchReason>,
        }

        // Exact amount (+0.50) isolates merchant overlap ratios:
        //   >= 0.75 -> +0.25 (merchant_overlap)
        //   >= 0.40 -> +0.10 (merchant_partial)
        //   <  0.40 -> +0.00 (no reason)
        let table = [
            // 4/4 = 1.00 -> merchant_overlap (+0.25)
            MerchantCase {
                merchant: "NORTHWIND TIMBER SUPPLY YARD LLC",
                desc: Some("NORTHWIND TIMBER SUPPLY YARD"),
                memo: None,
                contact: None,
                expected_score: 75,
                expected_reason: Some(MatchReason::MerchantOverlap),
            },
            // 3/4 = 0.75 exact boundary -> merchant_overlap (+0.25)
            MerchantCase {
                merchant: "ALPHA BETA GAMMA DELTA",
                desc: Some("ALPHA BETA GAMMA"),
                memo: None,
                contact: None,
                expected_score: 75,
                expected_reason: Some(MatchReason::MerchantOverlap),
            },
            // 2/3 = 0.667 (< 0.75, >= 0.40) -> merchant_partial (+0.10)
            MerchantCase {
                merchant: "ALPHA BETA GAMMA",
                desc: Some("ALPHA BETA"),
                memo: None,
                contact: None,
                expected_score: 60,
                expected_reason: Some(MatchReason::MerchantPartial),
            },
            // 2/5 = 0.40 exact boundary -> merchant_partial (+0.10)
            MerchantCase {
                merchant: "ALPHA BETA GAMMA DELTA EPSILON",
                desc: Some("ALPHA BETA"),
                memo: None,
                contact: None,
                expected_score: 60,
                expected_reason: Some(MatchReason::MerchantPartial),
            },
            // 1/3 = 0.333 (< 0.40) -> no merchant score
            MerchantCase {
                merchant: "ALPHA BETA GAMMA",
                desc: Some("ALPHA"),
                memo: None,
                contact: None,
                expected_score: 50,
                expected_reason: None,
            },
            // Short (< 3 char) tokens are ignored: "AB" ignored, only "CAFE" counts -> 1/1 = 1.00
            MerchantCase {
                merchant: "AB CAFE CO",
                desc: Some("SQ *CAFE DOWNTOWN"),
                memo: None,
                contact: None,
                expected_score: 75,
                expected_reason: Some(MatchReason::MerchantOverlap),
            },
            // All tokens < 3 chars -> 0 overlap
            MerchantCase {
                merchant: "AB CD",
                desc: Some("AB CD"),
                memo: None,
                contact: None,
                expected_score: 50,
                expected_reason: None,
            },
            // Matches via memo and contact_name, not only description
            MerchantCase {
                merchant: "CASCADE HARDWARE",
                desc: Some("POS DEBIT"),
                memo: Some("CASCADE"),
                contact: Some("Hardware Supply"),
                expected_score: 75,
                expected_reason: Some(MatchReason::MerchantOverlap),
            },
            // Substring containment in either direction
            MerchantCase {
                merchant: "TIMBERYARD",
                desc: Some("TIMBER"),
                memo: None,
                contact: None,
                expected_score: 75,
                expected_reason: Some(MatchReason::MerchantOverlap),
            },
        ];

        for c in table {
            let receipt = ReceiptMatchInput {
                merchant_name: Some(c.merchant),
                total: Some(Cents(5_000)),
                transaction_date: None,
                card_last4: None,
            };
            let cand = TransactionMatchCandidate {
                transaction_id: uuid_n(1),
                posted_on: d(2026, 4, 10),
                amount: Cents(-5_000),
                status: TransactionStatus::Pending,
                description: c.desc.map(ToOwned::to_owned),
                memo: c.memo.map(ToOwned::to_owned),
                contact_name: c.contact.map(ToOwned::to_owned),
            };
            let res = score_transaction_match(&receipt, &cand).expect("must match on exact amount");
            assert_eq!(
                res.confidence_hundredths, c.expected_score,
                "score mismatch for merchant={:?}, desc={:?}",
                c.merchant, c.desc
            );
            match c.expected_reason {
                Some(r) => assert!(res.reasons.contains(&r), "expected {r:?} for {:?}", c.merchant),
                None => assert_eq!(res.reasons, vec![MatchReason::ExactAmount]),
            }
        }
    }

    #[test]
    fn matcher_card_last4_whole_word_boundaries() {
        let receipt = ReceiptMatchInput {
            merchant_name: None,
            total: None,
            transaction_date: None,
            card_last4: Some("4821"),
        };

        let should_match = [
            (Some("CARD 4821 PURCHASE"), None, None),
            (Some("POS*4821 CAFE"), None, None),
            (Some("4821"), None, None),
            (Some("XXXX-4821"), None, None),
            (Some("REF 14821 CARD 4821"), None, None), // embedded first, whole word second
            (None, Some("Paid with card #4821"), None),
            (None, None, Some("Fleet 4821")),
        ];
        for (desc, memo, contact) in should_match {
            let cand = TransactionMatchCandidate {
                transaction_id: uuid_n(1),
                posted_on: d(2026, 4, 10),
                amount: Cents(-1_200),
                status: TransactionStatus::Pending,
                description: desc.map(ToOwned::to_owned),
                memo: memo.map(ToOwned::to_owned),
                contact_name: contact.map(ToOwned::to_owned),
            };
            let res = score_transaction_match(&receipt, &cand)
                .unwrap_or_else(|| panic!("expected card match for desc={desc:?} memo={memo:?} contact={contact:?}"));
            assert_eq!(res.confidence_hundredths, 20);
            assert_eq!(res.reasons, vec![MatchReason::CardLast4Match]);
        }

        let should_not_match = [
            "ORDER 14821",
            "ORDER 48210",
            "CARD_4821",
            "X4821",
            "4821X",
            "NO CARD HERE",
        ];
        for desc in should_not_match {
            let cand = txn(1, d(2026, 4, 10), -1_200, Some(desc));
            assert!(
                score_transaction_match(&receipt, &cand).is_none(),
                "must NOT match card last4 in {desc:?}"
            );
        }
    }

    #[test]
    fn matcher_score_floor_confidence_cap_status_sign_and_top_5_ordering() {
        // Floor boundary: 0.15 dropped, 0.20 kept.
        let r_floor = ReceiptMatchInput {
            merchant_name: Some("ALPHA BETA GAMMA"),
            total: None,
            transaction_date: Some(d(2026, 4, 10)),
            card_last4: None,
        };
        // date_window (0.05) + merchant_partial (0.10) = 0.15 -> dropped
        assert!(score_transaction_match(&r_floor, &txn(1, d(2026, 4, 15), -1_000, Some("ALPHA BETA"))).is_none());
        // near_date (0.15) alone = 0.15 -> dropped
        assert!(score_transaction_match(&r_floor, &txn(2, d(2026, 4, 11), -1_000, Some("OTHER"))).is_none());
        // same_day (0.20) alone = 0.20 -> kept
        let kept_20 = score_transaction_match(&r_floor, &txn(3, d(2026, 4, 10), -1_000, Some("OTHER"))).unwrap();
        assert_eq!(kept_20.confidence_hundredths, 20);
        assert_eq!(kept_20.confidence(), 0.2);

        // Status & sign filtering: only Pending & Categorized with amount < 0 qualify.
        let r_exact = ReceiptMatchInput {
            merchant_name: Some("NORTHWIND HARDWARE"),
            total: Some(Cents(5_000)),
            transaction_date: Some(d(2026, 4, 10)),
            card_last4: Some("4821"),
        };
        for bad_status in [
            TransactionStatus::Matched,
            TransactionStatus::Ignored,
            TransactionStatus::Resolved,
        ] {
            let mut c = txn(10, d(2026, 4, 10), -5_000, Some("NORTHWIND HARDWARE 4821"));
            c.status = bad_status;
            assert!(score_transaction_match(&r_exact, &c).is_none());
        }
        assert!(
            score_transaction_match(
                &r_exact,
                &txn(11, d(2026, 4, 10), 5_000, Some("NORTHWIND HARDWARE 4821"))
            )
            .is_none(),
            "positive inflows must be excluded"
        );
        assert!(
            score_transaction_match(&r_exact, &txn(12, d(2026, 4, 10), 0, Some("NORTHWIND HARDWARE 4821"))).is_none(),
            "zero-amount rows must be excluded"
        );
        let mut categorized = txn(13, d(2026, 4, 10), -5_000, Some("NORTHWIND HARDWARE 4821"));
        categorized.status = TransactionStatus::Categorized;
        let capped = score_transaction_match(&r_exact, &categorized).unwrap();
        // Raw score: 50 + 20 + 25 + 20 = 115 -> capped at 99 (0.99).
        assert_eq!(capped.confidence_hundredths, 99);
        assert_eq!(capped.confidence(), 0.99);

        // Ordering & tie-breaking: capped confidence DESC, posted_on ASC, id ASC; truncated to top 5.
        // Candidate A (id 20, Apr 10): 50 + 20 + 25 + 20 = 115 -> 99
        // Candidate B (id 10, Apr 09): 50 + 15 + 25 + 20 = 110 -> 99 (tied at 99, earlier date beats A!)
        // Candidate C (id 30, Apr 10): 50 + 20 + 25 = 95 -> 95
        // Candidate D (id 5,  Apr 10): 50 + 20 + 25 = 95 -> 95 (same confidence & date, lower id beats C!)
        // Candidate E (id 40, Apr 11): 50 + 15 = 65
        // Candidate F (id 50, Apr 12): 50 + 15 = 65 (6th place -> dropped by top-5 cap)
        let pool = vec![
            txn(50, d(2026, 4, 12), -5_000, Some("OTHER")),
            txn(20, d(2026, 4, 10), -5_000, Some("NORTHWIND HARDWARE 4821")),
            txn(30, d(2026, 4, 10), -5_000, Some("NORTHWIND HARDWARE")),
            txn(10, d(2026, 4, 9), -5_000, Some("NORTHWIND HARDWARE 4821")),
            txn(40, d(2026, 4, 11), -5_000, Some("OTHER")),
            txn(5, d(2026, 4, 10), -5_000, Some("NORTHWIND HARDWARE")),
        ];
        let ranked = rank_transaction_matches(&r_exact, &pool);
        assert_eq!(ranked.len(), 5);
        assert_eq!(
            ranked.iter().map(|c| c.transaction_id).collect::<Vec<_>>(),
            vec![uuid_n(10), uuid_n(20), uuid_n(5), uuid_n(30), uuid_n(40)]
        );
        assert_eq!(
            ranked.iter().map(|c| c.confidence_hundredths).collect::<Vec<_>>(),
            vec![99, 99, 95, 95, 65]
        );
    }

    // ── Possible-duplicate detector: Rails spec ports + boundary table tests ─

    fn dup_cand(
        id: u128,
        merchant: Option<&str>,
        date: Option<NaiveDate>,
        total: Option<i64>,
        card_last4: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> DuplicateCandidate {
        DuplicateCandidate {
            id: uuid_n(id),
            document_type: ReceiptDocumentType::Receipt,
            total: total.map(Cents),
            transaction_date: date,
            merchant_name: merchant.map(ToOwned::to_owned),
            card_last4: card_last4.map(ToOwned::to_owned),
            created_at,
        }
    }

    /// Ports `spec/services/books/receipt_duplicate_detector_spec.rb` test 1
    /// (with invented merchant & amount): flags likely transformed duplicates
    /// using amount, normalized merchant, and date.
    #[test]
    fn duplicate_flags_transformed_duplicate_using_amount_merchant_and_date() {
        let orig = dup_cand(
            1,
            Some("TIMBERLINE HARDWARE #409"),
            Some(d(2026, 4, 14)),
            Some(38_450),
            None,
            ts(2026, 4, 14, 12),
        );
        let subject = DuplicateReceiptInput {
            id: uuid_n(2),
            total: Some(Cents(38_450)),
            transaction_date: Some(d(2026, 4, 14)),
            merchant_name: Some("Timberline Hardware"),
            card_last4: None,
        };

        let matched = detect_possible_duplicate(&subject, &[orig]).expect("expected duplicate match");
        assert_eq!(matched.receipt_document_id, uuid_n(1));
        assert_eq!(matched.score, 10);
        assert_eq!(matched.confidence_hundredths, 98);
        assert_eq!(matched.confidence(), 0.98);
        assert_eq!(
            matched.reasons,
            vec![
                DuplicateReason::ExactAmount,
                DuplicateReason::SameDate,
                DuplicateReason::MerchantMatch,
            ]
        );
        assert_eq!(
            matched.message(),
            format!(
                "Possible duplicate of receipt #{} (exact amount + same date + merchant match)",
                uuid_n(1)
            )
        );
    }

    /// Ports `spec/services/books/receipt_duplicate_detector_spec.rb` test 2
    /// (with invented merchants & amount): does not flag unrelated issuer
    /// payments even when exact amount (4) + same date (3) = 7 >= 6.
    #[test]
    fn duplicate_does_not_flag_unrelated_issuer_payments() {
        let orig = dup_cand(
            1,
            Some("TIMBERLINE HARDWARE"),
            Some(d(2026, 4, 14)),
            Some(38_450),
            None,
            ts(2026, 4, 14, 12),
        );
        let subject = DuplicateReceiptInput {
            id: uuid_n(2),
            total: Some(Cents(38_450)),
            transaction_date: Some(d(2026, 4, 14)),
            merchant_name: Some("METRO CARD SERVICES"),
            card_last4: None,
        };

        assert!(detect_possible_duplicate(&subject, &[orig]).is_none());
    }

    #[test]
    fn duplicate_eligibility_and_scoring_boundaries() {
        // Eligibility: requires total AND at least one of (date, merchant, card).
        assert!(!is_duplicate_eligible(&DuplicateReceiptInput {
            id: uuid_n(1),
            total: None,
            transaction_date: Some(d(2026, 3, 10)),
            merchant_name: Some("Northwind"),
            card_last4: Some("4821"),
        }));
        assert!(!is_duplicate_eligible(&DuplicateReceiptInput {
            id: uuid_n(1),
            total: Some(Cents(5_000)),
            transaction_date: None,
            merchant_name: Some("   "),
            card_last4: Some("  "),
        }));
        assert!(is_duplicate_eligible(&DuplicateReceiptInput {
            id: uuid_n(1),
            total: Some(Cents(5_000)),
            transaction_date: None,
            merchant_name: None,
            card_last4: Some("4821"),
        }));

        // Self and `unknown` document_type candidates are always ignored.
        let same_id = dup_cand(
            99,
            Some("NORTHWIND"),
            Some(d(2026, 3, 10)),
            Some(5_000),
            Some("4821"),
            ts(2026, 3, 10, 12),
        );
        let mut unknown_doc = dup_cand(
            100,
            Some("NORTHWIND"),
            Some(d(2026, 3, 10)),
            Some(5_000),
            Some("4821"),
            ts(2026, 3, 10, 12),
        );
        unknown_doc.document_type = ReceiptDocumentType::Unknown;
        let subject_99 = DuplicateReceiptInput {
            id: uuid_n(99),
            total: Some(Cents(5_000)),
            transaction_date: Some(d(2026, 3, 10)),
            merchant_name: Some("NORTHWIND"),
            card_last4: Some("4821"),
        };
        assert!(detect_possible_duplicate(&subject_99, &[same_id, unknown_doc]).is_none());

        // Table covering every scoring threshold and gate boundary:
        struct Case {
            label: &'static str,
            cand_total: i64,
            cand_date: Option<NaiveDate>,
            cand_merchant: Option<&'static str>,
            cand_card: Option<&'static str>,
            expected: Option<(u32, u32)>, // (score, confidence_hundredths)
        }

        let subject = DuplicateReceiptInput {
            id: uuid_n(200),
            total: Some(Cents(10_000)),
            transaction_date: Some(d(2026, 5, 10)),
            merchant_name: Some("NORTHWIND COFFEE"),
            card_last4: Some("4821"),
        };

        let cases = [
            Case {
                label: "6 cents off -> no amount reason -> rejected despite same date + merchant + card (8)",
                cand_total: 10_006,
                cand_date: Some(d(2026, 5, 10)),
                cand_merchant: Some("NORTHWIND COFFEE"),
                cand_card: Some("4821"),
                expected: None,
            },
            Case {
                label: "5 cents off (2) + merchant match (3) + 4 days off (0) = 5 < 6 -> rejected",
                cand_total: 10_005,
                cand_date: Some(d(2026, 5, 14)),
                cand_merchant: Some("NORTHWIND COFFEE"),
                cand_card: None,
                expected: None,
            },
            Case {
                label: "5 cents off (2) + merchant match (3) + 3 days off (1) = 6 -> match 0.60",
                cand_total: 10_005,
                cand_date: Some(d(2026, 5, 13)),
                cand_merchant: Some("NORTHWIND COFFEE"),
                cand_card: None,
                expected: Some((6, 60)),
            },
            Case {
                label: "exact amount (4) + card last4 (2) + unrelated merchant + far date = 6 -> match 0.60",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 25)),
                cand_merchant: Some("OTHER STORE"),
                cand_card: Some("4821"),
                expected: Some((6, 60)),
            },
            Case {
                label: "exact amount (4) + partial merchant (1) + far date = 5 < 6 -> rejected",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 25)),
                cand_merchant: Some("NORTHWIND COFFEE ROASTERS"),
                cand_card: None,
                expected: None,
            },
            Case {
                label: "exact amount (4) + partial merchant (1) + near date -3d (1) = 6 -> match 0.60",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 7)),
                cand_merchant: Some("NORTHWIND COFFEE ROASTERS"),
                cand_card: None,
                expected: Some((6, 60)),
            },
            Case {
                label: "exact amount (4) + merchant match (3) = 7 -> match 0.70",
                cand_total: 10_000,
                cand_date: None,
                cand_merchant: Some("Northwind Coffee LLC"),
                cand_card: None,
                expected: Some((7, 70)),
            },
            Case {
                label: "exact amount (4) + near date (1) + merchant (3) = 8 -> match 0.80",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 12)),
                cand_merchant: Some("NORTHWIND COFFEE"),
                cand_card: None,
                expected: Some((8, 80)),
            },
            Case {
                label: "exact amount (4) + same date (3) + card (2) = 9 -> match 0.90",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 10)),
                cand_merchant: Some("DIFFERENT"),
                cand_card: Some("4821"),
                expected: Some((9, 90)),
            },
            Case {
                label: "all signals: 4 + 3 + 3 + 2 = 12 -> capped at 0.98",
                cand_total: 10_000,
                cand_date: Some(d(2026, 5, 10)),
                cand_merchant: Some("NORTHWIND COFFEE"),
                cand_card: Some("4821"),
                expected: Some((12, 98)),
            },
        ];

        for c in cases {
            let cand = dup_cand(
                1,
                c.cand_merchant,
                c.cand_date,
                Some(c.cand_total),
                c.cand_card,
                ts(2026, 5, 10, 12),
            );
            let res = score_duplicate_candidate(&subject, &cand);
            assert_eq!(
                res.map(|m| (m.score, m.confidence_hundredths)),
                c.expected,
                "case failed: {}",
                c.label
            );
        }
    }

    #[test]
    fn duplicate_tie_breaks_by_highest_confidence_then_newest_created_at() {
        let subject = DuplicateReceiptInput {
            id: uuid_n(99),
            total: Some(Cents(5_000)),
            transaction_date: Some(d(2026, 5, 10)),
            merchant_name: Some("CASCADE PRINT"),
            card_last4: Some("4821"),
        };

        // Older has higher confidence (score 10 -> 0.98) vs newer (score 7 -> 0.70): higher confidence wins.
        let older_strong = dup_cand(
            1,
            Some("CASCADE PRINT"),
            Some(d(2026, 5, 10)),
            Some(5_000),
            None,
            ts(2026, 5, 10, 9),
        );
        let newer_weak = dup_cand(
            2,
            Some("CASCADE PRINT"),
            Some(d(2026, 5, 20)),
            Some(5_000),
            None,
            ts(2026, 5, 11, 9),
        );
        let win = detect_possible_duplicate(&subject, &[newer_weak, older_strong.clone()]).unwrap();
        assert_eq!(win.receipt_document_id, uuid_n(1));

        // Equal capped confidence (both 0.98): newer `created_at` wins regardless of slice order.
        let newer_strong = dup_cand(
            3,
            Some("CASCADE PRINT"),
            Some(d(2026, 5, 10)),
            Some(5_000),
            Some("4821"),
            ts(2026, 5, 11, 15),
        );
        let win2 = detect_possible_duplicate(&subject, &[older_strong, newer_strong]).unwrap();
        assert_eq!(win2.receipt_document_id, uuid_n(3));
    }

    #[test]
    fn apply_possible_duplicate_preserves_other_extraction_result_keys_and_clears_when_none() {
        let base = json!({
            "merchant_name": { "value": "Northwind", "source": "lopdf" },
            "_meta": { "confidence_score": 11 }
        });
        let dup = DuplicateMatch {
            receipt_document_id: uuid_n(42),
            score: 10,
            confidence_hundredths: 98,
            reasons: vec![
                DuplicateReason::ExactAmount,
                DuplicateReason::SameDate,
                DuplicateReason::MerchantMatch,
            ],
        };

        let with_dup = apply_possible_duplicate_to_extraction_result(&base, Some(&dup));
        assert_eq!(with_dup["merchant_name"], base["merchant_name"]);
        assert_eq!(with_dup["_meta"], base["_meta"]);
        assert_eq!(
            with_dup["possible_duplicate"]["receipt_document_id"],
            uuid_n(42).to_string()
        );
        assert_eq!(with_dup["possible_duplicate"]["confidence"], 0.98);
        assert_eq!(
            with_dup["possible_duplicate"]["reasons"],
            json!(["exact amount", "same date", "merchant match"])
        );
        assert_eq!(
            with_dup["possible_duplicate"]["message"],
            format!(
                "Possible duplicate of receipt #{} (exact amount + same date + merchant match)",
                uuid_n(42)
            )
        );

        // Verify interoperability with `receipt::possible_duplicate_summary`.
        let (summary_id, summary_msg) = crate::receipt::possible_duplicate_summary(&with_dup);
        assert_eq!(summary_id, Some(json!(uuid_n(42).to_string())));
        assert_eq!(summary_msg, Some(dup.message()));

        // Clearing removes only `possible_duplicate` and keeps all other keys intact.
        let cleared = apply_possible_duplicate_to_extraction_result(&with_dup, None);
        assert_eq!(cleared, base);
        assert!(cleared.get("possible_duplicate").is_none());
    }

    proptest! {
        #[test]
        fn match_amount_bounds_never_drop_any_matching_negative_transaction(
            receipt_total in -1_000_000i64..=1_000_000i64,
            txn_amount in -1_500_000i64..=-1i64,
        ) {
            let receipt = ReceiptMatchInput {
                merchant_name: Some("NORTHWIND"),
                total: Some(Cents(receipt_total)),
                transaction_date: Some(d(2026, 4, 10)),
                card_last4: Some("4821"),
            };
            let cand = txn(1, d(2026, 4, 10), txn_amount, Some("NORTHWIND 4821"));
            let (min_amt, max_amt) = match_amount_bounds(Cents(receipt_total));
            let in_sql_bounds = txn_amount >= min_amt && txn_amount <= max_amt;
            let scored = score_transaction_match(&receipt, &cand);
            if scored.is_some() {
                prop_assert!(in_sql_bounds, "SQL bounds [{min_amt}, {max_amt}] missed matching txn {txn_amount} for total {receipt_total}");
            }
        }

        #[test]
        fn ranked_matches_respect_cap_floor_and_sort_invariant(
            amounts in prop::collection::vec(-50_000i64..=-1i64, 0..20),
            day_offsets in prop::collection::vec(-10i64..=10i64, 0..20),
        ) {
            let base_date = d(2026, 4, 10);
            let receipt = ReceiptMatchInput {
                merchant_name: Some("NORTHWIND SUPPLY"),
                total: Some(Cents(10_000)),
                transaction_date: Some(base_date),
                card_last4: Some("4821"),
            };
            let len = amounts.len().min(day_offsets.len());
            let candidates: Vec<TransactionMatchCandidate> = (0..len)
                .map(|i| {
                    txn(
                        (i + 1) as u128,
                        base_date + Duration::days(day_offsets[i]),
                        amounts[i],
                        Some("NORTHWIND SUPPLY 4821"),
                    )
                })
                .collect();

            let ranked = rank_transaction_matches(&receipt, &candidates);
            prop_assert!(ranked.len() <= MATCH_MAX_CANDIDATES);
            for item in &ranked {
                prop_assert!(item.confidence_hundredths >= MATCH_MIN_SCORE_HUNDREDTHS);
                prop_assert!(item.confidence_hundredths <= MATCH_MAX_CONFIDENCE_HUNDREDTHS);
            }
            for pair in ranked.windows(2) {
                let k0 = (Reverse(pair[0].confidence_hundredths), pair[0].posted_on, pair[0].transaction_id);
                let k1 = (Reverse(pair[1].confidence_hundredths), pair[1].posted_on, pair[1].transaction_id);
                prop_assert!(k0 <= k1);
            }
        }
    }
}
