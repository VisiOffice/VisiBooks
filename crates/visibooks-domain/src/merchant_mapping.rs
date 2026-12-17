//! Pure merchant memory rules: description normalization, learning/decay/
//! switch-over state machine, auto-apply eligibility, aggregator guards, and
//! suggestion ranking + auto-prefill logic.
//!
//! No I/O, no clock, no database. Every rule here is deterministic and tested
//! without Postgres.

use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

/// Maximum length in Unicode scalar values for a stored `normalized_merchant_name`.
pub const MAX_MERCHANT_NAME_CHARS: usize = 255;

/// Minimum uses before a mapping learned without a contact becomes eligible
/// for auto-apply.
pub const CONTACTLESS_MIN_USES: i32 = 2;

/// Minimum confidence score required for auto-apply eligibility.
pub const AUTO_APPLY_MIN_CONFIDENCE: f64 = 0.9;

/// Maximum override rate allowed for auto-apply eligibility (`override / total <= 0.30`).
pub const AUTO_APPLY_MAX_OVERRIDE_RATE: f64 = 0.30;

/// Minimum uses before `high_override_rate` can flag a mapping.
pub const HIGH_OVERRIDE_MIN_USES: i32 = 3;

/// Minimum override rate (strictly greater than 15%) for `high_override_rate`.
pub const HIGH_OVERRIDE_MIN_RATE: f64 = 0.15;

/// Override ratio threshold (strictly greater than 40%) required alongside
/// [`SWITCH_OVER_MIN_OVERRIDES`] to switch a mapping to a new target.
pub const SWITCH_OVER_RATIO: f64 = 0.4;

/// Minimum override count required alongside [`SWITCH_OVER_RATIO`] to switch a
/// mapping to a new target.
pub const SWITCH_OVER_MIN_OVERRIDES: i32 = 3;

/// Maximum suggestions returned by `bank_transaction.suggest`.
pub const MAX_SUGGESTIONS: usize = 5;

/// Confidence margin over runner-up required for `auto_prefill`.
pub const MARGIN_THRESHOLD: f64 = 0.3;

/// Minimum token length (in Unicode scalar values) considered for fuzzy matching.
pub const FUZZY_MIN_TOKEN_LEN: usize = 3;

/// Base confidence for a fuzzy merchant mapping suggestion.
pub const FUZZY_CONFIDENCE: f64 = 0.5;

/// Base confidence for a categorization-rule suggestion.
pub const RULE_CONFIDENCE: f64 = 0.9;

/// Minimum `use_count` required before an aggregator merchant may auto-apply
/// or auto-prefill.
pub const AGGREGATOR_MIN_USE_COUNT: i32 = 5;

/// Payment aggregators and platforms that pass through transactions for many
/// underlying merchants. Auto-applying or auto-prefilling these requires a
/// long, consistent history (`use_count >= AGGREGATOR_MIN_USE_COUNT`).
pub const AGGREGATOR_MERCHANTS: &[&str] = &[
    "SQUARE",
    "PAYPAL",
    "STRIPE",
    "VENMO",
    "ZELLE",
    "CASHAPP",
    "AMAZON",
    "AMZN",
    "GOOGLE",
    "APPLE",
    "SHOPIFY",
    "CLOVER",
    "TOAST",
    "INTUIT",
    "QUICKBOOKS",
    "PLAID",
    "WISE",
    "TRANSFERWISE",
];

/// Business entity suffixes stripped by [`normalize`] (exact Rails list).
const BUSINESS_SUFFIXES: &[&str] = &[
    "LLC", "INC", "CORP", "CO", "LTD", "LP", "LLP", "PLC", "PLLC", "PC", "PA", "NA", "SA", "AG", "GMBH", "PTY", "NV",
    "BV", "SE",
];

const SQUARE_PROCESSOR_MARKERS: &[&str] = &["GOSQ.COM", "SQUAREUP.COM"];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MerchantMappingError {
    #[error("normalized_merchant_name cannot be blank")]
    BlankMerchantName,
    #[error("normalized_merchant_name cannot exceed {MAX_MERCHANT_NAME_CHARS} characters")]
    MerchantNameTooLong,
}

impl MerchantMappingError {
    pub fn code(&self) -> &'static str {
        match self {
            MerchantMappingError::BlankMerchantName => "blank_merchant_name",
            MerchantMappingError::MerchantNameTooLong => "merchant_name_too_long",
        }
    }

    pub fn is_input_error(&self) -> bool {
        matches!(
            self,
            MerchantMappingError::BlankMerchantName | MerchantMappingError::MerchantNameTooLong
        )
    }
}

/// Validates a caller-supplied `normalized_merchant_name` (used on manual
/// create/update commands). Trims surrounding whitespace without rewriting the
/// name itself (matching Rails `MerchantMappingsController`).
pub fn validate_merchant_name(raw: &str) -> Result<&str, MerchantMappingError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MerchantMappingError::BlankMerchantName);
    }
    if trimmed.chars().count() > MAX_MERCHANT_NAME_CHARS {
        return Err(MerchantMappingError::MerchantNameTooLong);
    }
    Ok(trimmed)
}

#[inline]
fn is_ruby_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

#[inline]
fn is_ruby_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Ruby's `\w` is ASCII-only, but its `\b` uses Unicode word characters: in
/// Rails `"LLCÉ"` keeps `LLC` because `É` is a word character. These check the
/// characters on either side of a candidate match the way `\b` does.
fn is_unicode_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || is_combining_mark(c)
}

