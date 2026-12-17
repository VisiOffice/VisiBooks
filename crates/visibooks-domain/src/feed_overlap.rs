//! CSV-to-live feed overlap review: pure matching rules, deterministic
//! evidence snapshots and SHA-256 digests, and decision validation.
//!
//! Pure domain rules: no I/O, no clock, and no database.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::connection::Provider;

/// Maximum pending, unposted live-feed rows scanned per page of
/// `feed_overlap.candidates`.
pub const PAGE_SIZE: usize = 50;

/// Maximum candidate CSV rows shown per incoming live-feed row before setting
/// `more_candidates = true`.
pub const CANDIDATE_LIMIT: usize = 20;

/// Maximum calendar-day distance (`±3` days) between an incoming live row and
/// a candidate CSV row.
pub const DATE_WINDOW_DAYS: i64 = 3;

/// Lifetime of a signed overlap preview token returned by
/// `feed_overlap.candidates`.
pub const PREVIEW_TOKEN_TTL_MINUTES: i64 = 30;

/// `imported_transactions.resolution_type` marker written when an incoming
/// live-feed row is excluded as a duplicate of a CSV original.
pub const RESOLUTION_FEED_OVERLAP_DUPLICATE: &str = "feed_overlap_duplicate";

/// `imported_transactions.resolution_type` marker for pre-ledger history rows
/// covered by opening balances (still eligible as overlap candidates even when
/// `status = 'ignored'`).
pub const RESOLUTION_PRE_LEDGER: &str = "pre_ledger";

/// Human review decision recorded in `feed_overlap_decisions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapDecisionKind {
    Keep,
    Exclude,
}

impl OverlapDecisionKind {
    pub const ALL: [OverlapDecisionKind; 2] = [OverlapDecisionKind::Keep, OverlapDecisionKind::Exclude];

    pub const fn as_str(self) -> &'static str {
        match self {
            OverlapDecisionKind::Keep => "keep",
            OverlapDecisionKind::Exclude => "exclude",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "keep" => Some(OverlapDecisionKind::Keep),
            "exclude" => Some(OverlapDecisionKind::Exclude),
            _ => None,
        }
    }
}

impl fmt::Display for OverlapDecisionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OverlapDecisionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("invalid overlap decision '{s}': expected keep or exclude"))
    }
}

/// Persisted hold state in `feed_overlap_holds`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapHoldStatus {
    /// Unresolved overlap: both the incoming row and any pending candidates are
    /// deferred from automation.
    Held,
    /// A `keep` decision matches `evidence_digest`: automation hold is released.
    Kept,
    /// Evidence changed since the last digest check; needs digest re-evaluation
    /// against the saved `keep` decision.
    Dirty,
}

impl OverlapHoldStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            OverlapHoldStatus::Held => "held",
            OverlapHoldStatus::Kept => "kept",
            OverlapHoldStatus::Dirty => "dirty",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "held" => Some(OverlapHoldStatus::Held),
            "kept" => Some(OverlapHoldStatus::Kept),
            "dirty" => Some(OverlapHoldStatus::Dirty),
            _ => None,
        }
    }
}

/// Microsecond-precision RFC3339 UTC timestamp matching Postgres `timestamptz`
/// resolution and Rails `iso8601(6)`.
pub fn format_timestamp_micros(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Immutable evidence view of one bank transaction row hashed into the overlap
/// review snapshot digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlapRowSnapshot {
    pub id: Uuid,
    pub feed_id: Uuid,
    pub date: NaiveDate,
    pub amount_cents: Cents,
    pub currency: String,
    pub description: Option<String>,
    pub status: TransactionStatus,
    pub journal_entry_id: Option<Uuid>,
    pub resolution_type: Option<String>,
    pub updated_at: String,
}

/// Complete evidence snapshot for one incoming live-feed row and its displayed
/// CSV candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlapSnapshot {
    pub company_id: Uuid,
    pub feed_id: Uuid,
    pub account_id: Uuid,
    pub incoming: OverlapRowSnapshot,
    pub candidates: Vec<OverlapRowSnapshot>,
    pub more_candidates: bool,
}

/// Computes the deterministic 64-character lowercase hex SHA-256 digest of an
/// [`OverlapSnapshot`].
pub fn snapshot_digest(snapshot: &OverlapSnapshot) -> String {
    let bytes = serde_json::to_vec(snapshot).expect("serialize OverlapSnapshot");
    hex::encode(Sha256::digest(&bytes))
}

