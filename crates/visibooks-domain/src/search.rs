//! Pure global-search rules: query trimming, minimum length, LIKE wildcard
//! escaping, label formatting/truncation, and result types.

use chrono::NaiveDate;
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;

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
    Contact,
    Account,
    Invoice,
    JournalEntry,
    BankTransaction,
    Segment,
    SegmentType,
    Period,
}

impl SearchResultType {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchResultType::Contact => "contact",
            SearchResultType::Account => "account",
            SearchResultType::Invoice => "invoice",
            SearchResultType::JournalEntry => "journal_entry",
            SearchResultType::BankTransaction => "bank_transaction",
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
    pub contacts: Vec<SearchResult>,
    pub accounts: Vec<SearchResult>,
    pub invoices: Vec<SearchResult>,
    pub journal_entries: Vec<SearchResult>,
    pub bank_transactions: Vec<SearchResult>,
    pub segments: Vec<SearchResult>,
    pub segment_types: Vec<SearchResult>,
    pub periods: Vec<SearchResult>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.contacts.is_empty()
            && self.accounts.is_empty()
            && self.invoices.is_empty()
            && self.journal_entries.is_empty()
            && self.bank_transactions.is_empty()
            && self.segments.is_empty()
            && self.segment_types.is_empty()
            && self.periods.is_empty()
    }

    pub fn total_count(&self) -> usize {
        self.contacts.len()
            + self.accounts.len()
            + self.invoices.len()
            + self.journal_entries.len()
            + self.bank_transactions.len()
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

/// Parsed dollar-amount filter derived from a free-text search query for
/// matching `imported_transactions.amount_cents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmountSearch {
    /// Unsigned query (e.g. `"45.99"`, `"$1,250.00"`, `"100"`): matches both
    /// positive and negative transactions of this magnitude.
    Magnitude(Cents),
    /// Explicitly signed query (e.g. `"-45.99"`, `"-$45.99"`, `"+45.99"`):
    /// matches only transactions with the exact signed amount.
    Exact(Cents),
}

impl AmountSearch {
    /// Returns up to two signed cent values that satisfy this amount filter.
    pub fn match_cents(self) -> (i64, Option<i64>) {
        match self {
            AmountSearch::Magnitude(c) if c.0 == 0 => (0, None),
            AmountSearch::Magnitude(c) => (c.0, Some(-c.0)),
            AmountSearch::Exact(c) => (c.0, None),
        }
    }
}

/// Parses a search query as an optional dollar amount (exact integer cents, no
/// floats, rejecting >2 decimal places). Accepts optional leading `+`/`-`,
/// optional `$`, and `,` thousands separators (e.g. `"45.99"`, `"-45.99"`,
/// `"-$45.99"`, `"$-45.99"`, `"$1,250.00"`, `"100"`).
pub fn parse_amount_query(trimmed_query: &str) -> Option<AmountSearch> {
    let s = trimmed_query.trim();
    if s.is_empty() {
        return None;
    }

    let (mut sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (Some(true), r)
    } else if let Some(r) = s.strip_prefix('+') {
        (Some(false), r)
    } else {
        (None, s)
    };

    let rest = rest.strip_prefix('$').unwrap_or(rest);

    let rest = if sign.is_none() {
        if let Some(r) = rest.strip_prefix('-') {
            sign = Some(true);
            r
        } else if let Some(r) = rest.strip_prefix('+') {
            sign = Some(false);
            r
        } else {
            rest
        }
    } else {
        rest
    };

    if rest.is_empty()
        || rest.starts_with('-')
        || rest.starts_with('+')
        || rest.chars().any(|c| c.is_whitespace())
        || !rest.chars().any(|c| c.is_ascii_digit())
    {
        return None;
    }

    let magnitude = rest.parse::<Cents>().ok()?;
    debug_assert!(magnitude.0 >= 0);

    match sign {
        None => Some(AmountSearch::Magnitude(magnitude)),
        Some(true) => Some(AmountSearch::Exact(Cents(-magnitude.0))),
        Some(false) => Some(AmountSearch::Exact(magnitude)),
    }
}

/// Formats integer cents as a signed USD string (e.g. `-$45.99`, `$1250.00`).
pub fn format_cents_usd(amount: Cents) -> String {
    let sign = if amount.0 < 0 { "-" } else { "" };
    let abs = amount.0.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}

/// Formats a bank transaction search result label from its description, falling
/// back to memo, then its formatted dollar amount, truncated to
/// [`JOURNAL_MEMO_MAX_CHARS`].
pub fn format_bank_transaction_label(description: Option<&str>, memo: Option<&str>, amount: Cents) -> String {
    let text = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| memo.map(str::trim).filter(|s| !s.is_empty()));
    match text {
        Some(s) => truncate_label(s, JOURNAL_MEMO_MAX_CHARS),
        None => format_cents_usd(amount),
    }
}

