//! Pure global-search rules: query trimming, minimum length, LIKE wildcard
//! escaping, label formatting/truncation, and result types.

use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

/// Minimum trimmed query length (in Unicode scalar values) required to run
/// search queries. Shorter queries return empty results rather than an error.
pub const MIN_QUERY_LEN: usize = 2;

/// Default maximum results returned per record type.
pub const DEFAULT_LIMIT_PER_TYPE: i64 = 5;

/// Hard maximum results allowed per record type.
pub const MAX_LIMIT_PER_TYPE: i64 = 20;

/// Maximum characters for a journal entry search result label (matching Rails
/// `memo.to_s.truncate(60)`).
pub const JOURNAL_MEMO_MAX_CHARS: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SearchError {
    #[error("limit_per_type must be between {min} and {max}")]
    InvalidLimit { min: i64, max: i64 },
}

/// Kind of record represented by a [`SearchResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchResultType {
    Account,
    JournalEntry,
    Segment,
    SegmentType,
    Period,
}

impl SearchResultType {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchResultType::Account => "account",
            SearchResultType::JournalEntry => "journal_entry",
            SearchResultType::Segment => "segment",
            SearchResultType::SegmentType => "segment_type",
            SearchResultType::Period => "period",
        }
    }
}

/// One matching record returned by `search.query`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    #[serde(rename = "type")]
    pub kind: SearchResultType,
    pub id: Uuid,
    pub label: String,
    pub sublabel: Option<String>,
}

/// Grouped results returned by `search.query`. Each record type is capped
/// independently by `limit_per_type`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SearchResults {
    pub accounts: Vec<SearchResult>,
    pub journal_entries: Vec<SearchResult>,
    pub segments: Vec<SearchResult>,
    pub segment_types: Vec<SearchResult>,
    pub periods: Vec<SearchResult>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.journal_entries.is_empty()
            && self.segments.is_empty()
            && self.segment_types.is_empty()
            && self.periods.is_empty()
    }

    pub fn total_count(&self) -> usize {
        self.accounts.len()
            + self.journal_entries.len()
            + self.segments.len()
            + self.segment_types.len()
            + self.periods.len()
    }
}

/// Trims surrounding whitespace from a raw search query.
pub fn normalize_query(raw: &str) -> &str {
    raw.trim()
}

/// Whether a trimmed query meets the 2-character minimum to execute database
/// queries.
pub fn is_searchable(trimmed: &str) -> bool {
    trimmed.chars().count() >= MIN_QUERY_LEN
}

/// Validates and defaults `limit_per_type` to [`DEFAULT_LIMIT_PER_TYPE`] (5),
/// enforcing `1..=MAX_LIMIT_PER_TYPE` (20).
pub fn validate_limit_per_type(limit: Option<i64>) -> Result<i64, SearchError> {
    match limit {
        None => Ok(DEFAULT_LIMIT_PER_TYPE),
        Some(n) if (1..=MAX_LIMIT_PER_TYPE).contains(&n) => Ok(n),
        Some(_) => Err(SearchError::InvalidLimit {
            min: 1,
            max: MAX_LIMIT_PER_TYPE,
        }),
    }
}

/// Escapes SQL `LIKE`/`ILIKE` wildcards (`%`, `_`) and the escape character
/// (`\`) for use with `ILIKE $1 ESCAPE '\'`.
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Builds a bound-parameter `ILIKE` substring pattern (`%<escaped>%`) for use
/// with `ESCAPE '\'`.
pub fn like_substring_pattern(trimmed_query: &str) -> String {
    format!("%{}%", escape_like(trimmed_query))
}

