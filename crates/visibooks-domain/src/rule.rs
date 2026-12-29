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
use crate::merchant_mapping;
use crate::segment::LineSegmentAssignment;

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

/// Rule version source recorded when a person approves a categorization proposal
/// with "always do this" enabled (issue #277).
pub const SOURCE_APPROVAL_ALWAYS: &str = "approval_always";

/// Rule version source recorded when a person answers an `ask_owner` question
/// with "always do this" enabled (issue #277).
pub const SOURCE_OWNER_ANSWER_ALWAYS: &str = "owner_answer_always";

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
    pub segments: Vec<LineSegmentAssignment>,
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

/// Returns a canonically sorted and deduplicated list of segment assignments.
pub fn canonical_segments(segments: &[LineSegmentAssignment]) -> Vec<LineSegmentAssignment> {
    let mut out = segments.to_vec();
    out.sort_by_key(|s| (s.segment_type_id, s.segment_id));
    out.dedup();
    out
}

/// Returns true when two definitions represent an equivalent automation rule
/// (case-insensitive pattern, identical action, category account, feed account,
/// contact, segments, and amount match bounds), ignoring display name and
/// active/auto_apply.
pub fn is_equivalent_definition(a: &RuleDefinition, b: &RuleDefinition) -> bool {
    a.description_pattern.to_lowercase() == b.description_pattern.to_lowercase()
        && a.rule_action == b.rule_action
        && a.category_account_id == b.category_account_id
        && a.feed_account_id == b.feed_account_id
        && a.contact_id == b.contact_id
        && canonical_segments(&a.segments) == canonical_segments(&b.segments)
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

/// Human-readable attribution shown on bank transaction reads and activity
/// feeds when a categorization rule version categorizes a bank row (#286).
pub fn format_rule_categorization_attribution(rule_name: &str, rule_version: i32) -> String {
    format!("categorized by rule {rule_name} v{rule_version}")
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
///
/// When `def.segments` is empty, `"segments"` is omitted from the snapshot so
/// rules without segments keep identical content-addressed digests across
/// versions. When non-empty, segments are canonically sorted before hashing.
pub fn build_rule_snapshot(def: &RuleDefinition) -> RuleVersionSnapshot {
    let mut raw = json!({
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
    let segs = canonical_segments(&def.segments);
    if !segs.is_empty()
        && let Some(obj) = raw.as_object_mut()
    {
        obj.insert(
            "segments".into(),
            Value::Array(
                segs.into_iter()
                    .map(|s| {
                        json!({
                            "segment_type_id": s.segment_type_id,
                            "segment_id": s.segment_id,
                        })
                    })
                    .collect(),
            ),
        );
    }
    let snapshot = canonicalize_json(&raw);
    let definition_sha256 = canonical_json_sha256(&snapshot);
    RuleVersionSnapshot {
        snapshot,
        definition_sha256,
    }
}

// ── Conflict detection & rule derivation (issue #277) ─────────────────────────

/// Why an existing active categorization rule conflicts with a candidate rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleConflictReason {
    DifferentAction,
    DifferentAccount,
    DifferentSegments,
    DifferentContact,
}

impl RuleConflictReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            RuleConflictReason::DifferentAction => "different_action",
            RuleConflictReason::DifferentAccount => "different_account",
            RuleConflictReason::DifferentSegments => "different_segments",
            RuleConflictReason::DifferentContact => "different_contact",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            RuleConflictReason::DifferentAction => {
                "overlaps on description pattern, feed scope, and amount range with a different rule action"
            }
            RuleConflictReason::DifferentAccount => {
                "overlaps on description pattern, feed scope, and amount range with a different target account"
            }
            RuleConflictReason::DifferentSegments => {
                "overlaps on description pattern, feed scope, and amount range with different segments"
            }
            RuleConflictReason::DifferentContact => {
                "overlaps on description pattern, feed scope, and amount range with a different contact"
            }
        }
    }
}

/// True when two case-insensitive substring patterns can match the same
/// transaction description (one is a substring of the other).
pub fn patterns_overlap(a: &str, b: &str) -> bool {
    let al = a.trim().to_lowercase();
    let bl = b.trim().to_lowercase();
    if al.is_empty() || bl.is_empty() {
        return false;
    }
    al.contains(&bl) || bl.contains(&al)
}