/// Formats a bank transaction search result sublabel as `"YYYY-MM-DD · $12.34"`.
pub fn format_bank_transaction_sublabel(posted_on: NaiveDate, amount: Cents) -> String {
    format!("{posted_on} · {}", format_cents_usd(amount))
}

/// Formats an invoice search result label: its `invoice_number` when present
/// and non-blank, otherwise `"Draft"` (matching Rails `invoice_number || "Draft"`).
pub fn format_invoice_label(invoice_number: Option<&str>) -> String {
    invoice_number
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Draft")
        .to_owned()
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

        #[test]
        fn parse_amount_query_round_trips_formatted_usd(v in -1_000_000_000_000i64..1_000_000_000_000i64) {
            let formatted = format_cents_usd(Cents(v));
            let parsed = parse_amount_query(&formatted).expect("formatted USD parses");
            if v < 0 {
                prop_assert_eq!(parsed, AmountSearch::Exact(Cents(v)));
            } else {
                prop_assert_eq!(parsed, AmountSearch::Magnitude(Cents(v)));
            }
        }
    }

    #[test]
    fn parse_amount_query_handles_signed_unsigned_currency_and_rejections() {
        assert_eq!(parse_amount_query("45.99"), Some(AmountSearch::Magnitude(Cents(4599))));
        assert_eq!(
            parse_amount_query("$1,250.00"),
            Some(AmountSearch::Magnitude(Cents(125_000)))
        );
        assert_eq!(parse_amount_query("100"), Some(AmountSearch::Magnitude(Cents(10_000))));
        assert_eq!(parse_amount_query(".50"), Some(AmountSearch::Magnitude(Cents(50))));
        assert_eq!(parse_amount_query("0.00"), Some(AmountSearch::Magnitude(Cents(0))));
        assert_eq!(parse_amount_query("-45.99"), Some(AmountSearch::Exact(Cents(-4599))));
        assert_eq!(parse_amount_query("-$45.99"), Some(AmountSearch::Exact(Cents(-4599))));
        assert_eq!(parse_amount_query("$-45.99"), Some(AmountSearch::Exact(Cents(-4599))));
        assert_eq!(parse_amount_query("+45.99"), Some(AmountSearch::Exact(Cents(4599))));
        assert_eq!(parse_amount_query("+$45.99"), Some(AmountSearch::Exact(Cents(4599))));
        assert_eq!(parse_amount_query("$+45.99"), Some(AmountSearch::Exact(Cents(4599))));

        assert_eq!(AmountSearch::Magnitude(Cents(4599)).match_cents(), (4599, Some(-4599)));
        assert_eq!(AmountSearch::Magnitude(Cents(0)).match_cents(), (0, None));
        assert_eq!(AmountSearch::Exact(Cents(-4599)).match_cents(), (-4599, None));

        for non_amount in [
            "", "  ", "$", "-", "+", ".", "--45.99", "-$ 45.99", "45.999", "50%", "coffee",
        ] {
            assert_eq!(parse_amount_query(non_amount), None, "expected None for {non_amount:?}");
        }
    }

    #[test]
    fn bank_transaction_label_and_sublabel_formatting() {
        let d = NaiveDate::from_ymd_opt(2026, 3, 15).unwrap();
        assert_eq!(
            format_bank_transaction_label(Some("Coffee Roasters"), Some("Team meeting"), Cents(-1250)),
            "Coffee Roasters"
        );
        assert_eq!(
            format_bank_transaction_label(Some("   "), Some("Fallback memo"), Cents(-1250)),
            "Fallback memo"
        );
        assert_eq!(format_bank_transaction_label(None, None, Cents(-1250)), "-$12.50");
        assert_eq!(
            format_bank_transaction_sublabel(d, Cents(-1250)),
            "2026-03-15 · -$12.50"
        );
        assert_eq!(format_bank_transaction_sublabel(d, Cents(5000)), "2026-03-15 · $50.00");
    }

    #[test]
    fn invoice_label_defaults_to_draft_when_missing_or_blank() {
        assert_eq!(format_invoice_label(Some("INV-1001")), "INV-1001");
        assert_eq!(format_invoice_label(Some("  INV-1002  ")), "INV-1002");
        assert_eq!(format_invoice_label(None), "Draft");
        assert_eq!(format_invoice_label(Some("   ")), "Draft");
        assert_eq!(SearchResultType::Invoice.as_str(), "invoice");
    }
}
