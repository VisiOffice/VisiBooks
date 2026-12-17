//! Business context: pure validation, enums, limits, and resource types for
//! `ask_owner`, owner decisions, and reusable entity memory (issue #114).
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const CONTEXT_KEY_MIN: usize = 2;
pub const CONTEXT_KEY_MAX: usize = 120;
pub const TITLE_MAX: usize = 120;
pub const QUESTION_MIN: usize = 5;
pub const QUESTION_MAX: usize = 1000;
pub const WHY_IT_MATTERS_MIN: usize = 5;
pub const WHY_IT_MATTERS_MAX: usize = 2000;
pub const SOURCE_NOTE_MIN: usize = 5;
pub const SOURCE_NOTE_MAX: usize = 1000;
pub const OPTIONS_MAX: usize = 6;
pub const RESOURCES_MAX: usize = 20;
pub const CLIENT_MAX: usize = 64;
pub const LIST_DEFAULT_LIMIT: i64 = 200;
pub const LIST_MAX_LIMIT: i64 = 200;
pub const GET_CONTEXT_DEFAULT_LIMIT: i64 = 50;
pub const GET_CONTEXT_MAX_LIMIT: i64 = 200;

/// Lifecycle state of a business context entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusinessContextStatus {
    Pending,
    Answered,
    Dismissed,
    Superseded,
}

impl BusinessContextStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BusinessContextStatus::Pending => "pending",
            BusinessContextStatus::Answered => "answered",
            BusinessContextStatus::Dismissed => "dismissed",
            BusinessContextStatus::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => BusinessContextStatus::Pending,
            "answered" => BusinessContextStatus::Answered,
            "dismissed" => BusinessContextStatus::Dismissed,
            "superseded" => BusinessContextStatus::Superseded,
            _ => return None,
        })
    }

    pub fn is_pending(self) -> bool {
        self == BusinessContextStatus::Pending
    }
}

impl fmt::Display for BusinessContextStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BusinessContextStatus {
    type Err = BusinessContextParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| BusinessContextParseError {
            kind: "business_context_status",
            value: s.to_owned(),
        })
    }
}

/// Whether an answer applies only once or becomes reusable entity-wide memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Once,
    Entity,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::Once => "once",
            MemoryScope::Entity => "entity",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "once" => MemoryScope::Once,
            "entity" => MemoryScope::Entity,
            _ => return None,
        })
    }
}

impl fmt::Display for MemoryScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemoryScope {
    type Err = BusinessContextParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| BusinessContextParseError {
            kind: "memory_scope",
            value: s.to_owned(),
        })
    }
}

/// Provenance of an answer: entered/confirmed directly by a person in VisiBooks
/// (`owner_review`) vs reported by an agent from an outside conversation
/// (`agent_reported`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerSource {
    OwnerReview,
    AgentReported,
}

impl AnswerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            AnswerSource::OwnerReview => "owner_review",
            AnswerSource::AgentReported => "agent_reported",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "owner_review" => AnswerSource::OwnerReview,
            "agent_reported" => AnswerSource::AgentReported,
            _ => return None,
        })
    }
}

impl fmt::Display for AnswerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AnswerSource {
    type Err = BusinessContextParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| BusinessContextParseError {
            kind: "answer_source",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} '{value}'")]
pub struct BusinessContextParseError {
    pub kind: &'static str,
    pub value: String,
}

/// Identifier of a referenced resource: UUID/string in VisiBooks or integer
/// from legacy Rails callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResourceId {
    String(String),
    Integer(i64),
}