/// True when two optional feed-account scopes can match the same transaction.
pub fn feeds_overlap(a: Option<Uuid>, b: Option<Uuid>) -> bool {
    match (a, b) {
        (Some(fa), Some(fb)) => fa == fb,
        _ => true,
    }
}

/// Converts a rule's amount match into an inclusive `[lo, hi]` absolute-cents interval.
fn amount_interval(def: &RuleDefinition) -> (u64, u64) {
    match def.amount_match {
        AmountMatch::Any => (0, u64::MAX),
        AmountMatch::Equals => {
            let v = def.amount_value_cents.map_or(0, |c| c.0.max(0) as u64);
            (v, v)
        }
        AmountMatch::Between => {
            let lo = def.amount_value_cents.map_or(0, |c| c.0.max(0) as u64);
            let hi = def.amount_max_cents.map_or(u64::MAX, |c| c.0.max(0) as u64);
            (lo, hi)
        }
    }
}

/// True when two rules' absolute-amount filters overlap on at least one amount.
pub fn amounts_overlap(a: &RuleDefinition, b: &RuleDefinition) -> bool {
    let (a_lo, a_hi) = amount_interval(a);
    let (b_lo, b_hi) = amount_interval(b);
    a_lo <= b_hi && b_lo <= a_hi
}

/// Detects whether an existing active rule conflicts with a candidate rule.
///
/// Two rules conflict when they can match the same transaction (overlapping
/// description pattern, feed scope, and amount interval) AND disagree on the
/// resulting action, category account, segments, or contact.
pub fn detect_rule_conflict(existing: &RuleDefinition, candidate: &RuleDefinition) -> Option<RuleConflictReason> {
    if !existing.active || !candidate.active {
        return None;
    }
    if !patterns_overlap(&existing.description_pattern, &candidate.description_pattern) {
        return None;
    }
    if !feeds_overlap(existing.feed_account_id, candidate.feed_account_id) {
        return None;
    }
    if !amounts_overlap(existing, candidate) {
        return None;
    }

    if existing.rule_action != candidate.rule_action {
        return Some(RuleConflictReason::DifferentAction);
    }
    if existing.category_account_id != candidate.category_account_id {
        return Some(RuleConflictReason::DifferentAccount);
    }
    if canonical_segments(&existing.segments) != canonical_segments(&candidate.segments) {
        return Some(RuleConflictReason::DifferentSegments);
    }
    if let (Some(ca), Some(cb)) = (existing.contact_id, candidate.contact_id)
        && ca != cb
    {
        return Some(RuleConflictReason::DifferentContact);
    }
    None
}

/// Merges two amount match configurations so the resulting rule covers both
/// the existing rule's range and the newly derived range.
pub fn merge_amount_match(
    existing: (AmountMatch, Option<Cents>, Option<Cents>),
    incoming: (AmountMatch, Option<Cents>, Option<Cents>),
) -> (AmountMatch, Option<Cents>, Option<Cents>) {
    match (existing.0, incoming.0) {
        (AmountMatch::Any, _) | (_, AmountMatch::Any) => (AmountMatch::Any, None, None),
        _ => {
            let ex_lo = existing.1.map(|c| c.0);
            let ex_hi = match existing.0 {
                AmountMatch::Equals => existing.1.map(|c| c.0),
                _ => existing.2.map(|c| c.0),
            };
            let in_lo = incoming.1.map(|c| c.0);
            let in_hi = match incoming.0 {
                AmountMatch::Equals => incoming.1.map(|c| c.0),
                _ => incoming.2.map(|c| c.0),
            };

            let merged_lo = match (ex_lo, in_lo) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            };
            let merged_hi = match (ex_hi, in_hi) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };

            match (merged_lo, merged_hi) {
                (None, None) => (AmountMatch::Any, None, None),
                (Some(lo), Some(hi)) if lo == hi => (AmountMatch::Equals, Some(Cents(lo)), None),
                (lo, hi) => (AmountMatch::Between, lo.map(Cents), hi.map(Cents)),
            }
        }
    }
}

