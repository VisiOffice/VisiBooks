//! 30-day receipt backup coverage and missing-receipt exception rules (issue #107).
//!
//! Pure domain rules: no I/O, no clock, and no database.
//!
//! Measures what share of recent likely-expense bank/card transactions carry at
//! least one attachment, and emits `missing_receipt_backup` exceptions for
//! high-risk uncovered transactions.
//!
//! Key invariants:
//! - Window is `window_days` calendar days inclusive of `as_of`
//!   (`[as_of - (window_days - 1), as_of]`; default 30 days).
//! - Candidates are non-ignored negative-amount imported transactions whose
//!   combined `description + memo` (whitespace-squished) is non-empty and does
//!   not match any case-insensitive exclusion pattern.
//! - Coverage percentage uses exact integer arithmetic rounded half-up to 1
//!   decimal place, and is `100.0` when there are no candidates.
//! - High-risk missing threshold is `>= 7,500` cents ($75.00).
//! - Missing-receipt exceptions are `warning` when `amount >= 25,000` cents
//!   ($250.00) or `age_days >= 14`, else `info`, and **never** `critical` (a
//!   documentation gap must not outrank broken ledger truth).

use std::cmp::Reverse;

use chrono::{Duration, NaiveDate};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::exceptions::ExceptionSeverity;

/// Default lookback window (in calendar days, inclusive of `as_of`).
pub const DEFAULT_WINDOW_DAYS: i64 = 30;

/// Minimum spend amount (in cents) for an uncovered transaction to be flagged
/// as high-risk missing receipt backup ($75.00).
pub const HIGH_RISK_AMOUNT_CENTS: Cents = Cents(7_500);

/// Spend amount (in cents) at or above which a missing-receipt exception
/// escalates from `info` to `warning` ($250.00).
pub const WARNING_AMOUNT_CENTS: Cents = Cents(25_000);

/// Transaction age (in calendar days) at or above which a missing-receipt
/// exception escalates from `info` to `warning` (matches Rails `CRITICAL_AGE_DAYS`).
pub const WARNING_AGE_DAYS: i64 = 14;

/// Maximum number of per-company exclusion regex patterns allowed in settings.
pub const MAX_EXCLUSION_PATTERNS: usize = 100;

/// Maximum length in bytes of a single exclusion regex pattern.
pub const MAX_EXCLUSION_PATTERN_LEN: usize = 256;

/// Compiled regex NFA size limit (64 KiB) to guard against pathological
/// repetition expressions in user-supplied patterns.
pub const REGEX_SIZE_LIMIT_BYTES: usize = 1 << 16;

/// Generic default case-insensitive regex exclusion patterns.
///
/// Covers check numbers, payments/autopay, transfers, ACH trace/company-entry
/// fields, "thank you" payment acknowledgments, generic card-network/card
/// payment phrases, and generic loan/financing wording — with no issuer,
/// lender, loan-program, or software brand names hard-coded. Companies can
/// override this list via `settings.update` (`receipt_coverage_exclusion_patterns`).
pub const DEFAULT_EXCLUSION_PATTERNS: &[&str] = &[
    r"^check(?:\s*#|\b)",
    r"\bpayment\b",
    r"\bonline payment\b",
    r"\bautopay\b",
    r"\bpayment to\b",
    r"\bpayment from\b",
    r"\btransfer\b",
    r"\borig co name:",
    r"\bco entry descr:",
    r"\btrace#:",
    r"\bach\b",
    r"\bsec:(?:ccd|ppd|web)\b",
    r"\bthank you\b",
    r"\bcredit card\b",
    r"\bcard ending\b",
    r"\bcard payment\b",
    r"\bcardmember\b",
    r"\bcard network\b",
    r"\bloan\b",
    r"\bfinancing\b",
    r"\bline of credit\b",
    r"\bmortgage\b",
];

/// Validation error for per-company `receipt_coverage_exclusion_patterns`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExclusionPatternError {
    #[error("receipt_coverage_exclusion_patterns may contain at most {max} patterns (got {actual})")]
    TooManyPatterns { max: usize, actual: usize },
    #[error("receipt_coverage_exclusion_patterns[{index}] cannot be empty")]
    EmptyPattern { index: usize },
    #[error("receipt_coverage_exclusion_patterns[{index}] exceeds maximum length of {max} bytes (got {actual})")]
    PatternTooLong { index: usize, max: usize, actual: usize },
    #[error("receipt_coverage_exclusion_patterns[{index}] ({pattern:?}) is not a valid regex: {reason}")]
    InvalidRegex {
        index: usize,
        pattern: String,
        reason: String,
    },
}

