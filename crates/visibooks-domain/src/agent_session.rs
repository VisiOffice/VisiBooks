//! Agent sessions: pure validation, enums, limits, timestamp parsing, and
//! `index_line` derivation for the shared session log.
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum character length of a session summary (matches Rails `maximum: 4000`).
pub const SUMMARY_MAX: usize = 4000;

/// Maximum character length of the derived `index_line`.
pub const INDEX_LINE_MAX: usize = 160;

/// Maximum number of decision strings recorded on a session.
pub const MAX_DECISIONS: usize = 50;

/// Maximum number of open-item strings recorded on a session.
pub const MAX_OPEN_ITEMS: usize = 50;

/// Maximum character length of `external_session_id`.
pub const EXTERNAL_SESSION_ID_MAX: usize = 512;

/// Default number of sessions returned by `agent_session.list`.
pub const DEFAULT_LIST_LIMIT: i64 = 30;

/// Maximum number of sessions returned by `agent_session.list`.
pub const MAX_LIST_LIMIT: i64 = 200;

/// Which agent ran the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Codex,
    Gemini,
    Grok,
    Connector,
    Other,
}

impl AgentKind {
    pub const ALL: &[Self] = &[
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Grok,
        Self::Connector,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Connector => "connector",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "gemini" => Self::Gemini,
            "grok" => Self::Grok,
            "connector" => Self::Connector,
            "other" => Self::Other,
            _ => return None,
        })
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentKind {
    type Err = AgentSessionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentSessionError::InvalidAgent { value: s.to_owned() })
    }
}

/// Which client surface opened the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionClient {
    Desktop,
    Web,
    Connector,
}

impl SessionClient {
    pub const ALL: &[Self] = &[Self::Desktop, Self::Web, Self::Connector];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Connector => "connector",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "desktop" => Self::Desktop,
            "web" => Self::Web,
            "connector" => Self::Connector,
            _ => return None,
        })
    }
}

impl fmt::Display for SessionClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionClient {
    type Err = AgentSessionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentSessionError::InvalidClient { value: s.to_owned() })
    }
}

/// Lifecycle state of an agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Open,
    Ended,
}

impl SessionStatus {
    pub const ALL: &[Self] = &[Self::Open, Self::Ended];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Ended => "ended",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => Self::Open,
            "ended" => Self::Ended,
            _ => return None,
        })
    }

    pub fn is_ended(self) -> bool {
        self == Self::Ended
    }
}

impl fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionStatus {
    type Err = AgentSessionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentSessionError::InvalidStatus { value: s.to_owned() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentSessionError {
    #[error("agent '{value}' is not supported; allowed: claude, codex, gemini, grok, connector, other")]
    InvalidAgent { value: String },
    #[error("client '{value}' is not supported; allowed: desktop, web, connector")]
    InvalidClient { value: String },
    #[error("status '{value}' is not supported; allowed: open, ended")]
    InvalidStatus { value: String },
    #[error("external_session_id must be at most {max} characters (got {len})")]
    ExternalSessionIdTooLong { len: usize, max: usize },
    #[error("summary must be at most {max} characters (got {len})")]
    SummaryTooLong { len: usize, max: usize },
    #[error("decisions may contain at most {max} items (got {count})")]
    TooManyDecisions { count: usize, max: usize },
    #[error("open_items may contain at most {max} items (got {count})")]
    TooManyOpenItems { count: usize, max: usize },
    #[error("change_summary must be a JSON object")]
    InvalidChangeSummary,
    #[error("turns must be >= 0 (got {value})")]
    NegativeTurns { value: i32 },
    #[error("tool_calls must be >= 0 (got {value})")]
    NegativeToolCalls { value: i32 },
    #[error("limit must be >= 1 (got {value})")]
    InvalidLimit { value: i64 },
}

impl AgentSessionError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidAgent { .. } => "invalid_agent",
            Self::InvalidClient { .. } => "invalid_client",
            Self::InvalidStatus { .. } => "invalid_status",
            Self::ExternalSessionIdTooLong { .. } => "external_session_id_too_long",
            Self::SummaryTooLong { .. } => "summary_too_long",
            Self::TooManyDecisions { .. } => "too_many_decisions",
            Self::TooManyOpenItems { .. } => "too_many_open_items",
            Self::InvalidChangeSummary => "invalid_change_summary",
            Self::NegativeTurns { .. } => "invalid_turns",
            Self::NegativeToolCalls { .. } => "invalid_tool_calls",
            Self::InvalidLimit { .. } => "invalid_limit",
        }
    }
}