/// One approved transaction row used to derive a categorization rule for
/// "approve and always do this".
#[derive(Debug, Clone)]
pub struct ApprovedRowForRule<'a> {
    pub description: Option<&'a str>,
    pub amount_cents: Cents,
    pub feed_account_id: Uuid,
    pub account_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
    pub segments: &'a [LineSegmentAssignment],
}

/// Derived rule parameters computed from approved rows before optional person
/// overrides are applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedRuleFromRows {
    pub description_pattern: Option<String>,
    pub category_account_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
    pub segments: Vec<LineSegmentAssignment>,
    pub amount_match: AmountMatch,
    pub amount_value_cents: Option<Cents>,
    pub amount_max_cents: Option<Cents>,
    /// Smallest and largest absolute amount among the approved rows, even when
    /// `amount_match` is `Any` (a single row). Used to widen an existing
    /// amount-limited rule only as far as the approved rows go.
    pub observed_amount_range: Option<(Cents, Cents)>,
}

/// Errors when deriving a categorization rule from approved rows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleDerivationError {
    #[error("cannot derive a single categorization rule from rows categorized to different accounts")]
    MixedAccounts,
    #[error(
        "approved rows have no common merchant or description pattern; provide rule.description_pattern explicitly"
    )]
    CannotDerivePattern,
}

impl RuleDerivationError {
    pub const fn code(&self) -> &'static str {
        match self {
            RuleDerivationError::MixedAccounts => "mixed_accounts_in_approval",
            RuleDerivationError::CannotDerivePattern => "cannot_derive_pattern",
        }
    }
}

/// Minimum number of letters and digits in a pattern DERIVED from approved rows.
/// A person can still type a shorter pattern explicitly; derivation never
/// proposes one, because a two- or three-letter substring ("SQ", "POS") matches
/// far more than the rows that were approved.
pub const DERIVED_MIN_PATTERN_ALNUM: usize = 4;

/// Words that describe how money moved or who processed it, not who was paid.
/// A derived pattern made only of these (plus payment aggregators such as
/// PAYPAL or SQUARE, see [`merchant_mapping::AGGREGATOR_MERCHANTS`]) would match
/// unrelated merchants, so derivation refuses it and asks for an explicit pattern.
const GENERIC_PATTERN_TOKENS: &[&str] = &[
    "ACH",
    "ATM",
    "BILL",
    "CARD",
    "CHECK",
    "CHECKCARD",
    "CHK",
    "CREDIT",
    "DEBIT",
    "DEPOSIT",
    "DIRECT",
    "EFT",
    "ELECTRONIC",
    "EXTERNAL",
    "FEE",
    "INST",
    "INSTANT",
    "INTERNET",
    "MOBILE",
    "ONLINE",
    "ORIG",
    "PAY",
    "PAYMENT",
    "PMT",
    "POS",
    "PPD",
    "PURCHASE",
    "RECURRING",
    "REF",
    "SQ",
    "TRANSFER",
    "TST",
    "VISA",
    "WEB",
    "WIRE",
    "WITHDRAWAL",
    "XFER",
];

/// True when a derived pattern names something specific enough to become a rule:
/// at least [`DERIVED_MIN_PATTERN_ALNUM`] letters/digits, and at least one word
/// that is neither a generic banking word nor a payment aggregator.
pub fn is_specific_derived_pattern(pattern: &str) -> bool {
    if pattern.chars().filter(|c| c.is_alphanumeric()).count() < DERIVED_MIN_PATTERN_ALNUM {
        return false;
    }
    pattern.split_whitespace().any(|w| {
        let token: String = w
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_uppercase();
        !token.is_empty()
            && !GENERIC_PATTERN_TOKENS.contains(&token.as_str())
            && !merchant_mapping::AGGREGATOR_MERCHANTS.contains(&token.as_str())
    })
}

/// True when `pattern` is specific enough (see [`is_specific_derived_pattern`])
/// and matches every approved description case-insensitively.
fn matches_all_descriptions(pattern: &str, descriptions_lower: &[String]) -> bool {
    let pat_lower = pattern.to_lowercase();
    !pat_lower.is_empty()
        && is_specific_derived_pattern(pattern)
        && descriptions_lower.iter().all(|d| d.contains(&pat_lower))
}