fn compile_single_pattern(index: usize, raw: &str) -> Result<(String, Regex), ExclusionPatternError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ExclusionPatternError::EmptyPattern { index });
    }
    if trimmed.len() > MAX_EXCLUSION_PATTERN_LEN {
        return Err(ExclusionPatternError::PatternTooLong {
            index,
            max: MAX_EXCLUSION_PATTERN_LEN,
            actual: trimmed.len(),
        });
    }
    let compiled = RegexBuilder::new(trimmed)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|err| ExclusionPatternError::InvalidRegex {
            index,
            pattern: trimmed.to_owned(),
            reason: err.to_string(),
        })?;
    Ok((trimmed.to_owned(), compiled))
}

/// Validates and normalizes a company's custom exclusion patterns before saving.
///
/// Each pattern is trimmed, checked for non-emptiness and length, and compiled
/// case-insensitively with a bounded NFA size limit.
pub fn validate_exclusion_patterns(patterns: &[String]) -> Result<Vec<String>, ExclusionPatternError> {
    if patterns.len() > MAX_EXCLUSION_PATTERNS {
        return Err(ExclusionPatternError::TooManyPatterns {
            max: MAX_EXCLUSION_PATTERNS,
            actual: patterns.len(),
        });
    }
    let mut normalized = Vec::with_capacity(patterns.len());
    for (index, raw) in patterns.iter().enumerate() {
        let (trimmed, _) = compile_single_pattern(index, raw)?;
        normalized.push(trimmed);
    }
    Ok(normalized)
}

/// Compiled case-insensitive exclusion matcher for receipt coverage.
#[derive(Debug, Clone)]
pub struct ExclusionMatcher {
    patterns: Vec<Regex>,
}

impl ExclusionMatcher {
    /// Compiles [`DEFAULT_EXCLUSION_PATTERNS`] case-insensitively.
    pub fn default_matcher() -> Self {
        let patterns = DEFAULT_EXCLUSION_PATTERNS
            .iter()
            .enumerate()
            .map(|(idx, raw)| {
                compile_single_pattern(idx, raw)
                    .expect("built-in DEFAULT_EXCLUSION_PATTERNS must compile")
                    .1
            })
            .collect();
        Self { patterns }
    }

    /// Compiles a custom list of case-insensitive regex patterns.
    pub fn compile(patterns: &[String]) -> Result<Self, ExclusionPatternError> {
        if patterns.len() > MAX_EXCLUSION_PATTERNS {
            return Err(ExclusionPatternError::TooManyPatterns {
                max: MAX_EXCLUSION_PATTERNS,
                actual: patterns.len(),
            });
        }
        let mut compiled = Vec::with_capacity(patterns.len());
        for (index, raw) in patterns.iter().enumerate() {
            compiled.push(compile_single_pattern(index, raw)?.1);
        }
        Ok(Self { patterns: compiled })
    }

    /// Builds a matcher from the optional company settings override.
    ///
    /// - `None` uses [`DEFAULT_EXCLUSION_PATTERNS`].
    /// - `Some(&[])` disables all exclusions.
    /// - `Some(custom)` compiles and uses the company's custom patterns.
    pub fn from_company_setting(override_patterns: Option<&[String]>) -> Result<Self, ExclusionPatternError> {
        match override_patterns {
            None => Ok(Self::default_matcher()),
            Some(custom) => Self::compile(custom),
        }
    }

    /// Returns true if `text` matches any configured exclusion pattern.
    pub fn is_excluded(&self, text: &str) -> bool {
        self.patterns.iter().any(|re| re.is_match(text))
    }
}

/// Inclusive start date for a `window_days`-day lookback ending on `as_of`.
///
/// For `window_days = 30`, returns `as_of - 29 days` so `[start, as_of]` spans
/// exactly 30 calendar days inclusive of `as_of`.
pub fn window_start_date(as_of: NaiveDate, window_days: i64) -> NaiveDate {
    let days = window_days.max(1);
    as_of - Duration::days(days - 1)
}

