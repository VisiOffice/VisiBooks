//! Agent proposals: pure validation, status transitions, title normalization,
//! and canonical payload hashing.
//!
//! No I/O, no clock, no database.
//!
//! Legacy Rails defined an `expired` status in its enum that nothing ever set;
//! VisiBooks intentionally drops `expired` and supports only `pending`,
//! `approved`, `rejected`, and `failed`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Maximum character length of a proposal title. Longer titles are trimmed
/// rather than rejected.
pub const TITLE_MAX: usize = 120;

/// Minimum character length of a proposal rationale (after trimming).
pub const RATIONALE_MIN: usize = 10;

/// Maximum character length of a proposal rationale (after trimming).
pub const RATIONALE_MAX: usize = 2000;

/// Maximum character length of an optional rejection reason (after trimming).
pub const REJECT_REASON_MAX: usize = 2000;

/// Maximum number of proposals returned by `proposal.list` for a person.
pub const MAX_LIST_LIMIT: i64 = 100;

/// Maximum and default number of proposals returned by `proposal.list` for an agent.
pub const AGENT_LIST_LIMIT: i64 = 50;

/// Lifecycle state of an agent proposal.
///
/// The unused Rails `expired` state is intentionally dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Approved,
    Rejected,
    Failed,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProposalStatus::Pending => "pending",
            ProposalStatus::Approved => "approved",
            ProposalStatus::Rejected => "rejected",
            ProposalStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => ProposalStatus::Pending,
            "approved" => ProposalStatus::Approved,
            "rejected" => ProposalStatus::Rejected,
            "failed" => ProposalStatus::Failed,
            _ => return None,
        })
    }

    pub fn is_pending(self) -> bool {
        self == ProposalStatus::Pending
    }

    pub fn is_decided(self) -> bool {
        !self.is_pending()
    }
}

impl fmt::Display for ProposalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProposalStatus {
    type Err = ProposalParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ProposalParseError {
            kind: "proposal_status",
            value: s.to_owned(),
        })
    }
}

/// Proposal kinds supported for creation and execution.
///
/// Designed as a small enum with one executor per variant so later phases
/// (automations, vendor workflows, categorization) remain purely additive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    JournalEntry,
    Reversal,
    ClosingEntry,
    Categorization,
    Automation,
    TransferLink,
    InvoicePost,
    PlaybookRuling,
}

impl ProposalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProposalKind::JournalEntry => "journal_entry",
            ProposalKind::Reversal => "reversal",
            ProposalKind::ClosingEntry => "closing_entry",
            ProposalKind::Categorization => "categorization",
            ProposalKind::Automation => "automation",
            ProposalKind::TransferLink => "transfer_link",
            ProposalKind::InvoicePost => "invoice_post",
            ProposalKind::PlaybookRuling => "playbook_ruling",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "journal_entry" => ProposalKind::JournalEntry,
            "reversal" => ProposalKind::Reversal,
            "closing_entry" => ProposalKind::ClosingEntry,
            "categorization" => ProposalKind::Categorization,
            "automation" => ProposalKind::Automation,
            "transfer_link" => ProposalKind::TransferLink,
            "invoice_post" => ProposalKind::InvoicePost,
            "playbook_ruling" => ProposalKind::PlaybookRuling,
            _ => return None,
        })
    }
}