fn trim_pattern_candidate(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(['-', '#', '*', ',', '.', ':', '/']).trim();
    trimmed.chars().take(MAX_PATTERN_LEN).collect()
}

/// Derives a case-insensitive literal substring pattern from one or more bank
/// transaction descriptions. Guarantees that any returned pattern passes
/// [`validate_proposal_pattern`] AND matches EVERY input description
/// case-insensitively.
pub fn derive_description_pattern(descriptions: &[&str]) -> Option<String> {
    let raw: Vec<&str> = descriptions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if raw.is_empty() {
        return None;
    }
    let raw_lower: Vec<String> = raw.iter().map(|s| s.to_lowercase()).collect();

    // 1. Try merchant normalization first.
    let normalized: Vec<String> = raw.iter().map(|d| merchant_mapping::normalize(d)).collect();
    if let Some(first_norm) = normalized.first()
        && !first_norm.is_empty()
        && normalized.iter().all(|n| n == first_norm)
    {
        let cand = trim_pattern_candidate(first_norm);
        if validate_proposal_pattern(&cand).is_ok() && matches_all_descriptions(&cand, &raw_lower) {
            return Some(cand);
        }
        // If middle suffix/punctuation stripping made the full normalized name
        // not a literal substring, try the longest word prefix of the
        // normalized name that matches every raw description.
        let words: Vec<&str> = first_norm.split_whitespace().collect();
        for len in (1..words.len()).rev() {
            let prefix = trim_pattern_candidate(&words[..len].join(" "));
            if validate_proposal_pattern(&prefix).is_ok() && matches_all_descriptions(&prefix, &raw_lower) {
                return Some(prefix);
            }
        }
    }

    // 2. Multiple descriptions with different normalized names: longest common
    //    word prefix of the normalized names that matches every raw description.
    if normalized.len() >= 2 {
        let token_lists: Vec<Vec<&str>> = normalized.iter().map(|n| n.split_whitespace().collect()).collect();
        let min_tokens = token_lists.iter().map(Vec::len).min().unwrap_or(0);
        let mut common_words: Vec<&str> = Vec::new();
        for i in 0..min_tokens {
            let w = token_lists[0][i];
            if token_lists.iter().all(|tl| tl[i] == w) {
                common_words.push(w);
            } else {
                break;
            }
        }
        for len in (1..=common_words.len()).rev() {
            let prefix = trim_pattern_candidate(&common_words[..len].join(" "));
            if validate_proposal_pattern(&prefix).is_ok() && matches_all_descriptions(&prefix, &raw_lower) {
                return Some(prefix);
            }
        }

        // Also try longest common word prefix of raw descriptions (preserving case from row 0).
        let raw_tokens: Vec<Vec<&str>> = raw.iter().map(|d| d.split_whitespace().collect()).collect();
        let min_raw = raw_tokens.iter().map(Vec::len).min().unwrap_or(0);
        let mut common_raw: Vec<&str> = Vec::new();
        for i in 0..min_raw {
            let w = raw_tokens[0][i];
            if raw_tokens.iter().all(|tl| tl[i].eq_ignore_ascii_case(w)) {
                common_raw.push(w);
            } else {
                break;
            }
        }
        for len in (1..=common_raw.len()).rev() {
            let prefix = trim_pattern_candidate(&common_raw[..len].join(" "));
            if validate_proposal_pattern(&prefix).is_ok() && matches_all_descriptions(&prefix, &raw_lower) {
                return Some(prefix);
            }
        }
    }

    // 3. Single description fallback: trimmed raw description itself.
    if raw.len() == 1 {
        let cand = trim_pattern_candidate(raw[0]);
        if validate_proposal_pattern(&cand).is_ok() && matches_all_descriptions(&cand, &raw_lower) {
            return Some(cand);
        }
    }

    None
}