/// Combining marks (e.g. U+0301 in a decomposed "é") are word characters for
/// Ruby's `\b`. Covers the combining-mark blocks bank exports realistically contain.
fn is_combining_mark(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

fn word_char_before(s: &str, idx: usize) -> bool {
    s[..idx].chars().next_back().is_some_and(is_unicode_word)
}

fn word_char_at(s: &str, idx: usize) -> bool {
    s[idx..].chars().next().is_some_and(is_unicode_word)
}

/// Matches Rails `/\A(?:SQ|SQUARE)\s*\*\s*/i` on an already-uppercased string.
fn strip_square_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let after_tag = if s.starts_with("SQUARE") {
        6
    } else if s.starts_with("SQ") {
        2
    } else {
        return None;
    };
    let mut i = after_tag;
    while i < bytes.len() && is_ruby_ws(bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'*' {
        i += 1;
        while i < bytes.len() && is_ruby_ws(bytes[i]) {
            i += 1;
        }
        Some(&s[i..])
    } else {
        None
    }
}

/// Matches Rails `/\b(?:GOSQ\.COM|SQUAREUP\.COM)\b/i` on an uppercased string,
/// replacing each match with `" "`.
fn replace_square_markers(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut pos = 0;

    while pos < bytes.len() {
        let left_boundary = s.is_char_boundary(pos) && !word_char_before(s, pos);
        let mut matched_len = None;
        if left_boundary {
            for marker in SQUARE_PROCESSOR_MARKERS {
                let mlen = marker.len();
                if bytes[pos..].starts_with(marker.as_bytes()) {
                    let end = pos + mlen;
                    let right_boundary = !word_char_at(s, end);
                    if right_boundary {
                        matched_len = Some(mlen);
                        break;
                    }
                }
            }
        }

        if let Some(mlen) = matched_len {
            out.push_str(&s[last..pos]);
            out.push(' ');
            pos += mlen;
            last = pos;
        } else {
            pos += 1;
        }
    }

    out.push_str(&s[last..]);
    out
}

/// Matches Rails `/\s*\*.+\z/`: strips everything from the earliest `\s*\*` on
/// the final line that has at least one non-newline character after `*`.
fn strip_star_suffix(s: &mut String) {
    let bytes = s.as_bytes();
    let tail_start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |nl| nl + 1);
    if let Some(rel_star) = bytes[tail_start..].iter().position(|&b| b == b'*') {
        let star = tail_start + rel_star;
        if star + 1 < bytes.len() {
            let mut start = star;
            while start > 0 && is_ruby_ws(bytes[start - 1]) {
                start -= 1;
            }
            s.truncate(start);
        }
    }
}

/// Matches Rails `/[\s]*#[\w-]+\z/`.
fn strip_trailing_hash_ref(s: &mut String) {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    while i > 0 && (is_ruby_word(bytes[i - 1]) || bytes[i - 1] == b'-') {
        i -= 1;
    }
    if i < bytes.len() && i > 0 && bytes[i - 1] == b'#' {
        let mut start = i - 1;
        while start > 0 && is_ruby_ws(bytes[start - 1]) {
            start -= 1;
        }
        s.truncate(start);
    }
}

/// Matches Rails `/[\s]+REF[:\s]?\w+\z/i` on an uppercased string.
fn strip_ref_prefix(s: &mut String) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_ruby_ws(bytes[i]) {
            let ws_start = i;
            while i < bytes.len() && is_ruby_ws(bytes[i]) {
                i += 1;
            }
            if bytes[i..].starts_with(b"REF") {
                let after_ref = i + 3;
                let opt_matches = after_ref < bytes.len()
                    && (bytes[after_ref] == b':' || is_ruby_ws(bytes[after_ref]))
                    && after_ref + 1 < bytes.len()
                    && bytes[after_ref + 1..].iter().all(|&b| is_ruby_word(b));
                let direct_matches = after_ref < bytes.len() && bytes[after_ref..].iter().all(|&b| is_ruby_word(b));
                if opt_matches || direct_matches {
                    s.truncate(ws_start);
                    return;
                }
            }
        } else {
            i += 1;
        }
    }
}

/// Matches Rails `/\b(LLC|INC|CORP|...|SE)\b\.?/i` on an uppercased string.
fn strip_business_suffixes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut pos = 0;

    while pos < bytes.len() {
        if is_ruby_word(bytes[pos]) {
            let word_start = pos;
            while pos < bytes.len() && is_ruby_word(bytes[pos]) {
                pos += 1;
            }
            let token = &s[word_start..pos];
            if BUSINESS_SUFFIXES.contains(&token) && !word_char_before(s, word_start) && !word_char_at(s, pos) {
                out.push_str(&s[last..word_start]);
                if pos < bytes.len() && bytes[pos] == b'.' {
                    pos += 1;
                }
                last = pos;
            }
        } else {
            pos += 1;
        }
    }

    out.push_str(&s[last..]);
    out
}

/// Normalizes a bank/card transaction description into a merchant memory key.
///
/// Matches Rails `Books::MerchantNormalizer.normalize` identically:
/// 1. Blank input returns `""`.
/// 2. Upper-cases the description.
/// 3. Strips Square processor prefixes (`SQ *`, `SQUARE *`) and, when present,
///    replaces processor URL markers (`GOSQ.COM`, `SQUAREUP.COM`) with spaces
///    so the underlying merchant name survives.
/// 4. Strips trailing `*...` reference suffixes, trailing `#REF` tokens, and
///    trailing `REF[: ]xxx` suffixes.
/// 5. Strips common business entity suffixes (`LLC`, `INC`, `CORP`, `CO`,
///    `LTD`, `LP`, `LLP`, `PLC`, `PLLC`, `PC`, `PA`, `NA`, `SA`, `AG`, `GMBH`,
///    `PTY`, `NV`, `BV`, `SE`) with optional trailing period.
/// 6. Replaces commas and periods with spaces, squeezes runs of spaces, and
///    strips leading/trailing whitespace.
pub fn normalize(description: &str) -> String {
    // ActiveSupport `blank?` treats any Unicode whitespace as blank.
    if description.chars().all(char::is_whitespace) {
        return String::new();
    }

    let upper = description.to_uppercase();
    let mut s = if let Some(after_square) = strip_square_prefix(&upper) {
        replace_square_markers(after_square)
    } else {
        upper
    };

    strip_star_suffix(&mut s);
    strip_trailing_hash_ref(&mut s);
    strip_ref_prefix(&mut s);
    let s = strip_business_suffixes(&s);

    // Replace ',' and '.' with ' ', squeeze runs of ' ', then trim whitespace.
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        let mapped = match ch {
            ',' | '.' => ' ',
            other => other,
        };
        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }
    // Ruby `strip!` removes only ASCII whitespace and NUL; a non-breaking space
    // stays part of the key, exactly as in Rails-created mappings.
    out.trim_matches(|c: char| c == '\0' || (c.is_ascii() && is_ruby_ws(c as u8)))
        .to_owned()
}