/// Formats an account search result label as `"<number> - <name>"`.
pub fn format_account_label(number: &str, name: &str) -> String {
    format!("{number} - {name}")
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending
/// `"..."` when truncated (matching Rails `String#truncate`).
pub fn truncate_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn query_trim_and_min_length() {
        assert!(!is_searchable(normalize_query("")));
        assert!(!is_searchable(normalize_query("   ")));
        assert!(!is_searchable(normalize_query("a")));
        assert!(!is_searchable(normalize_query("  a  ")));
        // Single multi-byte UTF-8 character is 1 char, not 2.
        assert!(!is_searchable(normalize_query("é")));

        assert!(is_searchable(normalize_query("ab")));
        assert!(is_searchable(normalize_query("  ab  ")));
        assert!(is_searchable(normalize_query("5%")));
        assert!(is_searchable(normalize_query("éé")));
    }

    #[test]
    fn like_escaping_escapes_percent_underscore_and_backslash() {
        assert_eq!(escape_like("cash"), "cash");
        assert_eq!(escape_like("50%"), r"50\%");
        assert_eq!(escape_like("a_b"), r"a\_b");
        assert_eq!(escape_like(r"a\b"), r"a\\b");
        assert_eq!(escape_like(r"\%_"), r"\\\%\_");
        assert_eq!(like_substring_pattern("50%"), r"%50\%%");
    }

    #[test]
    fn limit_validation_defaults_and_bounds() {
        assert_eq!(validate_limit_per_type(None), Ok(5));
        assert_eq!(validate_limit_per_type(Some(1)), Ok(1));
        assert_eq!(validate_limit_per_type(Some(20)), Ok(20));
        assert_eq!(
            validate_limit_per_type(Some(0)),
            Err(SearchError::InvalidLimit { min: 1, max: 20 })
        );
        assert_eq!(
            validate_limit_per_type(Some(-3)),
            Err(SearchError::InvalidLimit { min: 1, max: 20 })
        );
        assert_eq!(
            validate_limit_per_type(Some(21)),
            Err(SearchError::InvalidLimit { min: 1, max: 20 })
        );
    }

    #[test]
    fn account_label_and_memo_truncation() {
        assert_eq!(format_account_label("1000", "Cash"), "1000 - Cash");

        let exact_60 = "a".repeat(60);
        assert_eq!(truncate_label(&exact_60, JOURNAL_MEMO_MAX_CHARS), exact_60);

        let len_61 = "a".repeat(61);
        let truncated = truncate_label(&len_61, JOURNAL_MEMO_MAX_CHARS);
        assert_eq!(truncated.chars().count(), 60);
        assert!(truncated.ends_with("..."));
        assert_eq!(truncated, format!("{}...", "a".repeat(57)));

        // Multi-byte UTF-8 characters truncate cleanly by char count.
        let unicode = "€".repeat(65);
        let u_trunc = truncate_label(&unicode, JOURNAL_MEMO_MAX_CHARS);
        assert_eq!(u_trunc.chars().count(), 60);
        assert!(u_trunc.ends_with("..."));
    }

    #[test]
    fn search_result_serializes_expected_shape() {
        let id = Uuid::nil();
        let item = SearchResult {
            kind: SearchResultType::Account,
            id,
            label: format_account_label("1000", "Cash"),
            sublabel: Some("asset".to_owned()),
        };
        let v = serde_json::to_value(&item).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "account",
                "id": id.to_string(),
                "label": "1000 - Cash",
                "sublabel": "asset",
            })
        );
    }

    fn unescape_like(escaped: &str) -> String {
        let mut out = String::with_capacity(escaped.len());
        let mut chars = escaped.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                out.push(chars.next().expect("no dangling escape backslash"));
            } else {
                assert!(ch != '%' && ch != '_', "unescaped wildcard {ch:?} in {escaped:?}");
                out.push(ch);
            }
        }
        out
    }

    proptest! {
        #[test]
        fn escape_like_round_trips_and_never_leaves_unescaped_wildcards(s in ".*") {
            let escaped = escape_like(&s);
            prop_assert_eq!(unescape_like(&escaped), s.as_str());

            let pat = like_substring_pattern(&s);
            prop_assert!(pat.starts_with('%'));
            prop_assert!(pat.ends_with('%'));
            prop_assert_eq!(&pat[1..pat.len() - 1], escaped.as_str());
        }

        #[test]
        fn truncate_label_respects_max_chars(s in ".*", max_chars in 0usize..120) {
            let out = truncate_label(&s, max_chars);
            prop_assert!(out.chars().count() <= max_chars);
            if s.chars().count() <= max_chars {
                prop_assert_eq!(out, s);
            } else if max_chars > 3 {
                prop_assert!(out.ends_with("..."));
                prop_assert_eq!(out.chars().count(), max_chars);
            }
        }
    }
}