/// Derives an amount match from absolute transaction amounts (`|amount_cents|`):
/// - 0 or 1 row -> `Any` (a single row does not establish an amount range)
/// - 2+ rows with identical absolute amounts -> `Equals(v)`
/// - 2+ rows with varying amounts -> `Between(min, max)`
pub fn derive_amount_match(abs_amounts: &[i64]) -> (AmountMatch, Option<Cents>, Option<Cents>) {
    if abs_amounts.len() < 2 {
        return (AmountMatch::Any, None, None);
    }
    let min = *abs_amounts.iter().min().expect("non-empty");
    let max = *abs_amounts.iter().max().expect("non-empty");
    if min < 0 || max < 0 {
        return (AmountMatch::Any, None, None);
    }
    if min == max {
        (AmountMatch::Equals, Some(Cents(min)), None)
    } else {
        (AmountMatch::Between, Some(Cents(min)), Some(Cents(max)))
    }
}

/// Computes the segment assignments common to ALL approved rows.
pub fn derive_common_segments(rows: &[&[LineSegmentAssignment]]) -> Vec<LineSegmentAssignment> {
    let Some((first, rest)) = rows.split_first() else {
        return Vec::new();
    };
    let mut common = canonical_segments(first);
    for row in rest {
        let row_canon = canonical_segments(row);
        common.retain(|seg| row_canon.contains(seg));
    }
    common
}