/// Joins optional `description` and `memo` and collapses runs of whitespace
/// (matching Ruby `[description, memo].compact.join(" ").squish`).
pub fn normalized_transaction_text(description: Option<&str>, memo: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(d) = description {
        parts.extend(d.split_whitespace());
    }
    if let Some(m) = memo {
        parts.extend(m.split_whitespace());
    }
    parts.join(" ")
}

/// Computes `(covered / total) * 100` rounded half-up to 1 decimal place using
/// exact integer arithmetic. Returns `100.0` when `total == 0` (matching Rails
/// `Books::ReceiptCoverage`).
pub fn coverage_pct(covered: usize, total: usize) -> f64 {
    if total == 0 {
        return 100.0;
    }
    let clamped = covered.min(total);
    let num = (clamped as u128) * 1000 + ((total as u128) / 2);
    let tenths = num / (total as u128);
    (tenths as f64) / 10.0
}

/// Raw imported transaction input evaluated by [`evaluate_receipt_coverage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptCoverageCandidate {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub memo: Option<String>,
    pub amount_cents: Cents,
    pub status: TransactionStatus,
    pub attachment_count: i64,
}

/// 30-day receipt backup coverage metrics shown in receipt inbox stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiptCoverageSummary {
    pub window_days: i64,
    pub candidate_transaction_count: usize,
    pub covered_transaction_count: usize,
    pub missing_transaction_count: usize,
    pub covered_spend_cents: Cents,
    pub missing_spend_cents: Cents,
    pub high_risk_missing_count: usize,
    pub coverage_pct: f64,
}

/// One high-risk missing-receipt item fed into [`crate::exceptions::build_exceptions_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingReceiptException {
    pub transaction_id: Uuid,
    /// Always [`ExceptionSeverity::Warning`] or [`ExceptionSeverity::Info`];
    /// never [`ExceptionSeverity::Critical`].
    pub severity: ExceptionSeverity,
    pub title: String,
    /// Positive spend amount in cents (`abs(amount_cents)`).
    pub amount_cents: Cents,
    pub posted_on: NaiveDate,
    pub age_days: i64,
}

/// Combined summary and exception items produced from one pass over candidates.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptCoverageReport {
    pub summary: ReceiptCoverageSummary,
    pub exception_items: Vec<MissingReceiptException>,
}