/// Convenience wrapper for optional descriptions.
pub fn normalize_opt(description: Option<&str>) -> String {
    description.map(normalize).unwrap_or_default()
}

/// True when any whitespace-delimited token in `normalized` is a known payment
/// aggregator or pass-through platform.
pub fn is_aggregator(normalized: &str) -> bool {
    normalized
        .split_whitespace()
        .any(|token| AGGREGATOR_MERCHANTS.contains(&token))
}

/// Ratio of overrides to total observations (`override_count / (use_count + override_count)`).
/// Returns `0.0` when `use_count + override_count <= 0`.
pub fn override_rate(use_count: i32, override_count: i32) -> f64 {
    let total = i64::from(use_count) + i64::from(override_count);
    if total <= 0 {
        return 0.0;
    }
    f64::from(override_count) / total as f64
}

/// Rounds an override rate to 3 decimal places for API display (matching Rails
/// `override_rate.round(3)`).
pub fn round_override_rate(rate: f64) -> f64 {
    (rate * 1000.0).round() / 1000.0
}

/// True when `override_count / (use_count + override_count) <= 0.30` using
/// exact integer cross-multiplication (`override * 10 <= total * 3`).
fn override_rate_within_auto_apply_limit(use_count: i32, override_count: i32) -> bool {
    let total = i64::from(use_count) + i64::from(override_count);
    if total <= 0 {
        return true;
    }
    i64::from(override_count) * 10 <= total * 3
}

/// True when a merchant mapping is eligible to auto-apply on pending rows:
/// - `confidence_score >= 0.9` (and finite)
/// - `default_account_id` is set
/// - has a `contact_id` OR `use_count >= 2`
/// - `override_rate <= 0.30`
/// - if the normalized name contains an aggregator token, `use_count >= 5`
pub fn is_auto_apply_eligible(
    normalized_merchant_name: &str,
    confidence_score: f64,
    default_account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    use_count: i32,
    override_count: i32,
) -> bool {
    if !confidence_score.is_finite() || confidence_score < AUTO_APPLY_MIN_CONFIDENCE {
        return false;
    }
    if default_account_id.is_none() {
        return false;
    }
    if contact_id.is_none() && use_count < CONTACTLESS_MIN_USES {
        return false;
    }
    if !override_rate_within_auto_apply_limit(use_count, override_count) {
        return false;
    }
    if is_aggregator(normalized_merchant_name) && use_count < AGGREGATOR_MIN_USE_COUNT {
        return false;
    }
    true
}

/// Flags mappings with `use_count >= 3`, `override_count > 0`, and
/// `override_rate > 0.15` (exact integer check `override * 20 > total * 3`).
pub fn is_high_override_rate(use_count: i32, override_count: i32) -> bool {
    if use_count < HIGH_OVERRIDE_MIN_USES || override_count <= 0 {
        return false;
    }
    let total = i64::from(use_count) + i64::from(override_count);
    total > 0 && i64::from(override_count) * 20 > total * 3
}

/// Pure state of a merchant mapping relevant to learning.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MappingState {
    pub contact_id: Option<Uuid>,
    pub default_account_id: Option<Uuid>,
    pub use_count: i32,
    pub override_count: i32,
    pub confidence_score: f64,
}

/// Which learning transition occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LearnAction {
    /// Brand-new mapping created from the first categorization.
    Created,
    /// Categorization agreed with the existing mapping; incremented `use_count`
    /// and filled in missing contact/account.
    Agreed,
    /// Categorization disagreed with the existing mapping; incremented
    /// `override_count` and decayed `confidence_score`.
    Overridden,
    /// Override ratio exceeded 40% with at least 3 overrides; switched mapping
    /// to the new contact/account and reset counters and confidence.
    SwitchedOver,
}

impl LearnAction {
    pub fn is_override(self) -> bool {
        matches!(self, LearnAction::Overridden | LearnAction::SwitchedOver)
    }
}

/// Result of a pure learning transition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnTransition {
    pub action: LearnAction,
    pub state: MappingState,
}

/// True when the observed `(contact_id, default_account_id)` does not conflict
/// with `existing` (unknown on either side is compatible, never a conflict).
pub fn agrees_with(existing: MappingState, contact_id: Option<Uuid>, default_account_id: Option<Uuid>) -> bool {
    let contact_conflict = match (contact_id, existing.contact_id) {
        (Some(obs), Some(cur)) => obs != cur,
        _ => false,
    };
    let account_conflict = match (default_account_id, existing.default_account_id) {
        (Some(obs), Some(cur)) => obs != cur,
        _ => false,
    };
    !contact_conflict && !account_conflict
}

/// Computes the next [`MappingState`] for one categorization observation.
///
/// Returns `None` when both `contact_id` and `default_account_id` are `None`
/// (nothing to learn — e.g. a split entry with no contact).
pub fn learn_step(
    existing: Option<MappingState>,
    contact_id: Option<Uuid>,
    default_account_id: Option<Uuid>,
) -> Option<LearnTransition> {
    if contact_id.is_none() && default_account_id.is_none() {
        return None;
    }

    let Some(cur) = existing else {
        return Some(LearnTransition {
            action: LearnAction::Created,
            state: MappingState {
                contact_id,
                default_account_id,
                use_count: 1,
                override_count: 0,
                confidence_score: 1.0,
            },
        });
    };

    if agrees_with(cur, contact_id, default_account_id) {
        return Some(LearnTransition {
            action: LearnAction::Agreed,
            state: MappingState {
                contact_id: cur.contact_id.or(contact_id),
                default_account_id: default_account_id.or(cur.default_account_id),
                use_count: cur.use_count.saturating_add(1),
                override_count: cur.override_count,
                confidence_score: cur.confidence_score,
            },
        });
    }

    let new_overrides = cur.override_count.saturating_add(1);
    let total_events = i64::from(cur.use_count) + i64::from(new_overrides);
    let ratio = if total_events > 0 {
        f64::from(new_overrides) / total_events as f64
    } else {
        1.0
    };
    let decayed_confidence = (1.0 - ratio * 2.0).max(0.0);

    // Switch over when overrides > 40% (`5 * overrides > 2 * total`) AND overrides >= 3.
    let should_switch = new_overrides >= SWITCH_OVER_MIN_OVERRIDES && i64::from(new_overrides) * 5 > total_events * 2;
    if should_switch {
        Some(LearnTransition {
            action: LearnAction::SwitchedOver,
            state: MappingState {
                contact_id,
                default_account_id,
                use_count: 1,
                override_count: 0,
                confidence_score: 1.0,
            },
        })
    } else {
        Some(LearnTransition {
            action: LearnAction::Overridden,
            state: MappingState {
                contact_id: cur.contact_id,
                default_account_id: cur.default_account_id,
                use_count: cur.use_count,
                override_count: new_overrides,
                confidence_score: decayed_confidence,
            },
        })
    }
}