/// Derives pattern, account, contact, segments, and amount range from approved rows.
pub fn derive_rule_from_approved_rows(
    rows: &[ApprovedRowForRule<'_>],
) -> Result<DerivedRuleFromRows, RuleDerivationError> {
    if rows.is_empty() {
        return Ok(DerivedRuleFromRows {
            description_pattern: None,
            category_account_id: None,
            contact_id: None,
            segments: Vec::new(),
            amount_match: AmountMatch::Any,
            amount_value_cents: None,
            amount_max_cents: None,
            observed_amount_range: None,
        });
    }

    let mut account_id: Option<Uuid> = None;
    for r in rows {
        if let Some(aid) = r.account_id {
            match account_id {
                None => account_id = Some(aid),
                Some(prev) if prev != aid => return Err(RuleDerivationError::MixedAccounts),
                Some(_) => {}
            }
        }
    }

    // Contact: use when all rows that carry a contact agree on the same contact
    // AND every row carries it (or at least one row carries it and none disagree).
    let mut contact_id: Option<Uuid> = None;
    let mut contact_conflict = false;
    for r in rows {
        if let Some(cid) = r.contact_id {
            match contact_id {
                None => contact_id = Some(cid),
                Some(prev) if prev != cid => {
                    contact_conflict = true;
                    break;
                }
                Some(_) => {}
            }
        }
    }
    if contact_conflict {
        contact_id = None;
    }

    let seg_slices: Vec<&[LineSegmentAssignment]> = rows.iter().map(|r| r.segments).collect();
    let segments = derive_common_segments(&seg_slices);

    let descriptions: Vec<&str> = rows.iter().filter_map(|r| r.description).collect();
    let description_pattern = derive_description_pattern(&descriptions);

    let abs_amounts: Vec<i64> = rows.iter().filter_map(|r| r.amount_cents.0.checked_abs()).collect();
    let (amount_match, amount_value_cents, amount_max_cents) = derive_amount_match(&abs_amounts);
    let observed_amount_range = match (abs_amounts.iter().min(), abs_amounts.iter().max()) {
        (Some(&lo), Some(&hi)) => Some((Cents(lo), Cents(hi))),
        _ => None,
    };

    Ok(DerivedRuleFromRows {
        description_pattern,
        category_account_id: account_id,
        contact_id,
        segments,
        amount_match,
        amount_value_cents,
        amount_max_cents,
        observed_amount_range,
    })
}

/// Builds a default rule display name (`"{pattern} → {account_name}"` or
/// `"Ignore {pattern}"`), clamped to [`MAX_NAME_LEN`].
pub fn default_rule_name(action: RuleAction, pattern: &str, account_name: Option<&str>) -> String {
    let raw = match action {
        RuleAction::Ignore => format!("Ignore {pattern}"),
        RuleAction::Categorize => match account_name {
            Some(acct) if !acct.trim().is_empty() => format!("{pattern} \u{2192} {}", acct.trim()),
            _ => pattern.to_owned(),
        },
    };
    raw.chars().take(MAX_NAME_LEN).collect()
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
            segments: Vec::new(),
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

        // Adding segments changes the snapshot digest, and order does not matter.
        let seg_a = LineSegmentAssignment {
            segment_type_id: Uuid::from_u128(100),
            segment_id: Uuid::from_u128(101),
        };
        let seg_b = LineSegmentAssignment {
            segment_type_id: Uuid::from_u128(200),
            segment_id: Uuid::from_u128(201),
        };
        let mut with_segs_1 = base.clone();
        with_segs_1.segments = vec![seg_a, seg_b];
        let mut with_segs_2 = base.clone();
        with_segs_2.segments = vec![seg_b, seg_a];
        let h1 = build_rule_snapshot(&with_segs_1).definition_sha256;
        let h2 = build_rule_snapshot(&with_segs_2).definition_sha256;
        assert_eq!(h1, h2);
        assert_ne!(h1, s1.definition_sha256);
    }

    #[test]
    fn derive_pattern_and_amount_range_from_rows() {
        assert_eq!(
            derive_description_pattern(&["Amazon Web Services #INV-101", "Amazon Web Services #INV-202"]),
            Some("AMAZON WEB SERVICES".into())
        );
        assert_eq!(
            derive_description_pattern(&["NORTHWIND HARDWARE #101", "NORTHWIND HARDWARE #205"]),
            Some("NORTHWIND HARDWARE".into())
        );
        assert_eq!(
            derive_description_pattern(&["NORTHWIND, INC. MONTHLY"]),
            Some("NORTHWIND".into())
        );
        assert_eq!(derive_description_pattern(&["Starbucks", "Delta Airlines"]), None);

        // Never derive a pattern that only names a processor or a banking word.
        assert_eq!(
            derive_description_pattern(&["SQ *JOES COFFEE", "SQ *BLUE BAKERY"]),
            None
        );
        assert_eq!(derive_description_pattern(&["PAYPAL *ACME", "PAYPAL *GLOBEX"]), None);
        assert_eq!(
            derive_description_pattern(&["POS DEBIT ACME", "POS DEBIT GLOBEX"]),
            None
        );
        assert_eq!(derive_description_pattern(&["ACH"]), None);
        assert!(is_specific_derived_pattern("AMAZON WEB SERVICES"));
        assert!(!is_specific_derived_pattern("AMAZON"));
        assert!(!is_specific_derived_pattern("ABC"));

        // Amount range derivation
        assert_eq!(derive_amount_match(&[]), (AmountMatch::Any, None, None));
        assert_eq!(derive_amount_match(&[4900]), (AmountMatch::Any, None, None));
        assert_eq!(
            derive_amount_match(&[4900, 4900, 4900]),
            (AmountMatch::Equals, Some(Cents(4900)), None)
        );
        assert_eq!(
            derive_amount_match(&[4500, 6000, 5200]),
            (AmountMatch::Between, Some(Cents(4500)), Some(Cents(6000)))
        );
    }

    #[test]
    fn conflict_detection_catches_overlaps_and_allows_disjoint_rules() {
        let acct_a = Uuid::from_u128(10);
        let acct_b = Uuid::from_u128(20);
        let feed_a = Uuid::from_u128(1);
        let feed_b = Uuid::from_u128(2);
        let seg_1 = LineSegmentAssignment {
            segment_type_id: Uuid::from_u128(100),
            segment_id: Uuid::from_u128(101),
        };
        let seg_2 = LineSegmentAssignment {
            segment_type_id: Uuid::from_u128(100),
            segment_id: Uuid::from_u128(102),
        };

        let base = sample_rule();
        // Identical target -> no conflict
        assert_eq!(detect_rule_conflict(&base, &base), None);

        // Different account on same/overlapping pattern -> conflict
        let mut diff_acct = base.clone();
        diff_acct.category_account_id = Some(acct_b);
        assert_eq!(
            detect_rule_conflict(&base, &diff_acct),
            Some(RuleConflictReason::DifferentAccount)
        );

        // Substring overlap ("AWS" vs "AWS CLOUD") -> conflict
        let mut narrower = diff_acct.clone();
        narrower.description_pattern = "AWS CLOUD".into();
        assert_eq!(
            detect_rule_conflict(&base, &narrower),
            Some(RuleConflictReason::DifferentAccount)
        );

        // Inactive existing rule -> no conflict
        let mut inactive = base.clone();
        inactive.active = false;
        assert_eq!(detect_rule_conflict(&inactive, &diff_acct), None);

        // Disjoint feeds -> no conflict
        let mut feed_rule_a = base.clone();
        feed_rule_a.feed_account_id = Some(feed_a);
        let mut feed_rule_b = diff_acct.clone();
        feed_rule_b.feed_account_id = Some(feed_b);
        assert_eq!(detect_rule_conflict(&feed_rule_a, &feed_rule_b), None);

        // Disjoint amount ranges -> no conflict
        let mut low = base.clone();
        low.amount_match = AmountMatch::Between;
        low.amount_value_cents = Some(Cents(100));
        low.amount_max_cents = Some(Cents(5000));
        let mut high = diff_acct.clone();
        high.amount_match = AmountMatch::Between;
        high.amount_value_cents = Some(Cents(5001));
        high.amount_max_cents = Some(Cents(20_000));
        assert_eq!(detect_rule_conflict(&low, &high), None);

        // Touching amount boundary (5000 vs 5000) -> conflict
        high.amount_value_cents = Some(Cents(5000));
        assert_eq!(
            detect_rule_conflict(&low, &high),
            Some(RuleConflictReason::DifferentAccount)
        );

        // Different segments -> conflict
        let mut s1 = base.clone();
        s1.category_account_id = Some(acct_a);
        s1.segments = vec![seg_1];
        let mut s2 = s1.clone();
        s2.segments = vec![seg_2];
        assert_eq!(
            detect_rule_conflict(&s1, &s2),
            Some(RuleConflictReason::DifferentSegments)
        );
    }

    #[test]
    fn merge_amount_match_widens_ranges_cleanly() {
        assert_eq!(
            merge_amount_match(
                (AmountMatch::Equals, Some(Cents(4900)), None),
                (AmountMatch::Equals, Some(Cents(4900)), None),
            ),
            (AmountMatch::Equals, Some(Cents(4900)), None)
        );
        assert_eq!(
            merge_amount_match(
                (AmountMatch::Equals, Some(Cents(4900)), None),
                (AmountMatch::Equals, Some(Cents(5500)), None),
            ),
            (AmountMatch::Between, Some(Cents(4900)), Some(Cents(5500)))
        );
        assert_eq!(
            merge_amount_match(
                (AmountMatch::Any, None, None),
                (AmountMatch::Equals, Some(Cents(4900)), None),
            ),
            (AmountMatch::Any, None, None)
        );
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

        #[test]
        fn derived_pattern_always_matches_all_input_descriptions(
            prefix in "[A-Z]{3,12}",
            s1 in "[0-9]{1,5}",
            s2 in "[0-9]{1,5}",
        ) {
            let d1 = format!("{prefix} #{s1}");
            let d2 = format!("{prefix} #{s2}");
            let descs = [d1.as_str(), d2.as_str()];
            if let Some(pat) = derive_description_pattern(&descs) {
                prop_assert!(validate_proposal_pattern(&pat).is_ok());
                for d in descs {
                    prop_assert!(d.to_lowercase().contains(&pat.to_lowercase()));
                }
            }
        }

        #[test]
        fn derived_amount_match_always_matches_all_input_amounts(
            amounts in prop::collection::vec(1i64..1_000_000i64, 1..8),
        ) {
            let (am, val, max) = derive_amount_match(&amounts);
            prop_assert!(validate_amount_match(am, val, max).is_ok());
            let mut def = sample_rule();
            def.amount_match = am;
            def.amount_value_cents = val;
            def.amount_max_cents = max;
            let feed = Uuid::from_u128(1);
            for amt in amounts {
                let candidate = MatchCandidate {
                    description: Some("AWS"),
                    feed_account_id: feed,
                    amount_cents: Cents(-amt),
                };
                prop_assert!(matches_transaction(&def, candidate));
            }
        }
    }

    #[test]
    fn formats_rule_categorization_attribution() {
        assert_eq!(
            format_rule_categorization_attribution("Northwind Hardware", 1),
            "categorized by rule Northwind Hardware v1"
        );
        assert_eq!(
            format_rule_categorization_attribution("Cloud Hosting", 4),
            "categorized by rule Cloud Hosting v4"
        );
    }
}