/// Evaluates receipt backup coverage and missing-receipt exception items for
/// `candidates` within the `window_days`-day window ending on `as_of`
/// (inclusive).
pub fn evaluate_receipt_coverage(
    candidates: &[ReceiptCoverageCandidate],
    as_of: NaiveDate,
    window_days: i64,
    matcher: &ExclusionMatcher,
) -> ReceiptCoverageReport {
    let effective_window_days = window_days.max(1);
    let start_date = window_start_date(as_of, effective_window_days);

    let mut eligible: Vec<&ReceiptCoverageCandidate> = candidates
        .iter()
        .filter(|txn| {
            if txn.status == TransactionStatus::Ignored {
                return false;
            }
            if txn.amount_cents >= Cents::ZERO {
                return false;
            }
            if txn.posted_on < start_date || txn.posted_on > as_of {
                return false;
            }
            let text = normalized_transaction_text(txn.description.as_deref(), txn.memo.as_deref());
            if text.is_empty() {
                return false;
            }
            !matcher.is_excluded(&text)
        })
        .collect();

    eligible.sort_by_key(|txn| (Reverse(txn.posted_on), Reverse(txn.id)));

    let candidate_transaction_count = eligible.len();
    let mut covered_transaction_count = 0usize;
    let mut missing_transaction_count = 0usize;
    let mut covered_spend = 0i64;
    let mut missing_spend = 0i64;
    let mut exception_items = Vec::new();

    for txn in eligible {
        let amount_abs = Cents(txn.amount_cents.0.saturating_abs());
        if txn.attachment_count > 0 {
            covered_transaction_count += 1;
            covered_spend = covered_spend.saturating_add(amount_abs.0);
        } else {
            missing_transaction_count += 1;
            missing_spend = missing_spend.saturating_add(amount_abs.0);

            if amount_abs >= HIGH_RISK_AMOUNT_CENTS {
                let age_days = (as_of - txn.posted_on).num_days().max(0);
                // Never critical: a documentation gap does not make the ledger wrong.
                let severity = if amount_abs >= WARNING_AMOUNT_CENTS || age_days >= WARNING_AGE_DAYS {
                    ExceptionSeverity::Warning
                } else {
                    ExceptionSeverity::Info
                };
                let label = txn
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("transaction {}", txn.id));
                exception_items.push(MissingReceiptException {
                    transaction_id: txn.id,
                    severity,
                    title: format!("Receipt missing for {label}"),
                    amount_cents: amount_abs,
                    posted_on: txn.posted_on,
                    age_days,
                });
            }
        }
    }

    let summary = ReceiptCoverageSummary {
        window_days: effective_window_days,
        candidate_transaction_count,
        covered_transaction_count,
        missing_transaction_count,
        covered_spend_cents: Cents(covered_spend),
        missing_spend_cents: Cents(missing_spend),
        high_risk_missing_count: exception_items.len(),
        coverage_pct: coverage_pct(covered_transaction_count, candidate_transaction_count),
    };

    ReceiptCoverageReport {
        summary,
        exception_items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn txn(
        posted_on: NaiveDate,
        description: Option<&str>,
        memo: Option<&str>,
        amount_cents: i64,
        status: TransactionStatus,
        attachment_count: i64,
    ) -> ReceiptCoverageCandidate {
        ReceiptCoverageCandidate {
            id: Uuid::new_v4(),
            posted_on,
            description: description.map(str::to_owned),
            memo: memo.map(str::to_owned),
            amount_cents: Cents(amount_cents),
            status,
            attachment_count,
        }
    }

    #[test]
    fn default_exclusion_patterns_all_compile_and_contain_no_rails_brand_names() {
        let matcher = ExclusionMatcher::default_matcher();
        assert_eq!(matcher.patterns.len(), DEFAULT_EXCLUSION_PATTERNS.len());

        // Verify none of the retired Rails issuer/program/software brand names are hard-coded.
        let joined = DEFAULT_EXCLUSION_PATTERNS.join(" ").to_ascii_lowercase();
        for forbidden in [
            "elan",
            "bank of america",
            "chase",
            "robinhood",
            "sba",
            "eidl",
            "intuit",
            "qbooks",
            "visa",
            "mastercard",
            "american express",
            "amex",
            "discover",
        ] {
            assert!(
                !joined.contains(forbidden),
                "default patterns must not contain brand/program name {forbidden:?}"
            );
        }
    }

    #[test]
    fn summarizes_recent_likely_receipt_backed_spend_coverage() {
        // Ported from Rails receipt_coverage_spec.rb with invented merchants and amounts.
        let today = d(2026, 7, 15);
        let matcher = ExclusionMatcher::default_matcher();
        let rows = vec![
            txn(
                today - Duration::days(1),
                Some("NORTHWIND HARDWARE 4410"),
                None,
                -11_250,
                TransactionStatus::Pending,
                1,
            ),
            txn(
                today - Duration::days(3),
                Some("HARBOR LUMBER #208"),
                None,
                -38_400,
                TransactionStatus::Categorized,
                0,
            ),
            txn(
                today - Duration::days(2),
                Some("Online Payment 90012345 To PACIFIC CARD SERVICES 07/13"),
                None,
                -42_000,
                TransactionStatus::Pending,
                0,
            ),
        ];

        let report = evaluate_receipt_coverage(&rows, today, DEFAULT_WINDOW_DAYS, &matcher);
        assert_eq!(report.summary.window_days, 30);
        assert_eq!(report.summary.candidate_transaction_count, 2);
        assert_eq!(report.summary.covered_transaction_count, 1);
        assert_eq!(report.summary.missing_transaction_count, 1);
        assert_eq!(report.summary.covered_spend_cents, Cents(11_250));
        assert_eq!(report.summary.missing_spend_cents, Cents(38_400));
        assert_eq!(report.summary.high_risk_missing_count, 1);
        assert_eq!(report.summary.coverage_pct, 50.0);
    }

    #[test]
    fn excludes_checks_ach_transfers_autopay_cards_and_loans() {
        // Ported from Rails receipt_coverage_spec.rb with invented descriptions and amounts.
        let today = d(2026, 7, 15);
        let matcher = ExclusionMatcher::default_matcher();
        let rows = vec![
            txn(
                today - Duration::days(1),
                Some("CHECK # 2048"),
                None,
                -19_500,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some(
                    "ORIG CO NAME:REGIONAL CREDIT LOAN ORIG ID:9100000123 CO ENTRY DESCR:PAYMENT SEC:CCD TRACE#:001122334455",
                ),
                None,
                -22_000,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some("AUTOPAY MONTHLY CARD ENDING 8821"),
                None,
                -15_000,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some("INTERNAL TRANSFER TO SAVINGS"),
                None,
                -50_000,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some("THANK YOU - MOBILE"),
                None,
                -30_000,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some("EQUIPMENT FINANCING INSTALLMENT"),
                None,
                -45_000,
                TransactionStatus::Pending,
                0,
            ),
            txn(
                today - Duration::days(1),
                Some("Metro Pest Services"),
                None,
                -36_000,
                TransactionStatus::Pending,
                0,
            ),
        ];

        let report = evaluate_receipt_coverage(&rows, today, DEFAULT_WINDOW_DAYS, &matcher);
        assert_eq!(report.summary.candidate_transaction_count, 1);
        assert_eq!(report.summary.missing_transaction_count, 1);
        assert_eq!(report.summary.missing_spend_cents, Cents(36_000));
        assert_eq!(report.exception_items.len(), 1);
        assert_eq!(
            report.exception_items[0].title,
            "Receipt missing for Metro Pest Services"
        );
    }

    #[test]
    fn excludes_ignored_positive_zero_blank_and_out_of_window_transactions() {
        let today = d(2026, 7, 30);
        let matcher = ExclusionMatcher::default_matcher();
        // Inclusive 30-day window for 2026-07-30 starts on 2026-07-01 (30 days: Jul 1..=Jul 30).
        assert_eq!(window_start_date(today, 30), d(2026, 7, 1));

        let rows = vec![
            // Exactly on window start -> included
            txn(
                d(2026, 7, 1),
                Some("Cascade Printing"),
                None,
                -8_000,
                TransactionStatus::Pending,
                0,
            ),
            // Exactly on as_of -> included
            txn(
                d(2026, 7, 30),
                Some("Summit Hardware"),
                None,
                -4_000,
                TransactionStatus::Matched,
                1,
            ),
            // One day before window start -> excluded
            txn(
                d(2026, 6, 30),
                Some("Old Vendor"),
                None,
                -50_000,
                TransactionStatus::Pending,
                0,
            ),
            // After as_of -> excluded
            txn(
                d(2026, 7, 31),
                Some("Future Vendor"),
                None,
                -50_000,
                TransactionStatus::Pending,
                0,
            ),
            // Ignored -> excluded
            txn(
                d(2026, 7, 15),
                Some("Ignored Vendor"),
                None,
                -20_000,
                TransactionStatus::Ignored,
                0,
            ),
            // Positive inflow -> excluded
            txn(
                d(2026, 7, 15),
                Some("Customer Deposit"),
                None,
                50_000,
                TransactionStatus::Pending,
                0,
            ),
            // Zero amount -> excluded
            txn(d(2026, 7, 15), Some("Zero Row"), None, 0, TransactionStatus::Pending, 0),
            // Blank description + blank memo -> excluded
            txn(
                d(2026, 7, 15),
                Some("   "),
                Some("\t\n"),
                -20_000,
                TransactionStatus::Pending,
                0,
            ),
            // Exclusion pattern matched via memo -> excluded
            txn(
                d(2026, 7, 15),
                Some("Monthly Draw"),
                Some("ACH transfer"),
                -20_000,
                TransactionStatus::Pending,
                0,
            ),
            // Blank description but non-blank non-excluded memo -> included, falls back to transaction id in title
            txn(
                d(2026, 7, 25),
                None,
                Some("Job site lumber"),
                -9_500,
                TransactionStatus::Resolved,
                0,
            ),
        ];

        let report = evaluate_receipt_coverage(&rows, today, DEFAULT_WINDOW_DAYS, &matcher);
        assert_eq!(report.summary.candidate_transaction_count, 3);
        assert_eq!(report.summary.covered_transaction_count, 1);
        assert_eq!(report.summary.missing_transaction_count, 2);
        assert_eq!(report.summary.covered_spend_cents, Cents(4_000));
        assert_eq!(report.summary.missing_spend_cents, Cents(17_500));
        assert_eq!(report.summary.high_risk_missing_count, 2);
        assert_eq!(report.summary.coverage_pct, 33.3);
        assert!(
            report.exception_items[0]
                .title
                .starts_with("Receipt missing for transaction ")
        );
    }

    #[test]
    fn empty_candidates_return_100_percent_coverage() {
        let today = d(2026, 7, 15);
        let matcher = ExclusionMatcher::default_matcher();
        let report = evaluate_receipt_coverage(&[], today, DEFAULT_WINDOW_DAYS, &matcher);
        assert_eq!(report.summary.candidate_transaction_count, 0);
        assert_eq!(report.summary.covered_transaction_count, 0);
        assert_eq!(report.summary.missing_transaction_count, 0);
        assert_eq!(report.summary.covered_spend_cents, Cents::ZERO);
        assert_eq!(report.summary.missing_spend_cents, Cents::ZERO);
        assert_eq!(report.summary.high_risk_missing_count, 0);
        assert_eq!(report.summary.coverage_pct, 100.0);
        assert!(report.exception_items.is_empty());
    }

    #[test]
    fn exception_severity_thresholds_and_never_critical() {
        let today = d(2026, 7, 20);
        let matcher = ExclusionMatcher::default_matcher();

        // Below high-risk ($74.99) -> not an exception item
        let below_high_risk = txn(
            today - Duration::days(20),
            Some("Small Cafe"),
            None,
            -7_499,
            TransactionStatus::Pending,
            0,
        );
        // Exactly high-risk ($75.00), 13 days old -> info
        let info_edge = txn(
            today - Duration::days(13),
            Some("Midway Supply"),
            None,
            -7_500,
            TransactionStatus::Pending,
            0,
        );
        // Under $250 ($249.99), 10 days old -> info (ports receipt_coverage_spec.rb)
        let info_mid = txn(
            today - Duration::days(10),
            Some("Northwind Depot"),
            None,
            -16_400,
            TransactionStatus::Pending,
            0,
        );
        // Under $250 ($120.00), exactly 14 days old -> warning
        let warn_age = txn(
            today - Duration::days(14),
            Some("Aged Vendor"),
            None,
            -12_000,
            TransactionStatus::Pending,
            0,
        );
        // Exactly $250.00, 1 day old -> warning
        let warn_amount_edge = txn(
            today - Duration::days(1),
            Some("Exact Threshold Co"),
            None,
            -25_000,
            TransactionStatus::Pending,
            0,
        );
        // Very large ($950.00) and 29 days old -> warning, NEVER critical
        let warn_huge = txn(
            today - Duration::days(29),
            Some("Major Contractor"),
            None,
            -95_000,
            TransactionStatus::Categorized,
            0,
        );

        let rows = vec![
            below_high_risk,
            info_edge.clone(),
            info_mid.clone(),
            warn_age.clone(),
            warn_amount_edge.clone(),
            warn_huge.clone(),
        ];

        let report = evaluate_receipt_coverage(&rows, today, DEFAULT_WINDOW_DAYS, &matcher);
        assert_eq!(report.summary.candidate_transaction_count, 6);
        assert_eq!(report.summary.high_risk_missing_count, 5);

        let by_id: std::collections::HashMap<Uuid, &MissingReceiptException> =
            report.exception_items.iter().map(|i| (i.transaction_id, i)).collect();

        assert_eq!(by_id[&info_edge.id].severity, ExceptionSeverity::Info);
        assert_eq!(by_id[&info_edge.id].age_days, 13);
        assert_eq!(by_id[&info_mid.id].severity, ExceptionSeverity::Info);
        assert_eq!(by_id[&info_mid.id].age_days, 10);
        assert_eq!(by_id[&warn_age.id].severity, ExceptionSeverity::Warning);
        assert_eq!(by_id[&warn_age.id].age_days, 14);
        assert_eq!(by_id[&warn_amount_edge.id].severity, ExceptionSeverity::Warning);
        assert_eq!(by_id[&warn_huge.id].severity, ExceptionSeverity::Warning);
        assert!(
            report
                .exception_items
                .iter()
                .all(|i| i.severity != ExceptionSeverity::Critical)
        );
    }

    #[test]
    fn custom_override_patterns_and_validation() {
        // Custom override replaces defaults completely (case-insensitive)
        let custom = vec![r"\binternal utility\b".to_owned()];
        let matcher = ExclusionMatcher::from_company_setting(Some(&custom)).unwrap();
        assert!(matcher.is_excluded("INTERNAL UTILITY CHARGE"));
        // Default pattern "CHECK # 100" is NOT excluded when overridden
        assert!(!matcher.is_excluded("CHECK # 100"));

        // Empty slice disables exclusions altogether
        let none_excluded = ExclusionMatcher::from_company_setting(Some(&[])).unwrap();
        assert!(!none_excluded.is_excluded("Online Payment To Card"));

        // Validation refuses invalid regexes, empty patterns, overlong patterns, and too many patterns
        assert!(matches!(
            validate_exclusion_patterns(&["".to_owned()]),
            Err(ExclusionPatternError::EmptyPattern { index: 0 })
        ));
        assert!(matches!(
            validate_exclusion_patterns(&["   ".to_owned()]),
            Err(ExclusionPatternError::EmptyPattern { index: 0 })
        ));
        assert!(matches!(
            validate_exclusion_patterns(&["[unclosed".to_owned()]),
            Err(ExclusionPatternError::InvalidRegex { index: 0, .. })
        ));
        let too_long = "a".repeat(MAX_EXCLUSION_PATTERN_LEN + 1);
        assert!(matches!(
            validate_exclusion_patterns(&[too_long]),
            Err(ExclusionPatternError::PatternTooLong { index: 0, .. })
        ));
        let too_many = vec!["foo".to_owned(); MAX_EXCLUSION_PATTERNS + 1];
        assert!(matches!(
            validate_exclusion_patterns(&too_many),
            Err(ExclusionPatternError::TooManyPatterns { .. })
        ));
        // Pathological repetition exceeding compiled NFA size limit is refused
        assert!(matches!(
            validate_exclusion_patterns(&["a{1000}{1000}".to_owned()]),
            Err(ExclusionPatternError::InvalidRegex { index: 0, .. })
        ));
    }

    #[test]
    fn coverage_pct_half_up_rounding_edges() {
        assert_eq!(coverage_pct(0, 0), 100.0);
        assert_eq!(coverage_pct(0, 5), 0.0);
        assert_eq!(coverage_pct(5, 5), 100.0);
        assert_eq!(coverage_pct(1, 2), 50.0);
        assert_eq!(coverage_pct(1, 3), 33.3);
        assert_eq!(coverage_pct(2, 3), 66.7);
        assert_eq!(coverage_pct(1, 2000), 0.1);
        assert_eq!(coverage_pct(3, 2000), 0.2);
        assert_eq!(coverage_pct(1, 40), 2.5);
    }

    proptest! {
        #[test]
        fn coverage_invariants_hold_for_arbitrary_batches(
            rows in prop::collection::vec(
                (0i64..45, -100_000i64..20_000, 0i64..3, any::<bool>()),
                0..40,
            )
        ) {
            let today = d(2026, 7, 15);
            let matcher = ExclusionMatcher::default_matcher();
            let candidates: Vec<ReceiptCoverageCandidate> = rows
                .into_iter()
                .enumerate()
                .map(|(i, (age, amt, att, ignored))| ReceiptCoverageCandidate {
                    id: Uuid::from_u128(i as u128 + 1),
                    posted_on: today - Duration::days(age),
                    description: Some(format!("Vendor {i}")),
                    memo: None,
                    amount_cents: Cents(amt),
                    status: if ignored { TransactionStatus::Ignored } else { TransactionStatus::Pending },
                    attachment_count: att,
                })
                .collect();

            let report = evaluate_receipt_coverage(&candidates, today, DEFAULT_WINDOW_DAYS, &matcher);
            let s = &report.summary;

            prop_assert_eq!(s.covered_transaction_count + s.missing_transaction_count, s.candidate_transaction_count);
            prop_assert!(s.high_risk_missing_count <= s.missing_transaction_count);
            prop_assert_eq!(s.high_risk_missing_count, report.exception_items.len());
            prop_assert!(s.covered_spend_cents >= Cents::ZERO);
            prop_assert!(s.missing_spend_cents >= Cents::ZERO);
            prop_assert!((0.0..=100.0).contains(&s.coverage_pct));
            if s.candidate_transaction_count == 0 {
                prop_assert_eq!(s.coverage_pct, 100.0);
            }
            for item in &report.exception_items {
                prop_assert!(item.severity != ExceptionSeverity::Critical);
                prop_assert!(item.amount_cents >= HIGH_RISK_AMOUNT_CENTS);
                prop_assert!(item.age_days >= 0 && item.age_days < DEFAULT_WINDOW_DAYS);
            }
        }
    }
}