/// One resource reference attached to a business context entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextResource {
    #[serde(rename = "type")]
    pub resource_type: String,
    pub id: ResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusinessContextError {
    #[error(
        "context_key must be {CONTEXT_KEY_MIN}..={CONTEXT_KEY_MAX} characters and use lowercase letters, numbers, colons, underscores, or hyphens starting with a letter or number"
    )]
    InvalidContextKey,

    #[error("title must be at most {TITLE_MAX} characters (got {actual})")]
    InvalidTitle { actual: usize },

    #[error("question must be between {QUESTION_MIN} and {QUESTION_MAX} characters (got {actual})")]
    InvalidQuestion { actual: usize },

    #[error(
        "why_it_matters must explain which accounting treatment depends on the answer (at least {WHY_IT_MATTERS_MIN} characters)"
    )]
    WhyRequired,

    #[error("why_it_matters must be at most {WHY_IT_MATTERS_MAX} characters (got {actual})")]
    InvalidWhyItMatters { actual: usize },

    #[error(
        "source_note must say where or when the owner supplied this answer (at least {SOURCE_NOTE_MIN} characters)"
    )]
    SourceRequired,

    #[error("source_note must be at most {SOURCE_NOTE_MAX} characters (got {actual})")]
    InvalidSourceNote { actual: usize },

    #[error("answer is required")]
    AnswerRequired,

    #[error("options may contain at most {OPTIONS_MAX} choices (got {actual})")]
    TooManyOptions { actual: usize },

    #[error("option at position {index} cannot be blank")]
    BlankOption { index: usize },

    #[error("resources may contain at most {RESOURCES_MAX} items (got {actual})")]
    TooManyResources { actual: usize },

    #[error("resource at position {index} must have a non-empty type and id")]
    InvalidResource { index: usize },

    #[error("memory_scope must be once or entity")]
    InvalidMemoryScope,

    #[error("status must be pending, answered, dismissed, or superseded")]
    InvalidStatus,

    #[error("client must be at most {CLIENT_MAX} characters (got {actual})")]
    InvalidClient { actual: usize },

    #[error("business context is already {status}")]
    NotPending { status: BusinessContextStatus },
}

impl BusinessContextError {
    pub fn code(&self) -> &'static str {
        match self {
            BusinessContextError::InvalidContextKey => "invalid_context_key",
            BusinessContextError::InvalidTitle { .. } => "invalid_title",
            BusinessContextError::InvalidQuestion { .. } => "invalid_question",
            BusinessContextError::WhyRequired => "WHY_REQUIRED",
            BusinessContextError::InvalidWhyItMatters { .. } => "invalid_why_it_matters",
            BusinessContextError::SourceRequired => "SOURCE_REQUIRED",
            BusinessContextError::InvalidSourceNote { .. } => "invalid_source_note",
            BusinessContextError::AnswerRequired => "ANSWER_REQUIRED",
            BusinessContextError::TooManyOptions { .. } => "too_many_options",
            BusinessContextError::BlankOption { .. } => "invalid_option",
            BusinessContextError::TooManyResources { .. } => "too_many_resources",
            BusinessContextError::InvalidResource { .. } => "invalid_resource",
            BusinessContextError::InvalidMemoryScope => "invalid_memory_scope",
            BusinessContextError::InvalidStatus => "invalid_status",
            BusinessContextError::InvalidClient { .. } => "invalid_client",
            BusinessContextError::NotPending { .. } => "business_context_not_pending",
        }
    }
}

/// Trims, lowercases, and validates `context_key`:
/// `2..=120` chars matching `^[a-z0-9][a-z0-9:_-]*$`.
pub fn validate_context_key(raw: &str) -> Result<String, BusinessContextError> {
    let key = raw.trim().to_ascii_lowercase();
    let len = key.len();
    if !(CONTEXT_KEY_MIN..=CONTEXT_KEY_MAX).contains(&len) {
        return Err(BusinessContextError::InvalidContextKey);
    }
    let mut bytes = key.bytes();
    let first = bytes.next().ok_or(BusinessContextError::InvalidContextKey)?;
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(BusinessContextError::InvalidContextKey);
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b':' | b'_' | b'-')) {
        return Err(BusinessContextError::InvalidContextKey);
    }
    Ok(key)
}

/// Collapses runs of whitespace and validates an optional title (`<= 120` chars).
/// Blank input normalizes to `None`.
pub fn validate_title(raw: Option<&str>) -> Result<Option<String>, BusinessContextError> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let squished: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if squished.is_empty() {
        return Ok(None);
    }
    let len = squished.chars().count();
    if len > TITLE_MAX {
        return Err(BusinessContextError::InvalidTitle { actual: len });
    }
    Ok(Some(squished))
}