impl fmt::Display for ProposalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProposalKind {
    type Err = ProposalParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ProposalParseError {
            kind: "proposal_kind",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} '{value}'")]
pub struct ProposalParseError {
    pub kind: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProposalError {
    #[error("rationale must be between {RATIONALE_MIN} and {RATIONALE_MAX} characters (got {actual})")]
    InvalidRationale { actual: usize },

    #[error("reason must be at most {REJECT_REASON_MAX} characters (got {actual})")]
    InvalidRejectReason { actual: usize },

    #[error("proposal is already {status}")]
    NotPending { status: ProposalStatus },

    #[error("proposal kind '{kind}' is not supported for execution")]
    UnsupportedKind { kind: String },
}

impl ProposalError {
    pub fn code(&self) -> &'static str {
        match self {
            ProposalError::InvalidRationale { .. } => "invalid_rationale",
            ProposalError::InvalidRejectReason { .. } => "invalid_reject_reason",
            ProposalError::NotPending { .. } => "proposal_not_pending",
            ProposalError::UnsupportedKind { .. } => "unsupported_proposal_kind",
        }
    }
}

/// Normalizes an optional proposal title: collapses runs of whitespace, trims
/// leading/trailing whitespace, and truncates to [`TITLE_MAX`] characters
/// rather than rejecting over-long titles. Returns `None` when absent or blank.
pub fn normalize_title(raw: Option<&str>) -> Option<String> {
    let squished: String = raw?.split_whitespace().collect::<Vec<_>>().join(" ");
    if squished.is_empty() {
        return None;
    }
    let truncated: String = squished.chars().take(TITLE_MAX).collect();
    let trimmed = truncated.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Trims and validates a proposal rationale (`10..=2000` Unicode characters).
pub fn validate_rationale(raw: &str) -> Result<String, ProposalError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if !(RATIONALE_MIN..=RATIONALE_MAX).contains(&len) {
        return Err(ProposalError::InvalidRationale { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates an optional rejection reason (`<= 2000` Unicode
/// characters). Blank values normalize to `None`.
pub fn normalize_reject_reason(raw: Option<&str>) -> Result<Option<String>, ProposalError> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let len = trimmed.chars().count();
    if len > REJECT_REASON_MAX {
        return Err(ProposalError::InvalidRejectReason { actual: len });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates that a stored proposal kind string is lowercase snake_case
/// (`^[a-z][a-z0-9_]*$`), suitable for storing imported legacy decided history.
pub fn is_valid_kind_name(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_lowercase() && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Recursively canonicalizes JSON object key ordering so hashes are
/// deterministic across Postgres `jsonb` round-trips.
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> = map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Computes the canonical lowercase hex SHA-256 digest of a proposal payload.
pub fn payload_sha256(payload: &Value) -> String {
    let canonical = canonicalize_json(payload);
    let bytes = serde_json::to_vec(&canonical).expect("canonical JSON serializes");
    hex::encode(Sha256::digest(&bytes))
}

/// Ensures a proposal is still `pending` before a review decision.
pub fn ensure_pending(status: ProposalStatus) -> Result<(), ProposalError> {
    if status.is_pending() {
        Ok(())
    } else {
        Err(ProposalError::NotPending { status })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn title_normalization_squishes_and_trims_without_rejecting() {
        assert_eq!(normalize_title(None), None);
        assert_eq!(normalize_title(Some("")), None);
        assert_eq!(normalize_title(Some("   \t\n  ")), None);
        assert_eq!(
            normalize_title(Some("  Record missing Stripe   application fee ")),
            Some("Record missing Stripe application fee".into())
        );

        let overlong = "x".repeat(300);
        let trimmed = normalize_title(Some(&overlong)).unwrap();
        assert_eq!(trimmed.chars().count(), TITLE_MAX);

        // Multi-byte UTF-8 characters truncate on character boundaries.
        let emoji = "€".repeat(150);
        let trimmed_emoji = normalize_title(Some(&emoji)).unwrap();
        assert_eq!(trimmed_emoji.chars().count(), TITLE_MAX);
    }

    #[test]
    fn rationale_validation_enforces_bounds() {
        assert_eq!(validate_rationale("").unwrap_err().code(), "invalid_rationale");
        assert_eq!(
            validate_rationale("   short   ").unwrap_err().code(),
            "invalid_rationale"
        );
        assert_eq!(validate_rationale("123456789").unwrap_err().code(), "invalid_rationale");
        assert_eq!(validate_rationale("  1234567890  ").unwrap(), "1234567890");
        assert_eq!(
            validate_rationale(&"a".repeat(RATIONALE_MAX)).unwrap().len(),
            RATIONALE_MAX
        );
        assert_eq!(
            validate_rationale(&"a".repeat(RATIONALE_MAX + 1)).unwrap_err().code(),
            "invalid_rationale"
        );
    }

    #[test]
    fn reject_reason_normalizes_and_bounds() {
        assert_eq!(normalize_reject_reason(None).unwrap(), None);
        assert_eq!(normalize_reject_reason(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_reject_reason(Some("  wrong account  ")).unwrap(),
            Some("wrong account".into())
        );
        assert_eq!(
            normalize_reject_reason(Some(&"r".repeat(REJECT_REASON_MAX + 1)))
                .unwrap_err()
                .code(),
            "invalid_reject_reason"
        );
    }

    #[test]
    fn status_and_kind_round_trip_and_expired_is_dropped() {
        for s in [
            ProposalStatus::Pending,
            ProposalStatus::Approved,
            ProposalStatus::Rejected,
            ProposalStatus::Failed,
        ] {
            assert_eq!(ProposalStatus::from_str(s.as_str()).unwrap(), s);
        }
        assert!(ProposalStatus::parse("expired").is_none());

        for k in [
            ProposalKind::JournalEntry,
            ProposalKind::Reversal,
            ProposalKind::ClosingEntry,
            ProposalKind::Categorization,
            ProposalKind::Automation,
            ProposalKind::TransferLink,
            ProposalKind::InvoicePost,
            ProposalKind::PlaybookRuling,
        ] {
            assert_eq!(ProposalKind::from_str(k.as_str()).unwrap(), k);
        }
        assert!(ProposalKind::parse("vendor_workflow").is_none());
        assert!(is_valid_kind_name("journal_entry"));
        assert!(is_valid_kind_name("vendor_workflow"));
        assert!(!is_valid_kind_name(""));
        assert!(!is_valid_kind_name("JournalEntry"));
    }

    #[test]
    fn payload_sha256_is_canonical_and_sensitive() {
        let a = json!({
            "memo": "Accrue insurance",
            "entry_date": "2026-02-15",
            "lines": [
                { "side": "debit", "amount": 12000 },
                { "amount": 12000, "side": "credit" }
            ]
        });
        let b = json!({
            "lines": [
                { "amount": 12000, "side": "debit" },
                { "side": "credit", "amount": 12000 }
            ],
            "entry_date": "2026-02-15",
            "memo": "Accrue insurance"
        });
        let c = json!({
            "memo": "Accrue insurance",
            "entry_date": "2026-02-16",
            "lines": [
                { "side": "debit", "amount": 12000 },
                { "side": "credit", "amount": 12000 }
            ]
        });

        let ha = payload_sha256(&a);
        assert_eq!(ha.len(), 64);
        assert!(ha.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f')));
        assert_eq!(ha, payload_sha256(&b));
        assert_ne!(ha, payload_sha256(&c));
    }

    proptest! {
        #[test]
        fn normalized_title_never_exceeds_max_or_has_outer_spaces(raw in "\\PC{0,300}") {
            if let Some(t) = normalize_title(Some(&raw)) {
                prop_assert!(!t.is_empty());
                prop_assert!(t.chars().count() <= TITLE_MAX);
                prop_assert_eq!(t.trim(), t.as_str());
                prop_assert!(!t.contains("  "));
            }
        }

        #[test]
        fn rationale_bounds_hold_for_arbitrary_strings(raw in "[A-Za-z0-9 ]{0,2100}") {
            let trimmed_len = raw.trim().chars().count();
            let res = validate_rationale(&raw);
            if (RATIONALE_MIN..=RATIONALE_MAX).contains(&trimmed_len) {
                prop_assert!(res.is_ok());
            } else {
                prop_assert!(res.is_err());
            }
        }

        #[test]
        fn payload_hash_is_always_64_lowercase_hex(
            k1 in "[a-z]{1,8}",
            k2 in "[a-z]{1,8}",
            v1 in -100_000i64..100_000i64,
            v2 in "[A-Za-z0-9 ]{0,40}",
        ) {
            prop_assume!(k1 != k2);
            let mut m1 = Map::new();
            m1.insert(k1.clone(), json!(v1));
            m1.insert(k2.clone(), json!(v2));
            let mut m2 = Map::new();
            m2.insert(k2, json!(v2));
            m2.insert(k1, json!(v1));
            let h1 = payload_sha256(&Value::Object(m1));
            let h2 = payload_sha256(&Value::Object(m2));
            prop_assert_eq!(&h1, &h2);
            prop_assert_eq!(h1.len(), 64);
            prop_assert!(h1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        }
    }
}