/// Resolves an optional `agent` parameter for `agent_session.open`, defaulting
/// omitted or blank values to [`AgentKind::Other`].
pub fn parse_agent_or_default(raw: Option<&str>) -> Result<AgentKind, AgentSessionError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(AgentKind::Other),
        Some(value) => AgentKind::parse(value).ok_or_else(|| AgentSessionError::InvalidAgent {
            value: value.to_owned(),
        }),
    }
}

/// Resolves an optional `agent` filter for `agent_session.list`.
pub fn parse_agent_filter(raw: Option<&str>) -> Result<Option<AgentKind>, AgentSessionError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(value) => AgentKind::parse(value)
            .map(Some)
            .ok_or_else(|| AgentSessionError::InvalidAgent {
                value: value.to_owned(),
            }),
    }
}

/// Resolves an optional `client` parameter for `agent_session.open`, defaulting
/// omitted or blank values to [`SessionClient::Desktop`].
pub fn parse_client_or_default(raw: Option<&str>) -> Result<SessionClient, AgentSessionError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(SessionClient::Desktop),
        Some(value) => SessionClient::parse(value).ok_or_else(|| AgentSessionError::InvalidClient {
            value: value.to_owned(),
        }),
    }
}

/// Trims an optional `external_session_id`, mapping blank values to `None` and
/// enforcing [`EXTERNAL_SESSION_ID_MAX`].
pub fn normalize_external_session_id(raw: Option<&str>) -> Result<Option<String>, AgentSessionError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let len = trimmed.chars().count();
    if len > EXTERNAL_SESSION_ID_MAX {
        return Err(AgentSessionError::ExternalSessionIdTooLong {
            len,
            max: EXTERNAL_SESSION_ID_MAX,
        });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates a session summary against [`SUMMARY_MAX`] Unicode characters.
pub fn validate_summary(raw: &str) -> Result<String, AgentSessionError> {
    let len = raw.chars().count();
    if len > SUMMARY_MAX {
        return Err(AgentSessionError::SummaryTooLong { len, max: SUMMARY_MAX });
    }
    Ok(raw.to_owned())
}

/// Validates a session `decisions` list against [`MAX_DECISIONS`].
pub fn validate_decisions(items: Vec<String>) -> Result<Vec<String>, AgentSessionError> {
    if items.len() > MAX_DECISIONS {
        return Err(AgentSessionError::TooManyDecisions {
            count: items.len(),
            max: MAX_DECISIONS,
        });
    }
    Ok(items)
}

/// Validates a session `open_items` list against [`MAX_OPEN_ITEMS`].
pub fn validate_open_items(items: Vec<String>) -> Result<Vec<String>, AgentSessionError> {
    if items.len() > MAX_OPEN_ITEMS {
        return Err(AgentSessionError::TooManyOpenItems {
            count: items.len(),
            max: MAX_OPEN_ITEMS,
        });
    }
    Ok(items)
}

/// Validates that `change_summary` is a JSON object.
pub fn validate_change_summary(value: Value) -> Result<Value, AgentSessionError> {
    if !value.is_object() {
        return Err(AgentSessionError::InvalidChangeSummary);
    }
    Ok(value)
}

/// Validates `turns >= 0`.
pub fn validate_turns(turns: i32) -> Result<i32, AgentSessionError> {
    if turns < 0 {
        return Err(AgentSessionError::NegativeTurns { value: turns });
    }
    Ok(turns)
}

/// Validates `tool_calls >= 0`.
pub fn validate_tool_calls(tool_calls: i32) -> Result<i32, AgentSessionError> {
    if tool_calls < 0 {
        return Err(AgentSessionError::NegativeToolCalls { value: tool_calls });
    }
    Ok(tool_calls)
}

/// Resolves `limit` for `agent_session.list`: defaults to
/// [`DEFAULT_LIST_LIMIT`] (30), rejects `< 1`, and clamps to
/// [`MAX_LIST_LIMIT`] (200).
pub fn resolve_list_limit(limit: Option<i64>) -> Result<i64, AgentSessionError> {
    match limit {
        None => Ok(DEFAULT_LIST_LIMIT),
        Some(n) if n < 1 => Err(AgentSessionError::InvalidLimit { value: n }),
        Some(n) => Ok(n.min(MAX_LIST_LIMIT)),
    }
}

/// Parses an RFC 3339 timestamp or `YYYY-MM-DD` calendar date (midnight UTC).
pub fn parse_timestamp(field: &str, raw: &str) -> Result<DateTime<Utc>, String> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        && let Some(ndt) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(ndt.and_utc());
    }
    Err(format!("{field} must be an RFC 3339 timestamp or YYYY-MM-DD date"))
}