/// Trims and validates `question` (`5..=1000` characters).
pub fn validate_question(raw: &str) -> Result<String, BusinessContextError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if !(QUESTION_MIN..=QUESTION_MAX).contains(&len) {
        return Err(BusinessContextError::InvalidQuestion { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Trims and validates `why_it_matters`.
/// When `required` is true (e.g. `ask`), requires at least 5 characters (else
/// `WHY_REQUIRED`). Always enforces `<= 2000` characters. Blank optional values
/// normalize to `None`.
pub fn validate_why_it_matters(raw: Option<&str>, required: bool) -> Result<Option<String>, BusinessContextError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    let len = trimmed.chars().count();
    if required && len < WHY_IT_MATTERS_MIN {
        return Err(BusinessContextError::WhyRequired);
    }
    if len > WHY_IT_MATTERS_MAX {
        return Err(BusinessContextError::InvalidWhyItMatters { actual: len });
    }
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

/// Trims and validates `source_note`.
/// When `required` is true (e.g. `record_decision`), requires at least 5
/// characters (else `SOURCE_REQUIRED`). Always enforces `<= 1000` characters.
/// Blank optional values normalize to `None`.
pub fn validate_source_note(raw: Option<&str>, required: bool) -> Result<Option<String>, BusinessContextError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    let len = trimmed.chars().count();
    if required && len < SOURCE_NOTE_MIN {
        return Err(BusinessContextError::SourceRequired);
    }
    if len > SOURCE_NOTE_MAX {
        return Err(BusinessContextError::InvalidSourceNote { actual: len });
    }
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

/// Trims and validates a required `answer` (non-blank).
pub fn validate_answer(raw: &str) -> Result<String, BusinessContextError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BusinessContextError::AnswerRequired);
    }
    Ok(trimmed.to_owned())
}

/// Validates and trims `options` (at most 6 non-blank entries).
pub fn validate_options(raw: &[String]) -> Result<Vec<String>, BusinessContextError> {
    if raw.len() > OPTIONS_MAX {
        return Err(BusinessContextError::TooManyOptions { actual: raw.len() });
    }
    let mut out = Vec::with_capacity(raw.len());
    for (idx, item) in raw.iter().enumerate() {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return Err(BusinessContextError::BlankOption { index: idx + 1 });
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

/// Validates and normalizes `resources` (at most 20 items, each with non-empty
/// `type` and `id`, and optional trimmed `label`).
pub fn validate_resources(raw: &[ContextResource]) -> Result<Vec<ContextResource>, BusinessContextError> {
    if raw.len() > RESOURCES_MAX {
        return Err(BusinessContextError::TooManyResources { actual: raw.len() });
    }
    let mut out = Vec::with_capacity(raw.len());
    for (idx, item) in raw.iter().enumerate() {
        let resource_type = item.resource_type.trim();
        if resource_type.is_empty() {
            return Err(BusinessContextError::InvalidResource { index: idx + 1 });
        }
        let id = match &item.id {
            ResourceId::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    return Err(BusinessContextError::InvalidResource { index: idx + 1 });
                }
                ResourceId::String(t.to_owned())
            }
            ResourceId::Integer(n) => ResourceId::Integer(*n),
        };
        let label = item
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(ContextResource {
            resource_type: resource_type.to_owned(),
            id,
            label,
        });
    }
    Ok(out)
}

/// Parses an optional `memory_scope`, returning `default` when absent or blank.
pub fn parse_memory_scope(raw: Option<&str>, default: MemoryScope) -> Result<MemoryScope, BusinessContextError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default);
    };
    MemoryScope::parse(text).ok_or(BusinessContextError::InvalidMemoryScope)
}

/// Parses an optional `status` filter.
pub fn parse_optional_status(raw: Option<&str>) -> Result<Option<BusinessContextStatus>, BusinessContextError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    BusinessContextStatus::parse(text)
        .map(Some)
        .ok_or(BusinessContextError::InvalidStatus)
}

/// Normalizes an optional client label for `business_context.create`,
/// defaulting to `"desktop"` when absent or blank.
pub fn validate_client(raw: Option<&str>) -> Result<String, BusinessContextError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("desktop".to_owned());
    };
    let len = text.chars().count();
    if len > CLIENT_MAX {
        return Err(BusinessContextError::InvalidClient { actual: len });
    }
    Ok(text.to_owned())
}

/// Builds the default `source_note` for a person-confirmed ruling created via
/// `business_context.create`, clamped to [`SOURCE_NOTE_MAX`] characters.
pub fn default_person_source_note(person_name: &str, client: &str) -> String {
    let actor = person_name.trim();
    let actor = if actor.is_empty() { "owner" } else { actor };
    let note = format!("Confirmed by {actor} in the VisiBooks {client} assistant");
    note.chars().take(SOURCE_NOTE_MAX).collect()
}

