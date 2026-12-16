//! Categorization rules and immutable content-addressed rule versions: pure
//! validation, row matching, canonical JSON snapshotting, and SHA-256 digests.
//!
//! No I/O, no clock, no database.
//!
//! Personal-ledger `assign` rules belong to Phase 5 (owner ledger) and are
//! intentionally omitted here: company-scoped categorization rules support
//! `categorize` and `ignore`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;

/// Minimum length of a rule name on direct create/update (after trimming).
pub const MIN_NAME_LEN: usize = 1;

/// Maximum length of a rule name (after trimming).
pub const MAX_NAME_LEN: usize = 120;

/// Minimum length of a description pattern on direct create/update (after trimming).
pub const MIN_PATTERN_LEN: usize = 1;

/// Maximum length of a description pattern (after trimming).
pub const MAX_PATTERN_LEN: usize = 120;

/// Minimum length of a rule name in `propose_automation` (after trimming).
pub const PROPOSAL_MIN_NAME_LEN: usize = 2;

/// Minimum length of a description pattern in `propose_automation` (after trimming).
pub const PROPOSAL_MIN_PATTERN_LEN: usize = 2;

/// Maximum number of newest matching pending transactions returned by `rule.preview`.
pub const PREVIEW_LIMIT: i64 = 50;

/// Maximum number of sample matching pending transactions stored in an
/// `automation` proposal preview.
pub const PROPOSAL_PREVIEW_SAMPLE_LIMIT: i64 = 10;

/// Rule version source recorded for direct person API/command mutations.
pub const SOURCE_BOOKS_API: &str = "books_api";

/// Rule version source recorded when a person approves an agent automation proposal.
pub const SOURCE_AGENT_APPROVAL: &str = "agent_approval";

/// Canonical `rule_type` recorded in lineage events and `transaction_postings`.
pub const RULE_TYPE_CATEGORIZATION: &str = "categorization_rule";

/// Legacy Rails polymorphic `rule_type` for `Books::CategorizationRule`.
pub const RAILS_RULE_TYPE_CATEGORIZATION: &str = "Books::CategorizationRule";

/// What a categorization rule does to a matching pending bank transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Categorize,
    Ignore,
}

impl RuleAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            RuleAction::Categorize => "categorize",
            RuleAction::Ignore => "ignore",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "categorize" => RuleAction::Categorize,
            "ignore" => RuleAction::Ignore,
            _ => return None,
        })
    }
}

impl fmt::Display for RuleAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RuleAction {
    type Err = ParseRuleEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRuleEnumError {
            kind: "rule_action",
            value: s.to_owned(),
        })
    }
}

/// How a categorization rule filters on the absolute transaction amount
/// (`|amount_cents|`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmountMatch {
    Any,
    Equals,
    Between,
}

impl AmountMatch {
    pub const fn as_str(self) -> &'static str {
        match self {
            AmountMatch::Any => "any",
            AmountMatch::Equals => "equals",
            AmountMatch::Between => "between",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "any" => AmountMatch::Any,
            "equals" => AmountMatch::Equals,
            "between" => AmountMatch::Between,
            _ => return None,
        })
    }
}

impl fmt::Display for AmountMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AmountMatch {
    type Err = ParseRuleEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRuleEnumError {
            kind: "amount_match",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} '{value}'")]
pub struct ParseRuleEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Complete categorization rule definition used for validation, row matching,
/// equivalence checks, and canonical content-addressed snapshotting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleDefinition {
    pub name: String,
    pub description_pattern: String,
    pub rule_action: RuleAction,
    pub amount_match: AmountMatch,
    pub amount_value_cents: Option<Cents>,
    pub amount_max_cents: Option<Cents>,
    pub category_account_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
    pub active: bool,
    pub auto_apply: bool,
}

/// Candidate pending bank transaction fields inspected by [`matches_transaction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchCandidate<'a> {
    pub description: Option<&'a str>,
    pub feed_account_id: Uuid,
    pub amount_cents: Cents,
}