/// Validates that `raw` is a 64-character lowercase hexadecimal SHA-256 digest.
pub fn is_valid_digest_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Domain rule errors for CSV-to-live feed overlap review.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OverlapRuleError {
    #[error("Select a live feed mapped to a ledger account in this company.")]
    InvalidFeedAccount,
    #[error("This incoming row is no longer unposted and pending. Refresh the review.")]
    NotPendingOrPosted,
    #[error("These rows or their mapping changed. Refresh and compare again.")]
    StaleEvidence,
    #[error("There are no overlaps to review.")]
    NoCandidates,
    #[error("Too many candidates to keep all as distinct. Review the account history first.")]
    CandidatesTruncated,
    #[error("Choose one of the displayed CSV rows.")]
    OriginalRequired,
    #[error("original_transaction_id must not be set for a keep decision.")]
    OriginalForbiddenForKeep,
    #[error("Choose one of the displayed CSV rows.")]
    OriginalNotInCandidates,
    #[error("Remove linked records before excluding: {}.", .0.join(", "))]
    ExclusionBlocked(Vec<String>),
}

impl OverlapRuleError {
    pub const fn code(&self) -> &'static str {
        match self {
            OverlapRuleError::InvalidFeedAccount => "invalid_feed_account",
            OverlapRuleError::NotPendingOrPosted => "stale_evidence",
            OverlapRuleError::StaleEvidence => "stale_evidence",
            OverlapRuleError::NoCandidates => "no_overlap_candidates",
            OverlapRuleError::CandidatesTruncated => "candidates_truncated",
            OverlapRuleError::OriginalRequired => "invalid_input",
            OverlapRuleError::OriginalForbiddenForKeep => "invalid_input",
            OverlapRuleError::OriginalNotInCandidates => "invalid_original_transaction",
            OverlapRuleError::ExclusionBlocked(_) => "exclusion_blocked",
        }
    }
}

/// Validates that a feed account is eligible for overlap review: must be a
/// non-CSV live feed mapped to a GL account.
pub fn validate_live_feed(provider: Provider, account_id: Option<Uuid>) -> Result<Uuid, OverlapRuleError> {
    if provider == Provider::Csv {
        return Err(OverlapRuleError::InvalidFeedAccount);
    }
    account_id.ok_or(OverlapRuleError::InvalidFeedAccount)
}

/// Whether an incoming live-feed row is eligible for overlap review (pending
/// and unposted).
pub const fn is_incoming_eligible(status: TransactionStatus, journal_entry_id: Option<Uuid>) -> bool {
    matches!(status, TransactionStatus::Pending) && journal_entry_id.is_none()
}

/// Whether a CSV row is eligible as an overlap candidate: not ignored, or
/// ignored specifically with `resolution_type = 'pre_ledger'`.
pub fn is_csv_candidate_eligible(status: TransactionStatus, resolution_type: Option<&str>) -> bool {
    status != TransactionStatus::Ignored || resolution_type == Some(RESOLUTION_PRE_LEDGER)
}

/// Whether two dates fall within the symmetric `±3`-day overlap window.
pub fn dates_within_window(incoming_date: NaiveDate, candidate_date: NaiveDate) -> bool {
    (candidate_date - incoming_date).num_days().abs() <= DATE_WINDOW_DAYS
}

/// Full pure predicate for whether a CSV row on the same GL account and company
/// is a candidate match for an incoming live-feed row.
#[allow(clippy::too_many_arguments)]
pub fn matches_candidate_criteria(
    incoming_date: NaiveDate,
    incoming_amount: Cents,
    incoming_currency: &str,
    candidate_date: NaiveDate,
    candidate_amount: Cents,
    candidate_currency: &str,
    candidate_status: TransactionStatus,
    candidate_resolution_type: Option<&str>,
) -> bool {
    incoming_amount == candidate_amount
        && incoming_currency == candidate_currency
        && dates_within_window(incoming_date, candidate_date)
        && is_csv_candidate_eligible(candidate_status, candidate_resolution_type)
}

/// Whether a saved `keep` decision still matches the current snapshot digest.
pub fn is_kept_for_snapshot(saved_decision: Option<(OverlapDecisionKind, &str)>, current_digest: &str) -> bool {
    matches!(
        saved_decision,
        Some((OverlapDecisionKind::Keep, saved_digest)) if saved_digest == current_digest
    )
}