/// Ensures a business context row is `pending` before answering or dismissing.
pub fn ensure_pending(status: BusinessContextStatus) -> Result<(), BusinessContextError> {
    if status.is_pending() {
        Ok(())
    } else {
        Err(BusinessContextError::NotPending { status })
    }
}

/// Escapes `%`, `_`, and `\` for SQL `ILIKE ... ESCAPE '\'`.
pub fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('%');
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('%');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn context_key_validation_enforces_format_and_bounds() {
        assert_eq!(
            validate_context_key("  Merchant:Home-Depot_Purpose  ").unwrap(),
            "merchant:home-depot_purpose"
        );
        assert_eq!(validate_context_key("ab").unwrap(), "ab");
        assert_eq!(validate_context_key("0a").unwrap(), "0a");
        assert_eq!(
            validate_context_key(&"a".repeat(CONTEXT_KEY_MAX)).unwrap().len(),
            CONTEXT_KEY_MAX
        );

        for bad in [
            "",
            "a",
            "-abc",
            "_abc",
            ":abc",
            "has space",
            "has.dot",
            "has/slash",
            "café",
            &"a".repeat(CONTEXT_KEY_MAX + 1),
        ] {
            let err = validate_context_key(bad).unwrap_err();
            assert_eq!(err.code(), "invalid_context_key", "expected failure for {bad:?}");
        }
    }

    #[test]
    fn title_validation_enforces_max_and_squishes() {
        assert_eq!(validate_title(None).unwrap(), None);
        assert_eq!(validate_title(Some("   \t\n ")).unwrap(), None);
        assert_eq!(
            validate_title(Some("  Home   Depot  repair? ")).unwrap(),
            Some("Home Depot repair?".into())
        );
        assert_eq!(
            validate_title(Some(&"x".repeat(TITLE_MAX))).unwrap().unwrap().len(),
            TITLE_MAX
        );
        let err = validate_title(Some(&"x".repeat(TITLE_MAX + 1))).unwrap_err();
        assert_eq!(err.code(), "invalid_title");
    }

    #[test]
    fn question_validation_enforces_bounds() {
        assert_eq!(validate_question("1234").unwrap_err().code(), "invalid_question");
        assert_eq!(validate_question("  1234  ").unwrap_err().code(), "invalid_question");
        assert_eq!(validate_question("  12345  ").unwrap(), "12345");
        assert_eq!(
            validate_question(&"q".repeat(QUESTION_MAX)).unwrap().len(),
            QUESTION_MAX
        );
        assert_eq!(
            validate_question(&"q".repeat(QUESTION_MAX + 1)).unwrap_err().code(),
            "invalid_question"
        );
    }

    #[test]
    fn why_it_matters_enforces_required_and_max() {
        assert_eq!(validate_why_it_matters(None, true).unwrap_err().code(), "WHY_REQUIRED");
        assert_eq!(
            validate_why_it_matters(Some("  1234  "), true).unwrap_err().code(),
            "WHY_REQUIRED"
        );
        assert_eq!(
            validate_why_it_matters(Some("  12345  "), true).unwrap(),
            Some("12345".into())
        );
        assert_eq!(validate_why_it_matters(None, false).unwrap(), None);
        assert_eq!(validate_why_it_matters(Some("   "), false).unwrap(), None);
        assert_eq!(validate_why_it_matters(Some("hi"), false).unwrap(), Some("hi".into()));
        assert_eq!(
            validate_why_it_matters(Some(&"w".repeat(WHY_IT_MATTERS_MAX)), true)
                .unwrap()
                .unwrap()
                .len(),
            WHY_IT_MATTERS_MAX
        );
        assert_eq!(
            validate_why_it_matters(Some(&"w".repeat(WHY_IT_MATTERS_MAX + 1)), false)
                .unwrap_err()
                .code(),
            "invalid_why_it_matters"
        );
    }

    #[test]
    fn source_note_enforces_required_and_max() {
        assert_eq!(validate_source_note(None, true).unwrap_err().code(), "SOURCE_REQUIRED");
        assert_eq!(
            validate_source_note(Some("chat"), true).unwrap_err().code(),
            "SOURCE_REQUIRED"
        );
        assert_eq!(
            validate_source_note(Some("Owner chat 2026-08-24"), true).unwrap(),
            Some("Owner chat 2026-08-24".into())
        );
        assert_eq!(validate_source_note(None, false).unwrap(), None);
        assert_eq!(
            validate_source_note(Some(&"s".repeat(SOURCE_NOTE_MAX)), true)
                .unwrap()
                .unwrap()
                .len(),
            SOURCE_NOTE_MAX
        );
        assert_eq!(
            validate_source_note(Some(&"s".repeat(SOURCE_NOTE_MAX + 1)), false)
                .unwrap_err()
                .code(),
            "invalid_source_note"
        );
    }

    #[test]
    fn answer_options_and_resources_enforce_bounds() {
        assert_eq!(validate_answer("   ").unwrap_err().code(), "ANSWER_REQUIRED");
        assert_eq!(validate_answer("  Yes ").unwrap(), "Yes");

        let six: Vec<String> = (1..=OPTIONS_MAX).map(|i| format!("Option {i}")).collect();
        assert_eq!(validate_options(&six).unwrap().len(), OPTIONS_MAX);
        let seven: Vec<String> = (1..=OPTIONS_MAX + 1).map(|i| format!("Option {i}")).collect();
        assert_eq!(validate_options(&seven).unwrap_err().code(), "too_many_options");
        assert_eq!(
            validate_options(&["Good".into(), "   ".into()]).unwrap_err().code(),
            "invalid_option"
        );

        let twenty: Vec<ContextResource> = (1..=RESOURCES_MAX)
            .map(|i| ContextResource {
                resource_type: "transaction".into(),
                id: ResourceId::Integer(i as i64),
                label: Some(format!("TXN {i}")),
            })
            .collect();
        assert_eq!(validate_resources(&twenty).unwrap().len(), RESOURCES_MAX);

        let mut twenty_one = twenty;
        twenty_one.push(ContextResource {
            resource_type: "transaction".into(),
            id: ResourceId::String("extra".into()),
            label: None,
        });
        assert_eq!(
            validate_resources(&twenty_one).unwrap_err().code(),
            "too_many_resources"
        );

        let blank_type = vec![ContextResource {
            resource_type: "  ".into(),
            id: ResourceId::Integer(1),
            label: None,
        }];
        assert_eq!(validate_resources(&blank_type).unwrap_err().code(), "invalid_resource");

        let blank_id = vec![ContextResource {
            resource_type: "transaction".into(),
            id: ResourceId::String("   ".into()),
            label: None,
        }];
        assert_eq!(validate_resources(&blank_id).unwrap_err().code(), "invalid_resource");
    }

    #[test]
    fn enums_round_trip_and_like_escape_works() {
        for s in [
            BusinessContextStatus::Pending,
            BusinessContextStatus::Answered,
            BusinessContextStatus::Dismissed,
            BusinessContextStatus::Superseded,
        ] {
            assert_eq!(BusinessContextStatus::from_str(s.as_str()).unwrap(), s);
        }
        assert!(BusinessContextStatus::parse("unknown").is_none());

        for m in [MemoryScope::Once, MemoryScope::Entity] {
            assert_eq!(MemoryScope::from_str(m.as_str()).unwrap(), m);
        }
        assert!(MemoryScope::parse("global").is_none());

        for a in [AnswerSource::OwnerReview, AnswerSource::AgentReported] {
            assert_eq!(AnswerSource::from_str(a.as_str()).unwrap(), a);
        }
        assert!(AnswerSource::parse("guessed").is_none());

        assert_eq!(escape_like_pattern(r"100%_a\b"), r"%100\%\_a\\b%");
        assert_eq!(
            default_person_source_note("Alice", "desktop"),
            "Confirmed by Alice in the VisiBooks desktop assistant"
        );
    }

    proptest! {
        #[test]
        fn valid_context_keys_always_pass_and_stay_lowercase(
            first in "[a-zA-Z0-9]",
            rest in "[a-zA-Z0-9:_-]{1,119}",
        ) {
            let raw = format!("  {first}{rest}  ");
            let normalized = validate_context_key(&raw).unwrap();
            prop_assert!((CONTEXT_KEY_MIN..=CONTEXT_KEY_MAX).contains(&normalized.len()));
            prop_assert!(normalized.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b':' | b'_' | b'-')));
        }

        #[test]
        fn question_bounds_match_character_count(raw in "[A-Za-z0-9 ]{0,1050}") {
            let trimmed_len = raw.trim().chars().count();
            let res = validate_question(&raw);
            if (QUESTION_MIN..=QUESTION_MAX).contains(&trimmed_len) {
                prop_assert!(res.is_ok());
            } else {
                prop_assert!(res.is_err());
            }
        }
    }
}