/// Canonical JSON snapshot and its lowercase hex SHA-256 digest for an
/// immutable rule version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleVersionSnapshot {
    pub snapshot: Value,
    pub definition_sha256: String,
}

/// Domain validation errors for categorization rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleError {
    #[error("rule name cannot be blank")]
    BlankName,

    #[error("rule name must be between {PROPOSAL_MIN_NAME_LEN} and {MAX_NAME_LEN} characters (got {actual})")]
    NameTooShort { actual: usize },

    #[error("rule name must be at most {MAX_NAME_LEN} characters (got {actual})")]
    NameTooLong { actual: usize },

    #[error("description_pattern cannot be blank")]
    BlankPattern,

    #[error(
        "description_pattern must be between {PROPOSAL_MIN_PATTERN_LEN} and {MAX_PATTERN_LEN} characters (got {actual})"
    )]
    PatternTooShort { actual: usize },

    #[error("description_pattern must be at most {MAX_PATTERN_LEN} characters (got {actual})")]
    PatternTooLong { actual: usize },

    #[error("category_account_id is required when rule_action is categorize")]
    CategoryAccountRequired,

    #[error("category_account_id is not allowed when rule_action is ignore")]
    CategoryAccountNotAllowed,

    #[error("amount_value_cents and amount_max_cents must be omitted when amount_match is any")]
    AmountBoundsNotAllowedForAny,

    #[error("amount_value_cents is required when amount_match is equals")]
    AmountValueRequiredForEquals,

    #[error("amount_max_cents is not allowed when amount_match is equals")]
    AmountMaxNotAllowedForEquals,

    #[error("at least one of amount_value_cents or amount_max_cents is required when amount_match is between")]
    AmountBoundRequiredForBetween,

    #[error("{field} must be non-negative (matched against absolute transaction amount)")]
    NegativeAmountBound { field: &'static str },

    #[error("amount_value_cents ({min}) must not exceed amount_max_cents ({max})")]
    AmountRangeInverted { min: Cents, max: Cents },
}

impl RuleError {
    /// Stable machine-readable refusal code.
    pub const fn code(&self) -> &'static str {
        match self {
            RuleError::BlankName => "blank_name",
            RuleError::NameTooShort { .. } => "invalid_name",
            RuleError::NameTooLong { .. } => "name_too_long",
            RuleError::BlankPattern => "blank_pattern",
            RuleError::PatternTooShort { .. } => "invalid_pattern",
            RuleError::PatternTooLong { .. } => "pattern_too_long",
            RuleError::CategoryAccountRequired => "category_account_required",
            RuleError::CategoryAccountNotAllowed => "category_account_not_allowed",
            RuleError::AmountBoundsNotAllowedForAny => "amount_bounds_not_allowed",
            RuleError::AmountValueRequiredForEquals => "amount_value_required",
            RuleError::AmountMaxNotAllowedForEquals => "amount_max_not_allowed",
            RuleError::AmountBoundRequiredForBetween => "amount_bound_required",
            RuleError::NegativeAmountBound { .. } => "negative_amount_bound",
            RuleError::AmountRangeInverted { .. } => "amount_range_inverted",
        }
    }
}