/// Validates a `keep` or `exclude` decision against the freshly recomputed
/// snapshot and exclusion blockers.
///
/// Returns `Ok(None)` for `Keep` and `Ok(Some(original_id))` for `Exclude`.
pub fn validate_decision(
    decision: OverlapDecisionKind,
    original_id: Option<Uuid>,
    snapshot: &OverlapSnapshot,
    exclusion_blockers: &[String],
) -> Result<Option<Uuid>, OverlapRuleError> {
    if snapshot.candidates.is_empty() {
        return Err(OverlapRuleError::NoCandidates);
    }

    match decision {
        OverlapDecisionKind::Keep => {
            if original_id.is_some() {
                return Err(OverlapRuleError::OriginalForbiddenForKeep);
            }
            if snapshot.more_candidates {
                return Err(OverlapRuleError::CandidatesTruncated);
            }
            Ok(None)
        }
        OverlapDecisionKind::Exclude => {
            if !exclusion_blockers.is_empty() {
                return Err(OverlapRuleError::ExclusionBlocked(exclusion_blockers.to_vec()));
            }
            let chosen = original_id.ok_or(OverlapRuleError::OriginalRequired)?;
            if !snapshot.candidates.iter().any(|c| c.id == chosen) {
                return Err(OverlapRuleError::OriginalNotInCandidates);
            }
            Ok(Some(chosen))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn sample_row(id: Uuid, feed_id: Uuid, date: NaiveDate, amount: i64) -> OverlapRowSnapshot {
        OverlapRowSnapshot {
            id,
            feed_id,
            date,
            amount_cents: Cents(amount),
            currency: "USD".to_owned(),
            description: Some("Coffee Shop".to_owned()),
            status: TransactionStatus::Pending,
            journal_entry_id: None,
            resolution_type: None,
            updated_at: format_timestamp_micros(Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap()),
        }
    }

    fn sample_snapshot(more_candidates: bool) -> (OverlapSnapshot, Uuid) {
        let company_id = Uuid::from_u128(1);
        let feed_id = Uuid::from_u128(2);
        let account_id = Uuid::from_u128(3);
        let csv_feed_id = Uuid::from_u128(4);
        let incoming_id = Uuid::from_u128(10);
        let cand_id = Uuid::from_u128(20);
        let date = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let snap = OverlapSnapshot {
            company_id,
            feed_id,
            account_id,
            incoming: sample_row(incoming_id, feed_id, date, -5000),
            candidates: vec![sample_row(cand_id, csv_feed_id, date, -5000)],
            more_candidates,
        };
        (snap, cand_id)
    }

    #[test]
    fn live_feed_validation_rejects_csv_and_unmapped() {
        let acct = Uuid::from_u128(99);
        assert_eq!(
            validate_live_feed(Provider::Csv, Some(acct)),
            Err(OverlapRuleError::InvalidFeedAccount)
        );
        assert_eq!(
            validate_live_feed(Provider::StripeFc, None),
            Err(OverlapRuleError::InvalidFeedAccount)
        );
        assert_eq!(validate_live_feed(Provider::StripeFc, Some(acct)), Ok(acct));
        assert_eq!(validate_live_feed(Provider::Mercury, Some(acct)), Ok(acct));
        assert_eq!(validate_live_feed(Provider::Ramp, Some(acct)), Ok(acct));
        assert_eq!(validate_live_feed(Provider::StripeBalance, Some(acct)), Ok(acct));
    }

    #[test]
    fn csv_candidate_eligibility_includes_pre_ledger_only_when_ignored() {
        assert!(is_csv_candidate_eligible(TransactionStatus::Pending, None));
        assert!(is_csv_candidate_eligible(TransactionStatus::Categorized, None));
        assert!(is_csv_candidate_eligible(TransactionStatus::Matched, None));
        assert!(is_csv_candidate_eligible(
            TransactionStatus::Resolved,
            Some("owner_allocation")
        ));
        assert!(!is_csv_candidate_eligible(TransactionStatus::Ignored, None));
        assert!(!is_csv_candidate_eligible(
            TransactionStatus::Ignored,
            Some(RESOLUTION_FEED_OVERLAP_DUPLICATE)
        ));
        assert!(is_csv_candidate_eligible(
            TransactionStatus::Ignored,
            Some(RESOLUTION_PRE_LEDGER)
        ));
    }

    #[test]
    fn validate_decision_enforces_truncation_blockers_and_candidate_membership() {
        let (snap, cand_id) = sample_snapshot(false);
        assert_eq!(validate_decision(OverlapDecisionKind::Keep, None, &snap, &[]), Ok(None));
        assert_eq!(
            validate_decision(OverlapDecisionKind::Keep, Some(cand_id), &snap, &[]),
            Err(OverlapRuleError::OriginalForbiddenForKeep)
        );
        assert_eq!(
            validate_decision(OverlapDecisionKind::Exclude, Some(cand_id), &snap, &[]),
            Ok(Some(cand_id))
        );
        assert_eq!(
            validate_decision(OverlapDecisionKind::Exclude, None, &snap, &[]),
            Err(OverlapRuleError::OriginalRequired)
        );
        assert_eq!(
            validate_decision(OverlapDecisionKind::Exclude, Some(Uuid::from_u128(999)), &snap, &[]),
            Err(OverlapRuleError::OriginalNotInCandidates)
        );
        assert_eq!(
            validate_decision(
                OverlapDecisionKind::Exclude,
                Some(cand_id),
                &snap,
                &["transfer match".to_owned()]
            ),
            Err(OverlapRuleError::ExclusionBlocked(vec!["transfer match".to_owned()]))
        );

        let (trunc, _) = sample_snapshot(true);
        assert_eq!(
            validate_decision(OverlapDecisionKind::Keep, None, &trunc, &[]),
            Err(OverlapRuleError::CandidatesTruncated)
        );
        // Exclusion of a displayed original is still allowed when truncated.
        assert_eq!(
            validate_decision(OverlapDecisionKind::Exclude, Some(cand_id), &trunc, &[]),
            Ok(Some(cand_id))
        );
    }

    #[test]
    fn snapshot_digest_is_sensitive_to_changes() {
        let (mut snap, _) = sample_snapshot(false);
        let d0 = snapshot_digest(&snap);
        assert!(is_valid_digest_hex(&d0));

        snap.account_id = Uuid::from_u128(333);
        assert_ne!(snapshot_digest(&snap), d0);

        let (mut snap2, _) = sample_snapshot(false);
        snap2.candidates[0].status = TransactionStatus::Categorized;
        assert_ne!(snapshot_digest(&snap2), d0);

        let (mut snap3, _) = sample_snapshot(false);
        snap3.more_candidates = true;
        assert_ne!(snapshot_digest(&snap3), d0);
    }

    proptest! {
        #[test]
        fn date_window_is_symmetric_and_exact(
            day1 in -10_000i64..10_000,
            day2 in -10_000i64..10_000,
        ) {
            let epoch = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            let d1 = epoch + chrono::Duration::days(day1);
            let d2 = epoch + chrono::Duration::days(day2);
            let inside = (day1 - day2).abs() <= DATE_WINDOW_DAYS;
            prop_assert_eq!(dates_within_window(d1, d2), inside);
            prop_assert_eq!(dates_within_window(d1, d2), dates_within_window(d2, d1));
        }

        #[test]
        fn digest_is_always_64_lowercase_hex_and_deterministic(
            amount in -1_000_000i64..1_000_000,
            more in any::<bool>(),
            desc in prop::option::of("[a-zA-Z0-9 ]{0,40}"),
        ) {
            let (mut snap, _) = sample_snapshot(more);
            snap.incoming.amount_cents = Cents(amount);
            snap.incoming.description = desc;
            let d1 = snapshot_digest(&snap);
            let d2 = snapshot_digest(&snap);
            prop_assert_eq!(&d1, &d2);
            prop_assert!(is_valid_digest_hex(&d1));
        }

        #[test]
        fn keep_always_refuses_truncated_or_with_original(
            has_original in any::<bool>(),
            more in any::<bool>(),
        ) {
            let (snap, cand_id) = sample_snapshot(more);
            let orig = has_original.then_some(cand_id);
            let res = validate_decision(OverlapDecisionKind::Keep, orig, &snap, &[]);
            if has_original || more {
                prop_assert!(res.is_err());
            } else {
                prop_assert_eq!(res, Ok(None));
            }
        }
    }
}