/// Where a [`MerchantSuggestion`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionSource {
    Mapping,
    Rule,
    Fuzzy,
}

/// Lightweight projection of a stored mapping used by the pure suggestion engine.
#[derive(Debug, Clone, PartialEq)]
pub struct MappingCandidate {
    pub normalized_merchant_name: String,
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub default_account_id: Option<Uuid>,
    pub default_account_name: Option<String>,
    pub confidence_score: f64,
    pub use_count: i32,
}

/// One merchant suggestion returned by `bank_transaction.suggest`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MerchantSuggestion {
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub account_id: Option<Uuid>,
    pub account_name: Option<String>,
    pub source: SuggestionSource,
    pub confidence: f64,
    pub use_count: i32,
    pub receipt_context_matched: bool,
    pub receipt_context_reason: Option<String>,
}

/// The top suggestion paired with whether the UI should auto-prefill it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TopSuggestion {
    #[serde(flatten)]
    pub suggestion: MerchantSuggestion,
    pub auto_prefill: bool,
}

/// Extracts query tokens of length >= [`FUZZY_MIN_TOKEN_LEN`] (3) for fuzzy
/// merchant matching.
pub fn fuzzy_tokens(normalized: &str) -> Vec<&str> {
    normalized
        .split_whitespace()
        .filter(|t| t.chars().count() >= FUZZY_MIN_TOKEN_LEN)
        .collect()
}

/// Minimum overlapping tokens required for a fuzzy match: 2 when the query has
/// 2+ qualifying tokens, 1 for a single-token query.
pub fn min_fuzzy_overlap(query_token_count: usize) -> usize {
    if query_token_count >= 2 { 2 } else { 1 }
}

/// Counts how many `query_tokens` have a substring relationship (in either
/// direction) with at least one whitespace-delimited token in `candidate_name`.
pub fn token_overlap(query_tokens: &[&str], candidate_name: &str) -> usize {
    let candidate_tokens: Vec<&str> = candidate_name.split_whitespace().collect();
    query_tokens
        .iter()
        .filter(|t| candidate_tokens.iter().any(|c| c.contains(*t) || t.contains(*c)))
        .count()
}

/// Lightweight projection of an active categorization rule with a linked
/// contact used by the pure suggestion engine (Layer 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCandidate {
    pub description_pattern: String,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub category_account_id: Option<Uuid>,
    pub category_account_name: Option<String>,
    pub applied_count: i32,
}

/// Builds up to [`MAX_SUGGESTIONS`] Layer-2 suggestions from active
/// categorization rules that have a contact and whose `description_pattern`
/// appears in `description` (case-insensitive literal substring match).
pub fn match_rule_suggestions(description: Option<&str>, rules: &[RuleCandidate]) -> Vec<MerchantSuggestion> {
    let Some(desc) = description else {
        return Vec::new();
    };
    let desc_lower = desc.to_lowercase();
    if desc_lower.trim().is_empty() {
        return Vec::new();
    }
    rules
        .iter()
        .filter(|r| !r.description_pattern.is_empty() && desc_lower.contains(&r.description_pattern.to_lowercase()))
        .take(MAX_SUGGESTIONS)
        .map(|r| MerchantSuggestion {
            contact_id: Some(r.contact_id),
            contact_name: Some(r.contact_name.clone()),
            account_id: r.category_account_id,
            account_name: r.category_account_name.clone(),
            source: SuggestionSource::Rule,
            confidence: RULE_CONFIDENCE,
            use_count: r.applied_count.max(0),
            receipt_context_matched: false,
            receipt_context_reason: None,
        })
        .collect()
}

/// Assembles up to [`MAX_SUGGESTIONS`] (5) ranked suggestions in layer order:
/// 1. Exact merchant mapping match (confidence = mapping's `confidence_score`)
/// 2. Active categorization rules with a contact whose pattern is in the
///    description (confidence = 0.9)
/// 3. Fuzzy merchant mapping matches filtered by [`token_overlap`] (confidence = 0.5)
pub fn assemble_suggestions(
    normalized: &str,
    exact_mapping: Option<&MappingCandidate>,
    rule_suggestions: Vec<MerchantSuggestion>,
    fuzzy_candidates: &[MappingCandidate],
) -> Vec<MerchantSuggestion> {
    let mut suggestions = Vec::with_capacity(MAX_SUGGESTIONS);

    // Layer 1: Exact mapping match
    if let Some(m) = exact_mapping {
        suggestions.push(MerchantSuggestion {
            contact_id: m.contact_id,
            contact_name: m.contact_name.clone(),
            account_id: m.default_account_id,
            account_name: m.default_account_name.clone(),
            source: SuggestionSource::Mapping,
            confidence: m.confidence_score.clamp(0.0, 1.0),
            use_count: m.use_count,
            receipt_context_matched: false,
            receipt_context_reason: None,
        });
    }

    // Layer 2: Active categorization rules with a contact
    if suggestions.len() < MAX_SUGGESTIONS {
        for r in rule_suggestions {
            if suggestions.len() >= MAX_SUGGESTIONS {
                break;
            }
            suggestions.push(r);
        }
    }

    // Layer 3: Fuzzy fallback
    if suggestions.len() < MAX_SUGGESTIONS && !normalized.is_empty() {
        let tokens = fuzzy_tokens(normalized);
        if !tokens.is_empty() {
            let min_overlap = min_fuzzy_overlap(tokens.len());
            for candidate in fuzzy_candidates {
                if suggestions.len() >= MAX_SUGGESTIONS {
                    break;
                }
                if candidate.normalized_merchant_name == normalized {
                    continue;
                }
                if token_overlap(&tokens, &candidate.normalized_merchant_name) >= min_overlap {
                    suggestions.push(MerchantSuggestion {
                        contact_id: candidate.contact_id,
                        contact_name: candidate.contact_name.clone(),
                        account_id: candidate.default_account_id,
                        account_name: candidate.default_account_name.clone(),
                        source: SuggestionSource::Fuzzy,
                        confidence: FUZZY_CONFIDENCE,
                        use_count: candidate.use_count,
                        receipt_context_matched: false,
                        receipt_context_reason: None,
                    });
                }
            }
        }
    }

    suggestions.truncate(MAX_SUGGESTIONS);
    suggestions
}