/// Trims and validates a rule name for direct create/update (`1..=120` chars).
pub fn validate_name(raw: &str) -> Result<String, RuleError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < MIN_NAME_LEN {
        return Err(RuleError::BlankName);
    }
    if len > MAX_NAME_LEN {
        return Err(RuleError::NameTooLong { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates a rule name for `propose_automation` (`2..=120` chars).
pub fn validate_proposal_name(raw: &str) -> Result<String, RuleError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < PROPOSAL_MIN_NAME_LEN {
        return Err(RuleError::NameTooShort { actual: len });
    }
    if len > MAX_NAME_LEN {
        return Err(RuleError::NameTooLong { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates a description substring pattern for direct create/update (`1..=120` chars).
pub fn validate_pattern(raw: &str) -> Result<String, RuleError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < MIN_PATTERN_LEN {
        return Err(RuleError::BlankPattern);
    }
    if len > MAX_PATTERN_LEN {
        return Err(RuleError::PatternTooLong { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates a description substring pattern for `propose_automation` (`2..=120` chars).
pub fn validate_proposal_pattern(raw: &str) -> Result<String, RuleError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < PROPOSAL_MIN_PATTERN_LEN {
        return Err(RuleError::PatternTooShort { actual: len });
    }
    if len > MAX_PATTERN_LEN {
        return Err(RuleError::PatternTooLong { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Validates the amount-matching configuration against the rule invariants:
/// - `any`: neither bound may be set.
/// - `equals`: `amount_value_cents` is required and `>= 0`; `amount_max_cents` must be `None`.
/// - `between`: at least one bound is required, each present bound must be `>= 0`,
///   and when both are set `amount_value_cents <= amount_max_cents`.
pub fn validate_amount_match(
    amount_match: AmountMatch,
    amount_value_cents: Option<Cents>,
    amount_max_cents: Option<Cents>,
) -> Result<(), RuleError> {
    if let Some(v) = amount_value_cents
        && v.0 < 0
    {
        return Err(RuleError::NegativeAmountBound {
            field: "amount_value_cents",
        });
    }
    if let Some(m) = amount_max_cents
        && m.0 < 0
    {
        return Err(RuleError::NegativeAmountBound {
            field: "amount_max_cents",
        });
    }

    match amount_match {
        AmountMatch::Any => {
            if amount_value_cents.is_some() || amount_max_cents.is_some() {
                return Err(RuleError::AmountBoundsNotAllowedForAny);
            }
        }
        AmountMatch::Equals => {
            if amount_value_cents.is_none() {
                return Err(RuleError::AmountValueRequiredForEquals);
            }
            if amount_max_cents.is_some() {
                return Err(RuleError::AmountMaxNotAllowedForEquals);
            }
        }
        AmountMatch::Between => {
            if amount_value_cents.is_none() && amount_max_cents.is_none() {
                return Err(RuleError::AmountBoundRequiredForBetween);
            }
            if let (Some(min), Some(max)) = (amount_value_cents, amount_max_cents)
                && min.0 > max.0
            {
                return Err(RuleError::AmountRangeInverted { min, max });
            }
        }
    }
    Ok(())
}

/// Validates that `category_account_id` matches `rule_action`.
pub fn validate_action_target(action: RuleAction, category_account_id: Option<Uuid>) -> Result<(), RuleError> {
    match action {
        RuleAction::Categorize if category_account_id.is_none() => Err(RuleError::CategoryAccountRequired),
        RuleAction::Ignore if category_account_id.is_some() => Err(RuleError::CategoryAccountNotAllowed),
        _ => Ok(()),
    }
}

/// Validates a complete [`RuleDefinition`].
pub fn validate_definition(def: &RuleDefinition) -> Result<(), RuleError> {
    validate_name(&def.name)?;
    validate_pattern(&def.description_pattern)?;
    validate_action_target(def.rule_action, def.category_account_id)?;
    validate_amount_match(def.amount_match, def.amount_value_cents, def.amount_max_cents)?;
    Ok(())
}

/// Pure matcher mirroring the SQL matching predicate:
/// 1. `description` must be present and contain `description_pattern` as a
///    case-insensitive literal substring.
/// 2. If `feed_account_id` is set, the row must belong to that feed account.
/// 3. Amount matching compares `|amount_cents|` against `any` / `equals` /
///    inclusive `between` bounds.
pub fn matches_transaction(def: &RuleDefinition, row: MatchCandidate<'_>) -> bool {
    let Some(description) = row.description else {
        return false;
    };
    if def.description_pattern.is_empty() {
        return false;
    }
    if !description
        .to_lowercase()
        .contains(&def.description_pattern.to_lowercase())
    {
        return false;
    }

    if let Some(required_feed) = def.feed_account_id
        && row.feed_account_id != required_feed
    {
        return false;
    }

    let abs_amount = row.amount_cents.0.unsigned_abs();
    match def.amount_match {
        AmountMatch::Any => true,
        AmountMatch::Equals => def
            .amount_value_cents
            .is_some_and(|v| v.0 >= 0 && abs_amount == v.0 as u64),
        AmountMatch::Between => {
            if def.amount_value_cents.is_none() && def.amount_max_cents.is_none() {
                return false;
            }
            if let Some(min) = def.amount_value_cents
                && (min.0 < 0 || abs_amount < min.0 as u64)
            {
                return false;
            }
            if let Some(max) = def.amount_max_cents
                && (max.0 < 0 || abs_amount > max.0 as u64)
            {
                return false;
            }
            true
        }
    }
}

/// Returns true when two definitions represent an equivalent automation rule
/// (case-insensitive pattern, identical action, category account, feed account,
/// contact, and amount match bounds), ignoring display name and active/auto_apply.
pub fn is_equivalent_definition(a: &RuleDefinition, b: &RuleDefinition) -> bool {
    a.description_pattern.to_lowercase() == b.description_pattern.to_lowercase()
        && a.rule_action == b.rule_action
        && a.category_account_id == b.category_account_id
        && a.feed_account_id == b.feed_account_id
        && a.contact_id == b.contact_id
        && a.amount_match == b.amount_match
        && a.amount_value_cents == b.amount_value_cents
        && a.amount_max_cents == b.amount_max_cents
}

/// Human-readable preview action label matching Rails proposal previews.
pub fn preview_action_label(action: RuleAction, category_account: Option<(&str, &str)>) -> String {
    match action {
        RuleAction::Ignore => "Ignore matching transactions".to_owned(),
        RuleAction::Categorize => match category_account {
            Some((number, name)) => format!("Categorize to {number} {name}"),
            None => "Categorize matching transactions".to_owned(),
        },
    }
}

/// Recursively sorts every JSON object's keys lexicographically so equivalent
/// JSON values serialize identically regardless of input key order or
/// formatting whitespace.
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

/// Serializes `value` as compact canonical UTF-8 JSON (sorted keys, no extra
/// whitespace).
pub fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let canonical = canonicalize_json(value);
    serde_json::to_vec(&canonical).expect("canonical JSON value always serializes")
}

/// Computes the canonical lowercase 64-character hex SHA-256 digest of a JSON
/// value (insensitive to object key order and source whitespace).
pub fn canonical_json_sha256(value: &Value) -> String {
    let bytes = canonical_json_bytes(value);
    hex::encode(Sha256::digest(&bytes))
}

/// Builds the canonical JSON snapshot of a [`RuleDefinition`] and its
/// content-addressed SHA-256 digest.
pub fn build_rule_snapshot(def: &RuleDefinition) -> RuleVersionSnapshot {
    let raw = json!({
        "name": def.name,
        "description_pattern": def.description_pattern,
        "rule_action": def.rule_action,
        "amount_match": def.amount_match,
        "amount_value_cents": def.amount_value_cents.map(|c| c.0),
        "amount_max_cents": def.amount_max_cents.map(|c| c.0),
        "category_account_id": def.category_account_id,
        "feed_account_id": def.feed_account_id,
        "contact_id": def.contact_id,
        "active": def.active,
        "auto_apply": def.auto_apply,
    });
    let snapshot = canonicalize_json(&raw);
    let definition_sha256 = canonical_json_sha256(&snapshot);
    RuleVersionSnapshot {
        snapshot,
        definition_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample_rule() -> RuleDefinition {
        RuleDefinition {
            name: "AWS software".into(),
            description_pattern: "AWS".into(),
            rule_action: RuleAction::Categorize,
            amount_match: AmountMatch::Any,
            amount_value_cents: None,
            amount_max_cents: None,
            category_account_id: Some(Uuid::from_u128(10)),
            feed_account_id: None,
            contact_id: None,
            active: true,
            auto_apply: false,
        }
    }

    #[test]
    fn enum_round_trips_and_assign_is_rejected() {
        for a in [RuleAction::Categorize, RuleAction::Ignore] {
            assert_eq!(RuleAction::from_str(a.as_str()).unwrap(), a);
        }
        assert!(RuleAction::parse("assign").is_none());
        assert!(RuleAction::from_str("assign").is_err());

        for m in [AmountMatch::Any, AmountMatch::Equals, AmountMatch::Between] {
            assert_eq!(AmountMatch::from_str(m.as_str()).unwrap(), m);
        }
        assert!(AmountMatch::parse("greater_than").is_none());
    }

    #[test]
    fn name_and_pattern_validation_bounds() {
        assert_eq!(validate_name("   ").unwrap_err().code(), "blank_name");
        assert_eq!(validate_name("  X  ").unwrap(), "X");
        assert_eq!(
            validate_name(&"a".repeat(MAX_NAME_LEN + 1)).unwrap_err().code(),
            "name_too_long"
        );
        assert_eq!(validate_proposal_name("X").unwrap_err().code(), "invalid_name");
        assert_eq!(validate_proposal_name("  XY  ").unwrap(), "XY");

        assert_eq!(validate_pattern("").unwrap_err().code(), "blank_pattern");
        assert_eq!(validate_pattern("  A  ").unwrap(), "A");
        assert_eq!(
            validate_pattern(&"p".repeat(MAX_PATTERN_LEN + 1)).unwrap_err().code(),
            "pattern_too_long"
        );
        assert_eq!(validate_proposal_pattern("A").unwrap_err().code(), "invalid_pattern");
        assert_eq!(validate_proposal_pattern("  AB  ").unwrap(), "AB");
    }

    #[test]
    fn amount_match_validation_enforces_issue_rules() {
        // any
        assert_eq!(validate_amount_match(AmountMatch::Any, None, None), Ok(()));
        assert_eq!(
            validate_amount_match(AmountMatch::Any, Some(Cents(100)), None)
                .unwrap_err()
                .code(),
            "amount_bounds_not_allowed"
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Any, None, Some(Cents(100)))
                .unwrap_err()
                .code(),
            "amount_bounds_not_allowed"
        );

        // equals
        assert_eq!(validate_amount_match(AmountMatch::Equals, Some(Cents(0)), None), Ok(()));
        assert_eq!(
            validate_amount_match(AmountMatch::Equals, Some(Cents(4200)), None),
            Ok(())
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Equals, None, None)
                .unwrap_err()
                .code(),
            "amount_value_required"
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Equals, Some(Cents(4200)), Some(Cents(5000)))
                .unwrap_err()
                .code(),
            "amount_max_not_allowed"
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Equals, Some(Cents(-100)), None)
                .unwrap_err()
                .code(),
            "negative_amount_bound"
        );

        // between
        assert_eq!(
            validate_amount_match(AmountMatch::Between, Some(Cents(100)), None),
            Ok(())
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, None, Some(Cents(500))),
            Ok(())
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, Some(Cents(500)), Some(Cents(500))),
            Ok(())
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, Some(Cents(100)), Some(Cents(500))),
            Ok(())
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, None, None)
                .unwrap_err()
                .code(),
            "amount_bound_required"
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, Some(Cents(600)), Some(Cents(500)))
                .unwrap_err()
                .code(),
            "amount_range_inverted"
        );
        assert_eq!(
            validate_amount_match(AmountMatch::Between, None, Some(Cents(-1)))
                .unwrap_err()
                .code(),
            "negative_amount_bound"
        );
    }

    #[test]
    fn action_target_validation() {
        assert_eq!(
            validate_action_target(RuleAction::Categorize, Some(Uuid::from_u128(1))),
            Ok(())
        );
        assert_eq!(
            validate_action_target(RuleAction::Categorize, None).unwrap_err().code(),
            "category_account_required"
        );
        assert_eq!(validate_action_target(RuleAction::Ignore, None), Ok(()));
        assert_eq!(
            validate_action_target(RuleAction::Ignore, Some(Uuid::from_u128(1)))
                .unwrap_err()
                .code(),
            "category_account_not_allowed"
        );
    }

    #[test]
    fn matches_case_insensitive_substring_feed_and_abs_amount() {
        let feed_a = Uuid::from_u128(1);
        let feed_b = Uuid::from_u128(2);

        let mut rule = sample_rule();
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("aws monthly charge"),
                feed_account_id: feed_a,
                amount_cents: Cents(-12_500),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: None,
                feed_account_id: feed_a,
                amount_cents: Cents(-12_500),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("Google Cloud"),
                feed_account_id: feed_a,
                amount_cents: Cents(-12_500),
            }
        ));

        // Feed restriction
        rule.feed_account_id = Some(feed_a);
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-100),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_b,
                amount_cents: Cents(-100),
            }
        ));

        // Equals matches absolute value for both inflow and outflow
        rule.feed_account_id = None;
        rule.amount_match = AmountMatch::Equals;
        rule.amount_value_cents = Some(Cents(4200));
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-4200),
            }
        ));
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS refund"),
                feed_account_id: feed_a,
                amount_cents: Cents(4200),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-4201),
            }
        ));

        // Between is inclusive on both ends and supports one-sided bounds
        rule.amount_match = AmountMatch::Between;
        rule.amount_value_cents = Some(Cents(1000));
        rule.amount_max_cents = Some(Cents(5000));
        for amt in [-1000, 1000, -3000, -5000, 5000] {
            assert!(matches_transaction(
                &rule,
                MatchCandidate {
                    description: Some("AWS"),
                    feed_account_id: feed_a,
                    amount_cents: Cents(amt),
                }
            ));
        }
        for amt in [-999, 5001] {
            assert!(!matches_transaction(
                &rule,
                MatchCandidate {
                    description: Some("AWS"),
                    feed_account_id: feed_a,
                    amount_cents: Cents(amt),
                }
            ));
        }

        // Min-only between
        rule.amount_max_cents = None;
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-999_999),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-999),
            }
        ));

        // Max-only between
        rule.amount_value_cents = None;
        rule.amount_max_cents = Some(Cents(5000));
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(0),
            }
        ));
        assert!(!matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(-5001),
            }
        ));

        // i64::MIN does not panic on unsigned_abs()
        rule.amount_match = AmountMatch::Between;
        rule.amount_value_cents = Some(Cents(100));
        rule.amount_max_cents = None;
        assert!(matches_transaction(
            &rule,
            MatchCandidate {
                description: Some("AWS"),
                feed_account_id: feed_a,
                amount_cents: Cents(i64::MIN),
            }
        ));
    }

    #[test]
    fn canonical_json_and_digest_ignore_key_order_and_whitespace() {
        let compact_a: Value = serde_json::from_str(
            r#"{"rule_action":"categorize","name":"AWS","nested":{"b":2,"a":1},"tags":["x","y"]}"#,
        )
        .unwrap();
        let pretty_reordered_b: Value = serde_json::from_str(
            r#"{
                "tags": [ "x", "y" ],
                "nested": {
                    "a": 1,
                    "b": 2
                },
                "name": "AWS",
                "rule_action": "categorize"
            }"#,
        )
        .unwrap();
        let changed_c: Value =
            serde_json::from_str(r#"{"rule_action":"ignore","name":"AWS","nested":{"a":1,"b":2},"tags":["x","y"]}"#)
                .unwrap();

        let digest_a = canonical_json_sha256(&compact_a);
        let digest_b = canonical_json_sha256(&pretty_reordered_b);
        let digest_c = canonical_json_sha256(&changed_c);

        assert_eq!(digest_a.len(), 64);
        assert!(digest_a.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_eq!(digest_a, digest_b);
        assert_eq!(
            canonical_json_bytes(&compact_a),
            canonical_json_bytes(&pretty_reordered_b)
        );
        assert_ne!(digest_a, digest_c);
    }

    #[test]
    fn rule_snapshot_changes_digest_when_any_definition_field_changes() {
        let base = sample_rule();
        let s1 = build_rule_snapshot(&base);

        let mut same = base.clone();
        assert_eq!(build_rule_snapshot(&same).definition_sha256, s1.definition_sha256);

        same.name = "AWS hosting".into();
        assert_ne!(build_rule_snapshot(&same).definition_sha256, s1.definition_sha256);

        let mut toggled = base.clone();
        toggled.auto_apply = true;
        assert_ne!(build_rule_snapshot(&toggled).definition_sha256, s1.definition_sha256);
    }

    proptest! {
        #[test]
        fn canonical_digest_invariant_to_key_order_and_whitespace(
            k1 in "[a-z_]{1,10}",
            k2 in "[a-z_]{1,10}",
            k3 in "[a-z_]{1,10}",
            v1 in -1_000_000i64..1_000_000i64,
            v2 in "[A-Za-z0-9 ]{0,40}",
            v3 in any::<bool>(),
            pad in "[ \t\n]{0,4}",
        ) {
            prop_assume!(k1 != k2 && k2 != k3 && k1 != k3);
            let s1 = format!(
                "{{\"{k1}\":{v1},\"{k2}\":{},\"{k3}\":{v3}}}",
                serde_json::to_string(&v2).unwrap()
            );
            let s2 = format!(
                "{{{pad}\"{k3}\"{pad}:{pad}{v3},{pad}\"{k1}\"{pad}:{pad}{v1},{pad}\"{k2}\"{pad}:{pad}{}{pad}}}",
                serde_json::to_string(&v2).unwrap()
            );
            let val1: Value = serde_json::from_str(&s1).unwrap();
            let val2: Value = serde_json::from_str(&s2).unwrap();
            let h1 = canonical_json_sha256(&val1);
            let h2 = canonical_json_sha256(&val2);
            prop_assert_eq!(&h1, &h2);
            prop_assert_eq!(h1.len(), 64);
            prop_assert!(h1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        }

        #[test]
        fn matches_equals_is_symmetric_in_sign(
            amount in -10_000_000i64..10_000_000i64,
            target in 0i64..10_000_000i64,
        ) {
            let mut rule = sample_rule();
            rule.amount_match = AmountMatch::Equals;
            rule.amount_value_cents = Some(Cents(target));
            let feed = Uuid::from_u128(1);
            let matched = matches_transaction(
                &rule,
                MatchCandidate {
                    description: Some("AWS charge"),
                    feed_account_id: feed,
                    amount_cents: Cents(amount),
                },
            );
            let matched_neg = matches_transaction(
                &rule,
                MatchCandidate {
                    description: Some("AWS charge"),
                    feed_account_id: feed,
                    amount_cents: Cents(-amount),
                },
            );
            prop_assert_eq!(matched, matched_neg);
            prop_assert_eq!(matched, amount.unsigned_abs() == target as u64);
        }

        #[test]
        fn between_validation_matches_bounds_invariant(
            min in prop::option::of(-1000i64..1000i64),
            max in prop::option::of(-1000i64..1000i64),
        ) {
            let res = validate_amount_match(
                AmountMatch::Between,
                min.map(Cents),
                max.map(Cents),
            );
            let expected_ok = (min.is_some() || max.is_some())
                && min.is_none_or(|v| v >= 0)
                && max.is_none_or(|v| v >= 0)
                && match (min, max) {
                    (Some(a), Some(b)) => a <= b,
                    _ => true,
                };
            prop_assert_eq!(res.is_ok(), expected_ok);
        }
    }
}