/// First sentence of `summary`, truncated to [`INDEX_LINE_MAX`] (160) Unicode
/// characters with a trailing ellipsis (`…`) when longer.
///
/// Mirrors Rails `Books::AgentSession#index_line`:
/// `summary.to_s.strip.split(/(?<=[.!?])\s+/).first.to_s`, truncated to
/// `first[0, 159] + "…"` when `first.length > 160`.
pub fn index_line(summary: Option<&str>) -> String {
    let trimmed = summary.unwrap_or("").trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let first_sentence = first_sentence_slice(trimmed);
    let char_count = first_sentence.chars().count();
    if char_count > INDEX_LINE_MAX {
        let mut out: String = first_sentence.chars().take(INDEX_LINE_MAX - 1).collect();
        out.push('…');
        out
    } else {
        first_sentence.to_owned()
    }
}

fn first_sentence_slice(s: &str) -> &str {
    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?')
            && let Some(&(_, next_ch)) = iter.peek()
            && next_ch.is_whitespace()
        {
            return &s[..idx + ch.len_utf8()];
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn enum_round_trips_and_defaults() {
        for &a in AgentKind::ALL {
            assert_eq!(AgentKind::parse(a.as_str()), Some(a));
            assert_eq!(a.as_str().parse::<AgentKind>(), Ok(a));
            assert_eq!(parse_agent_or_default(Some(a.as_str())), Ok(a));
        }
        assert_eq!(parse_agent_or_default(None), Ok(AgentKind::Other));
        assert_eq!(parse_agent_or_default(Some("")), Ok(AgentKind::Other));
        assert_eq!(parse_agent_or_default(Some("   ")), Ok(AgentKind::Other));
        assert_eq!(
            parse_agent_or_default(Some("skynet")).unwrap_err().code(),
            "invalid_agent"
        );
        assert_eq!(parse_agent_filter(None), Ok(None));
        assert_eq!(parse_agent_filter(Some("  ")), Ok(None));
        assert_eq!(parse_agent_filter(Some("claude")), Ok(Some(AgentKind::Claude)));
        assert_eq!(parse_agent_filter(Some("skynet")).unwrap_err().code(), "invalid_agent");

        for &c in SessionClient::ALL {
            assert_eq!(SessionClient::parse(c.as_str()), Some(c));
            assert_eq!(c.as_str().parse::<SessionClient>(), Ok(c));
            assert_eq!(parse_client_or_default(Some(c.as_str())), Ok(c));
        }
        assert_eq!(parse_client_or_default(None), Ok(SessionClient::Desktop));
        assert_eq!(parse_client_or_default(Some("  ")), Ok(SessionClient::Desktop));
        assert_eq!(
            parse_client_or_default(Some("mobile")).unwrap_err().code(),
            "invalid_client"
        );

        for &s in SessionStatus::ALL {
            assert_eq!(SessionStatus::parse(s.as_str()), Some(s));
            assert_eq!(s.as_str().parse::<SessionStatus>(), Ok(s));
        }
        assert_eq!("closed".parse::<SessionStatus>().unwrap_err().code(), "invalid_status");
    }

    #[test]
    fn summary_limit_enforced_by_char_count() {
        assert!(validate_summary("").is_ok());
        let at_max = "a".repeat(SUMMARY_MAX);
        assert!(validate_summary(&at_max).is_ok());
        let over_max = "a".repeat(SUMMARY_MAX + 1);
        assert_eq!(validate_summary(&over_max).unwrap_err().code(), "summary_too_long");

        // Multi-byte Unicode characters count by char, not UTF-8 byte length.
        let unicode_at_max = "é".repeat(SUMMARY_MAX);
        assert!(validate_summary(&unicode_at_max).is_ok());
        let unicode_over_max = "é".repeat(SUMMARY_MAX + 1);
        assert_eq!(
            validate_summary(&unicode_over_max).unwrap_err().code(),
            "summary_too_long"
        );
    }

    #[test]
    fn decisions_and_open_items_enforce_50_item_cap() {
        let fifty: Vec<String> = (0..MAX_DECISIONS).map(|i| format!("item {i}")).collect();
        assert!(validate_decisions(fifty.clone()).is_ok());
        assert!(validate_open_items(fifty.clone()).is_ok());

        let mut fifty_one = fifty;
        fifty_one.push("overflow".into());
        assert_eq!(
            validate_decisions(fifty_one.clone()).unwrap_err().code(),
            "too_many_decisions"
        );
        assert_eq!(
            validate_open_items(fifty_one).unwrap_err().code(),
            "too_many_open_items"
        );
    }

    #[test]
    fn change_summary_requires_json_object() {
        assert!(validate_change_summary(json!({})).is_ok());
        assert!(validate_change_summary(json!({ "categorized": 12 })).is_ok());
        for bad in [json!([]), json!("str"), json!(42), json!(true), json!(null)] {
            assert_eq!(
                validate_change_summary(bad).unwrap_err().code(),
                "invalid_change_summary"
            );
        }
    }

    #[test]
    fn counters_and_external_session_id_and_limit_validation() {
        assert_eq!(validate_turns(0), Ok(0));
        assert_eq!(validate_turns(10), Ok(10));
        assert_eq!(validate_turns(-1).unwrap_err().code(), "invalid_turns");

        assert_eq!(validate_tool_calls(0), Ok(0));
        assert_eq!(validate_tool_calls(9), Ok(9));
        assert_eq!(validate_tool_calls(-1).unwrap_err().code(), "invalid_tool_calls");

        assert_eq!(normalize_external_session_id(None), Ok(None));
        assert_eq!(normalize_external_session_id(Some("   ")), Ok(None));
        assert_eq!(
            normalize_external_session_id(Some(" sess-1 ")),
            Ok(Some("sess-1".into()))
        );
        let max_ext = "x".repeat(EXTERNAL_SESSION_ID_MAX);
        assert!(normalize_external_session_id(Some(&max_ext)).is_ok());
        let over_ext = "x".repeat(EXTERNAL_SESSION_ID_MAX + 1);
        assert_eq!(
            normalize_external_session_id(Some(&over_ext)).unwrap_err().code(),
            "external_session_id_too_long"
        );

        assert_eq!(resolve_list_limit(None), Ok(DEFAULT_LIST_LIMIT));
        assert_eq!(resolve_list_limit(Some(1)), Ok(1));
        assert_eq!(resolve_list_limit(Some(50)), Ok(50));
        assert_eq!(resolve_list_limit(Some(200)), Ok(200));
        assert_eq!(resolve_list_limit(Some(500)), Ok(MAX_LIST_LIMIT));
        assert_eq!(resolve_list_limit(Some(0)).unwrap_err().code(), "invalid_limit");
        assert_eq!(resolve_list_limit(Some(-5)).unwrap_err().code(), "invalid_limit");
    }

    #[test]
    fn index_line_matches_rails_sentence_split_and_truncation() {
        assert_eq!(index_line(None), "");
        assert_eq!(index_line(Some("")), "");
        assert_eq!(index_line(Some("   \n\t  ")), "");
        assert_eq!(
            index_line(Some(
                "Categorized 12 Acme rows to Office Supplies. Two Vendor rows still need review."
            )),
            "Categorized 12 Acme rows to Office Supplies."
        );
        // Decimal periods not followed by whitespace do not split.
        assert_eq!(
            index_line(Some("Booked $12.50 from Acme. Next sentence.")),
            "Booked $12.50 from Acme."
        );
        // Exclamation and question marks also terminate sentences.
        assert_eq!(index_line(Some("All done! Ready to close.")), "All done!");
        assert_eq!(index_line(Some("Needs review?\nCheck receipt.")), "Needs review?");
        // Exactly 160 chars is not truncated.
        let exact = "x".repeat(INDEX_LINE_MAX);
        assert_eq!(index_line(Some(&exact)), exact);
        // 161 chars truncates to 159 chars + ellipsis (160 total).
        let over = "x".repeat(INDEX_LINE_MAX + 1);
        let truncated = index_line(Some(&over));
        assert_eq!(truncated.chars().count(), INDEX_LINE_MAX);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated, format!("{}…", "x".repeat(INDEX_LINE_MAX - 1)));
    }

    #[test]
    fn parse_timestamp_accepts_rfc3339_and_date() {
        assert_eq!(
            parse_timestamp("since", "2026-02-01T14:30:00Z").unwrap(),
            Utc.with_ymd_and_hms(2026, 2, 1, 14, 30, 0).unwrap()
        );
        assert_eq!(
            parse_timestamp("since", "2026-02-01").unwrap(),
            Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()
        );
        assert!(parse_timestamp("since", "not-a-date").is_err());
    }

    proptest! {
        #[test]
        fn index_line_never_exceeds_160_chars_or_panics(s in "\\PC{0,500}") {
            let line = index_line(Some(&s));
            prop_assert!(line.chars().count() <= INDEX_LINE_MAX);
        }

        #[test]
        fn resolve_list_limit_is_always_in_bounds(n in any::<i64>()) {
            match resolve_list_limit(Some(n)) {
                Ok(v) => {
                    prop_assert!(n >= 1);
                    prop_assert!((1..=MAX_LIST_LIMIT).contains(&v));
                }
                Err(AgentSessionError::InvalidLimit { .. }) => {
                    prop_assert!(n < 1);
                }
                Err(other) => prop_assert!(false, "unexpected error {other:?}"),
            }
        }
    }
}