/// Computes the top suggestion and whether it qualifies for `auto_prefill`:
/// - Aggregator merchants: auto-prefill only when top is an exact `mapping`
///   with `use_count >= 5`.
/// - Non-aggregators: auto-prefill when there is no runner-up, when
///   `top.confidence - runner_up.confidence >= 0.3`, or when an exact `mapping`
///   beats a non-mapping runner-up.
pub fn compute_top_suggestion(normalized: &str, suggestions: &[MerchantSuggestion]) -> Option<TopSuggestion> {
    let top = suggestions.first()?.clone();
    let runner_up = suggestions.get(1);

    let auto_prefill = if is_aggregator(normalized) {
        top.source == SuggestionSource::Mapping && top.use_count >= AGGREGATOR_MIN_USE_COUNT
    } else if let Some(second) = runner_up {
        (top.confidence - second.confidence) + 1e-12 >= MARGIN_THRESHOLD
            || (top.source == SuggestionSource::Mapping && second.source != SuggestionSource::Mapping)
    } else {
        true
    };

    Some(TopSuggestion {
        suggestion: top,
        auto_prefill,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // --- Ported from spec/services/books/merchant_normalizer_spec.rb ---

    #[test]
    fn normalizer_matches_all_rails_spec_fixtures() {
        assert_eq!(normalize("amazon web services"), "AMAZON WEB SERVICES");
        assert_eq!(normalize("Amazon Web Services #INV-9382"), "AMAZON WEB SERVICES");
        assert_eq!(normalize("UBER *TRIP ABC123"), "UBER");
        assert_eq!(
            normalize("SQ *SHAKE SHACK Beverly HillsCA"),
            "SHAKE SHACK BEVERLY HILLSCA"
        );
        assert_eq!(
            normalize("SQ *VINCENTS BOOKKEEPING gosq.com CA"),
            "VINCENTS BOOKKEEPING CA"
        );
        assert_eq!(
            normalize("SQUARE *TRIANGLE ACADEMY squareup.com TN"),
            "TRIANGLE ACADEMY TN"
        );
        assert_eq!(normalize("PAYMENT REF:12345"), "PAYMENT");
        assert_eq!(normalize("Amazon Web Services, Inc."), "AMAZON WEB SERVICES");
        assert_eq!(normalize("Acme Solutions LLC"), "ACME SOLUTIONS");
        assert_eq!(normalize("Big Corp"), "BIG");
        assert_eq!(normalize("British Co Ltd"), "BRITISH");
        assert_eq!(normalize("AMAZON   WEB    SERVICES"), "AMAZON WEB SERVICES");
        assert_eq!(normalize_opt(None), "");
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("   \t\n  "), "");
        assert_eq!(normalize("Amazon Web Services, Inc. #INV-9382"), "AMAZON WEB SERVICES");
        assert_eq!(normalize("GOOGLE, INC."), "GOOGLE");
    }

    /// Ruby `strip` and `\s` are ASCII-only, so a non-breaking space survives
    /// normalization in Rails. Expected values were produced by the Rails normalizer.
    #[test]
    fn normalizer_keeps_non_breaking_spaces_like_rails() {
        assert_eq!(normalize("\u{a0}Coffee Shop\u{a0}"), "\u{a0}COFFEE SHOP\u{a0}");
        assert_eq!(normalize("ACME\u{a0}LLC"), "ACME\u{a0}");
        assert_eq!(normalize("UBER\u{a0}*TRIP"), "UBER\u{a0}");
        assert_eq!(normalize("\u{a0}"), "");
    }

    /// Ruby `\b` treats accented letters as word characters, so a suffix glued
    /// to one is not a separate word. Expected values come from the Rails normalizer.
    #[test]
    fn suffix_boundaries_use_unicode_word_characters_like_rails() {
        assert_eq!(normalize("LLCé"), "LLCÉ");
        assert_eq!(normalize("caféCORP GmbH"), "CAFÉCORP");
        assert_eq!(normalize("SQ *gosq.comé"), "GOSQ COMÉ");
        assert_eq!(normalize("Café LLC"), "CAFÉ");
        assert_eq!(normalize("Cafe\u{301}LLC"), "CAFE\u{301}LLC");
    }

    #[test]
    fn normalizer_edge_cases_match_rails_regexes() {
        // Non-Square prefix that starts with SQ/SQUARE does not strip.
        assert_eq!(normalize("SQUARESPACE"), "SQUARESPACE");
        assert_eq!(normalize("SQUAREX *TRIP 123"), "SQUAREX");
        // Square processor URL is only stripped when a Square prefix matched.
        assert_eq!(normalize("GOSQ.COM COFFEE"), "GOSQ COM COFFEE");
        // Square prefix with a second star suffix drops after the second star.
        assert_eq!(normalize("SQ *BLUE BOTTLE *REF999"), "BLUE BOTTLE");
        // Trailing lone star without trailing chars is preserved (`\*.+\z` requires >= 1 char).
        assert_eq!(normalize("UBER *"), "UBER *");
        // Trailing lone hash without ref chars is preserved (`#[\w-]+\z` requires >= 1 char).
        assert_eq!(normalize("STORE #"), "STORE #");
        // REF prefix variants: colon, space, direct; `: ` does NOT match `[:\s]?`.
        assert_eq!(normalize("PAYMENT REF 12345"), "PAYMENT");
        assert_eq!(normalize("PAYMENT REF12345"), "PAYMENT");
        assert_eq!(normalize("PAYMENT REF: 12345"), "PAYMENT REF: 12345");
        assert_eq!(normalize("REF:12345"), "REF:12345");
        // Suffix boundaries: words containing suffix substrings are intact.
        assert_eq!(normalize("CORPORATE INCA COMPANIES"), "CORPORATE INCA COMPANIES");
        // Adjacent dot-separated suffixes both strip.
        assert_eq!(normalize("ACME CO.LTD."), "ACME");
        // All 19 business suffixes strip.
        for suffix in BUSINESS_SUFFIXES {
            assert_eq!(
                normalize(&format!("WIDGET {suffix}")),
                "WIDGET",
                "suffix {suffix} should strip"
            );
            assert_eq!(
                normalize(&format!("WIDGET {suffix}.")),
                "WIDGET",
                "suffix {suffix}. should strip"
            );
        }
    }

    // --- Ported from spec/models/books/merchant_mapping_spec.rb ---

    #[test]
    fn override_rate_matches_rails_spec() {
        assert_eq!(override_rate(0, 0), 0.0);
        assert!((override_rate(7, 3) - 0.3).abs() < 1e-12);
        assert_eq!(round_override_rate(override_rate(1, 2)), 0.667);
    }

    #[test]
    fn auto_apply_eligibility_matches_rails_spec_and_aggregator_rules() {
        let acct = Some(Uuid::nil());
        let contact = Some(Uuid::nil());

        // High confidence, default account, contact, low override rate (1/11 = 9.1%).
        assert!(is_auto_apply_eligible("MERCHANT 1", 0.95, acct, contact, 10, 1));
        // Exact boundary: confidence 0.9, override rate 3/10 = 30%.
        assert!(is_auto_apply_eligible("MERCHANT 1", 0.9, acct, contact, 7, 3));
        // Override rate exceeds 30% (4/10 = 40%).
        assert!(!is_auto_apply_eligible("MERCHANT 1", 0.95, acct, contact, 6, 4));
        // Missing default account.
        assert!(!is_auto_apply_eligible("MERCHANT 1", 0.95, None, contact, 10, 0));
        // Low confidence.
        assert!(!is_auto_apply_eligible("MERCHANT 1", 0.5, acct, contact, 10, 0));
        assert!(!is_auto_apply_eligible("MERCHANT 1", f64::NAN, acct, contact, 10, 0));
        // Contact-less needs use_count >= 2.
        assert!(!is_auto_apply_eligible("COSTCO WHSE", 1.0, acct, None, 1, 0));
        assert!(is_auto_apply_eligible("COSTCO WHSE", 1.0, acct, None, 2, 0));
        // Aggregator tokens need use_count >= 5 even with a contact.
        assert!(!is_auto_apply_eligible("AMAZON WEB SERVICES", 1.0, acct, contact, 4, 0));
        assert!(is_auto_apply_eligible("AMAZON WEB SERVICES", 1.0, acct, contact, 5, 0));
        assert!(!is_auto_apply_eligible("SQUARE", 1.0, acct, contact, 3, 0));
        assert!(is_auto_apply_eligible("PAYPAL", 1.0, acct, contact, 5, 0));
    }

    #[test]
    fn high_override_rate_matches_rails_rules() {
        // Needs use_count >= 3.
        assert!(!is_high_override_rate(2, 1));
        assert!(!is_high_override_rate(0, 5));
        // Needs override_count > 0.
        assert!(!is_high_override_rate(10, 0));
        // Exactly 15% (3/20) is NOT > 15%.
        assert!(!is_high_override_rate(17, 3));
        // Strictly above 15% (3/19 = 15.79% and 1/4 = 25%).
        assert!(is_high_override_rate(16, 3));
        assert!(is_high_override_rate(3, 1));
    }

    // --- Ported from spec/services/books/transaction_categorizer_spec.rb ---

    #[test]
    fn learning_new_agreement_override_decay_and_switchover() {
        let c1 = Uuid::from_u128(1);
        let c2 = Uuid::from_u128(2);
        let a1 = Uuid::from_u128(10);
        let a2 = Uuid::from_u128(20);

        // Nothing to learn when both contact and account are None.
        assert_eq!(learn_step(None, None, None), None);

        // New mapping.
        let t = learn_step(None, Some(c1), Some(a1)).unwrap();
        assert_eq!(t.action, LearnAction::Created);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.default_account_id, Some(a1));
        assert_eq!(t.state.use_count, 1);
        assert_eq!(t.state.override_count, 0);
        assert_eq!(t.state.confidence_score, 1.0);

        // Agreement increments use_count and fills missing contact/account.
        let contactless = MappingState {
            contact_id: None,
            default_account_id: Some(a1),
            use_count: 1,
            override_count: 0,
            confidence_score: 1.0,
        };
        let t = learn_step(Some(contactless), Some(c1), Some(a1)).unwrap();
        assert_eq!(t.action, LearnAction::Agreed);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.default_account_id, Some(a1));
        assert_eq!(t.state.use_count, 2);
        assert_eq!(t.state.override_count, 0);

        // Split categorization (account = None) with same contact agrees and preserves default_account_id.
        let t = learn_step(Some(t.state), Some(c1), None).unwrap();
        assert_eq!(t.action, LearnAction::Agreed);
        assert_eq!(t.state.default_account_id, Some(a1));
        assert_eq!(t.state.use_count, 3);

        // Contact-less different account is an override.
        let contactless2 = MappingState {
            contact_id: None,
            default_account_id: Some(a1),
            use_count: 2,
            override_count: 0,
            confidence_score: 1.0,
        };
        let t = learn_step(Some(contactless2), None, Some(a2)).unwrap();
        assert_eq!(t.action, LearnAction::Overridden);
        assert_eq!(t.state.default_account_id, Some(a1));
        assert_eq!(t.state.override_count, 1);
        // 1 / 3 => 1 - 2/3 = 1/3
        assert!((t.state.confidence_score - (1.0 / 3.0)).abs() < 1e-12);

        // High-use mapping: 20 uses + 1 override -> ratio 1/21 -> confidence ~0.9047, no switch.
        let high_use = MappingState {
            contact_id: Some(c1),
            default_account_id: Some(a1),
            use_count: 20,
            override_count: 0,
            confidence_score: 1.0,
        };
        let t = learn_step(Some(high_use), Some(c2), Some(a1)).unwrap();
        assert_eq!(t.action, LearnAction::Overridden);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.override_count, 1);
        assert!(t.state.confidence_score > 0.8);

        // 18 uses + 2 overrides -> 3rd override gives ratio 3/21 (~0.14 <= 0.4) -> no switch.
        let high_use_2 = MappingState {
            contact_id: Some(c1),
            default_account_id: Some(a1),
            use_count: 18,
            override_count: 2,
            confidence_score: 1.0,
        };
        let t = learn_step(Some(high_use_2), Some(c2), Some(a1)).unwrap();
        assert_eq!(t.action, LearnAction::Overridden);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.override_count, 3);

        // 3 uses + 2 overrides -> 3rd override gives ratio 3/6 = 0.5 > 0.4 -> switches and resets!
        let low_use_2 = MappingState {
            contact_id: Some(c1),
            default_account_id: Some(a1),
            use_count: 3,
            override_count: 2,
            confidence_score: 0.4,
        };
        let t = learn_step(Some(low_use_2), Some(c2), Some(a2)).unwrap();
        assert_eq!(t.action, LearnAction::SwitchedOver);
        assert_eq!(t.state.contact_id, Some(c2));
        assert_eq!(t.state.default_account_id, Some(a2));
        assert_eq!(t.state.confidence_score, 1.0);
        assert_eq!(t.state.use_count, 1);
        assert_eq!(t.state.override_count, 0);

        // Exact boundary 0.4 (6 uses + 3 overrides -> 4/10 = 0.4, NOT > 0.4) -> does NOT switch.
        let boundary = MappingState {
            contact_id: Some(c1),
            default_account_id: Some(a1),
            use_count: 6,
            override_count: 3,
            confidence_score: 0.4,
        };
        let t = learn_step(Some(boundary), Some(c2), Some(a2)).unwrap();
        assert_eq!(t.action, LearnAction::Overridden);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.override_count, 4);
        assert!((t.state.confidence_score - 0.2).abs() < 1e-12);

        // Fewer than 3 overrides does NOT switch even when ratio > 0.4 (1 use + 1 override -> 2/3 = 0.67, confidence clamps at 0.0).
        let young = MappingState {
            contact_id: Some(c1),
            default_account_id: Some(a1),
            use_count: 1,
            override_count: 1,
            confidence_score: 0.0,
        };
        let t = learn_step(Some(young), Some(c2), Some(a2)).unwrap();
        assert_eq!(t.action, LearnAction::Overridden);
        assert_eq!(t.state.contact_id, Some(c1));
        assert_eq!(t.state.override_count, 2);
        assert_eq!(t.state.confidence_score, 0.0);
    }

    // --- Ported from spec/services/books/merchant_suggester_spec.rb ---

    #[test]
    fn suggester_exact_rule_fuzzy_and_prefill_rules() {
        let c1 = Uuid::from_u128(1);
        let c2 = Uuid::from_u128(2);
        let a1 = Uuid::from_u128(10);

        let exact_aws = MappingCandidate {
            normalized_merchant_name: "AMAZON WEB SERVICES".into(),
            contact_id: Some(c1),
            contact_name: Some("AWS".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud Hosting".into()),
            confidence_score: 1.0,
            use_count: 10,
        };

        // Single exact mapping -> auto_prefill true (even for AMAZON since use_count == 10 >= 5).
        let suggestions = assemble_suggestions("AMAZON WEB SERVICES", Some(&exact_aws), vec![], &[]);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].source, SuggestionSource::Mapping);
        let top = compute_top_suggestion("AMAZON WEB SERVICES", &suggestions).unwrap();
        assert!(top.auto_prefill);

        // Mapping beats rule (even when confidence diff < 0.3).
        let rule_sugg = MerchantSuggestion {
            contact_id: Some(c2),
            contact_name: Some("AWS Rule".into()),
            account_id: Some(a1),
            account_name: Some("Cloud Hosting".into()),
            source: SuggestionSource::Rule,
            confidence: RULE_CONFIDENCE,
            use_count: 0,
            receipt_context_matched: false,
            receipt_context_reason: None,
        };
        let non_agg_exact = MappingCandidate {
            normalized_merchant_name: "ACME HOSTING".into(),
            ..exact_aws.clone()
        };
        let suggestions = assemble_suggestions("ACME HOSTING", Some(&non_agg_exact), vec![rule_sugg.clone()], &[]);
        assert_eq!(suggestions[0].source, SuggestionSource::Mapping);
        assert_eq!(suggestions[1].source, SuggestionSource::Rule);
        let top = compute_top_suggestion("ACME HOSTING", &suggestions).unwrap();
        assert!(top.auto_prefill);

        // Rule (0.9) vs fuzzy (0.5): margin 0.4 >= 0.3 -> auto_prefill true.
        let fuzzy_cand = MappingCandidate {
            normalized_merchant_name: "CLOUD HOSTING SERVICES".into(),
            contact_id: Some(c1),
            contact_name: Some("Fuzzy".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud Hosting".into()),
            confidence_score: 1.0,
            use_count: 3,
        };
        let suggestions = assemble_suggestions("CLOUD HOSTING PAYMENT", None, vec![rule_sugg.clone()], &[fuzzy_cand]);
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].source, SuggestionSource::Rule);
        assert_eq!(suggestions[1].source, SuggestionSource::Fuzzy);
        let top = compute_top_suggestion("CLOUD HOSTING PAYMENT", &suggestions).unwrap();
        assert!(top.auto_prefill);

        // Two fuzzy matches at same confidence -> margin 0 -> auto_prefill false.
        let f1 = MappingCandidate {
            normalized_merchant_name: "CLOUD SERVICE ALPHA".into(),
            contact_id: Some(c1),
            contact_name: Some("A".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud".into()),
            confidence_score: 1.0,
            use_count: 5,
        };
        let f2 = MappingCandidate {
            normalized_merchant_name: "CLOUD SERVICE BETA".into(),
            contact_id: Some(c2),
            contact_name: Some("B".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud".into()),
            confidence_score: 1.0,
            use_count: 3,
        };
        let suggestions = assemble_suggestions("CLOUD SERVICE GAMMA", None, vec![], &[f1, f2]);
        assert_eq!(suggestions.len(), 2);
        let top = compute_top_suggestion("CLOUD SERVICE GAMMA", &suggestions).unwrap();
        assert!(!top.auto_prefill);

        // Fuzzy 2-token overlap requirement on multi-token query.
        let prime = MappingCandidate {
            normalized_merchant_name: "AMAZON PRIME".into(),
            contact_id: Some(c1),
            contact_name: Some("AWS".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud".into()),
            confidence_score: 1.0,
            use_count: 5,
        };
        assert!(assemble_suggestions("AMAZON MARKETPLACE", None, vec![], std::slice::from_ref(&prime)).is_empty());
        assert_eq!(assemble_suggestions("AMAZON", None, vec![], &[prime]).len(), 1);

        // Aggregator with low use_count mapping -> auto_prefill false.
        let sq = MappingCandidate {
            normalized_merchant_name: "SQUARE".into(),
            contact_id: Some(c1),
            contact_name: Some("Vendor".into()),
            default_account_id: Some(a1),
            default_account_name: Some("Cloud".into()),
            confidence_score: 1.0,
            use_count: 3,
        };
        let suggestions = assemble_suggestions("SQUARE", Some(&sq), vec![], &[]);
        let top = compute_top_suggestion("SQUARE", &suggestions).unwrap();
        assert!(!top.auto_prefill);

        // Aggregator with rule match only -> auto_prefill false.
        let suggestions = assemble_suggestions("AMAZON MARKETPLACE", None, vec![rule_sugg], &[]);
        let top = compute_top_suggestion("AMAZON MARKETPLACE", &suggestions).unwrap();
        assert!(!top.auto_prefill);

        // No matches -> None.
        assert_eq!(compute_top_suggestion("UNKNOWN", &[]), None);
    }

    #[test]
    fn match_rule_suggestions_matches_case_insensitively_and_caps_at_max() {
        let c1 = Uuid::from_u128(101);
        let a1 = Uuid::from_u128(201);
        let rules: Vec<RuleCandidate> = (0..7)
            .map(|i| RuleCandidate {
                description_pattern: if i == 0 {
                    "blue_bottle 50%".into()
                } else {
                    "blue".into()
                },
                contact_id: c1,
                contact_name: format!("Vendor {i}"),
                category_account_id: Some(a1),
                category_account_name: Some("Coffee".into()),
                applied_count: 10 - i,
            })
            .collect();

        // Literal substring match (wildcards `%` and `_` are literal, not SQL LIKE).
        let literal = match_rule_suggestions(Some("BLUE_BOTTLE 50% CAFE"), &rules);
        assert_eq!(literal.len(), MAX_SUGGESTIONS);
        assert_eq!(literal[0].source, SuggestionSource::Rule);
        assert_eq!(literal[0].confidence, RULE_CONFIDENCE);
        assert_eq!(literal[0].contact_id, Some(c1));
        assert_eq!(literal[0].contact_name.as_deref(), Some("Vendor 0"));
        assert_eq!(literal[0].account_id, Some(a1));
        assert_eq!(literal[0].use_count, 10);

        // `BLUEXBOTTLE 500` does not match `"blue_bottle 50%"`, only `"blue"`.
        let non_wild = match_rule_suggestions(Some("BLUEXBOTTLE 500"), &rules);
        assert_eq!(non_wild.len(), MAX_SUGGESTIONS);
        assert_eq!(non_wild[0].contact_name.as_deref(), Some("Vendor 1"));

        // Blank or missing description yields empty.
        assert!(match_rule_suggestions(None, &rules).is_empty());
        assert!(match_rule_suggestions(Some("   "), &rules).is_empty());
    }

    proptest! {
        #[test]
        fn normalize_is_trimmed_has_no_double_spaces_and_no_commas_or_periods(raw in ".*") {
            let out = normalize(&raw);
            // Trimmed the way Ruby's `strip` trims (ASCII whitespace and NUL), as
            // Rails does; Unicode spaces such as U+0085 or U+00A0 are kept.
            let ruby_trimmed = out.trim_matches(|c: char| c == '\0' || (c.is_ascii() && is_ruby_ws(c as u8)));
            prop_assert_eq!(ruby_trimmed, out.as_str());
            prop_assert!(!out.contains("  "));
            prop_assert!(!out.contains(','));
            prop_assert!(!out.contains('.'));
        }

        #[test]
        fn learning_confidence_stays_bounded_in_unit_interval(
            use_count in 0i32..1000,
            override_count in 0i32..1000,
            same_contact in any::<bool>(),
            same_account in any::<bool>(),
        ) {
            let c1 = Uuid::from_u128(1);
            let c2 = Uuid::from_u128(2);
            let a1 = Uuid::from_u128(10);
            let a2 = Uuid::from_u128(20);
            let existing = MappingState {
                contact_id: Some(c1),
                default_account_id: Some(a1),
                use_count,
                override_count,
                confidence_score: 1.0,
            };
            let obs_c = if same_contact { Some(c1) } else { Some(c2) };
            let obs_a = if same_account { Some(a1) } else { Some(a2) };
            let t = learn_step(Some(existing), obs_c, obs_a).unwrap();
            prop_assert!(t.state.confidence_score.is_finite());
            prop_assert!((0.0..=1.0).contains(&t.state.confidence_score));
            prop_assert!(t.state.use_count >= 0);
            prop_assert!(t.state.override_count >= 0);
        }
    }
}
