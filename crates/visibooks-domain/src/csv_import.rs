//! Pure CSV journal import parsing, grouping, validation, and period analysis.
//!
//! No I/O, no clock, and no database. Everything here is deterministic and
//! unit-tested without Postgres.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::period::{PeriodStatus, calendar_month_for, range_contains};

/// Maximum raw CSV upload size in bytes (10 MiB).
pub const MAX_CSV_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of CSV data rows accepted in one upload.
pub const MAX_CSV_ROWS: usize = 50_000;

/// Builds the object storage key for a CSV journal upload.
///
/// Keyed by `upload_id` (not content hash) so each upload owns an independent object.
pub fn blob_key(company_id: Uuid, upload_id: Uuid) -> String {
    format!("companies/{company_id}/csv_uploads/{upload_id}.csv")
}

/// Column alias tables matched case-insensitively after trimming header names.
pub const ENTRY_ID_ALIASES: &[&str] = &["entry_id", "entry", "id", "group", "group_id", "je_id"];
pub const DATE_ALIASES: &[&str] = &["date", "entry_date", "txn_date", "transaction_date"];
pub const ACCOUNT_ALIASES: &[&str] = &["account", "account_number", "account_name", "acct", "acct_no"];
pub const DEBIT_ALIASES: &[&str] = &["debit", "debit_amount", "dr"];
pub const CREDIT_ALIASES: &[&str] = &["credit", "credit_amount", "cr"];
pub const MEMO_ALIASES: &[&str] = &["memo", "description", "note", "notes", "line_memo"];
pub const ENTRY_MEMO_ALIASES: &[&str] = &["entry_memo", "entry_description", "je_memo"];

/// Lifecycle status of a CSV journal upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CsvUploadStatus {
    Pending,
    Imported,
    Cancelled,
}

impl CsvUploadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CsvUploadStatus::Pending => "pending",
            CsvUploadStatus::Imported => "imported",
            CsvUploadStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => CsvUploadStatus::Pending,
            "imported" => CsvUploadStatus::Imported,
            "cancelled" => CsvUploadStatus::Cancelled,
            _ => return None,
        })
    }
}

/// Strategy used to group CSV rows into candidate journal entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupingMode {
    EntryId,
    SequentialBalance,
    PerRowPairs,
    ByDate,
}

impl GroupingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupingMode::EntryId => "entry_id",
            GroupingMode::SequentialBalance => "sequential_balance",
            GroupingMode::PerRowPairs => "per_row_pairs",
            GroupingMode::ByDate => "by_date",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "entry_id" => GroupingMode::EntryId,
            "sequential_balance" => GroupingMode::SequentialBalance,
            "per_row_pairs" => GroupingMode::PerRowPairs,
            "by_date" => GroupingMode::ByDate,
            _ => return None,
        })
    }
}

/// Detected column delimiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CsvDelimiter {
    Comma,
    Tab,
}

impl CsvDelimiter {
    pub fn as_char(self) -> char {
        match self {
            CsvDelimiter::Comma => ',',
            CsvDelimiter::Tab => '\t',
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CsvDelimiter::Comma => ",",
            CsvDelimiter::Tab => "\t",
        }
    }
}

/// Zero-based header column indices mapped to canonical CSV journal fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMapping {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_memo: Option<usize>,
}

/// One extracted data row from a parsed CSV.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedRow {
    /// 1-based line number in the CSV file (header is 1, first data row is 2).
    pub row_number: usize,
    pub entry_id: Option<String>,
    pub date: Option<String>,
    pub account: Option<String>,
    pub debit: Option<String>,
    pub credit: Option<String>,
    pub memo: Option<String>,
    pub entry_memo: Option<String>,
}

/// Output of [`parse_csv`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseResult {
    pub delimiter: CsvDelimiter,
    pub headers: Vec<String>,
    pub column_mapping: ColumnMapping,
    pub warnings: Vec<String>,
    pub rows: Vec<ParsedRow>,
}

impl ParseResult {
    /// Default grouping mode: `EntryId` when an `entry_id` column was detected,
    /// otherwise `SequentialBalance`.
    pub fn default_grouping_mode(&self) -> GroupingMode {
        if self.column_mapping.entry_id.is_some() {
            GroupingMode::EntryId
        } else {
            GroupingMode::SequentialBalance
        }
    }
}

/// Minimal company account metadata needed for account resolution in preview/confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRef {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub active: bool,
}

/// Minimal company period metadata needed for period analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingPeriodRef {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
}

/// Error returned by [`parse_csv_amount`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsvAmountError {
    TooManyDecimals,
    NotANumber,
    Negative,
}

/// One validated line inside a [`PreviewEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewLine {
    pub row_number: usize,
    pub account_ref: String,
    pub account_id: Option<Uuid>,
    pub account_number: Option<String>,
    pub account_name: Option<String>,
    pub debit: Cents,
    pub credit: Cents,
    pub memo: Option<String>,
    pub errors: Vec<String>,
}

/// One grouped, validated candidate journal entry produced by [`build_preview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewEntry {
    pub group_key: String,
    pub date: Option<NaiveDate>,
    pub memo: Option<String>,
    pub lines: Vec<PreviewLine>,
    pub total_debits: Cents,
    pub total_credits: Cents,
    /// `total_debits - total_credits`.
    pub difference: Cents,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub valid: bool,
}

/// Output of [`build_preview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewResult {
    pub grouping_mode: GroupingMode,
    pub entries: Vec<PreviewEntry>,
    pub total_valid: usize,
    pub total_invalid: usize,
}

/// An existing accounting period covering one or more valid preview entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingPeriodInfo {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
}

/// A calendar-month period that would be auto-created on confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewPeriodInfo {
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
}

/// Output of [`analyze_periods`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodAnalysis {
    pub existing: Vec<ExistingPeriodInfo>,
    pub to_create: Vec<NewPeriodInfo>,
}

/// Strips a leading UTF-8 BOM (`U+FEFF`), if present.
pub fn strip_bom(input: &str) -> &str {
    input.strip_prefix('\u{feff}').unwrap_or(input)
}

/// Detects whether a CSV uses tab or comma delimiters by inspecting up to the
/// first 5 lines (matching Rails `CsvParser#detect_delimiter`).
pub fn detect_delimiter(input: &str) -> CsvDelimiter {
    let input = strip_bom(input);
    let mut tab_count = 0usize;
    let mut comma_count = 0usize;
    for line in input.lines().take(5) {
        for ch in line.chars() {
            if ch == '\t' {
                tab_count += 1;
            } else if ch == ',' {
                comma_count += 1;
            }
        }
    }
    if tab_count > comma_count {
        CsvDelimiter::Tab
    } else {
        CsvDelimiter::Comma
    }
}

/// Parses a delimited CSV/TSV string with headers into canonical [`ParsedRow`]s,
/// mapping columns by alias and reporting missing-column warnings.
pub fn parse_csv(input: &str) -> ParseResult {
    let input = strip_bom(input);
    let delimiter = detect_delimiter(input);
    let records = split_csv_records(input, delimiter.as_char());

    let mut iter = records.into_iter();
    let headers: Vec<String> = match iter.next() {
        Some((_, fields)) => fields.into_iter().map(|h| h.trim().to_owned()).collect(),
        None => Vec::new(),
    };

    let column_mapping = map_columns(&headers);
    let mut warnings = Vec::new();
    if column_mapping.date.is_none() {
        warnings.push("Required column 'date' not detected".to_owned());
    }
    if column_mapping.account.is_none() {
        warnings.push("Required column 'account' not detected".to_owned());
    }
    if column_mapping.debit.is_none() && column_mapping.credit.is_none() {
        warnings.push("Neither 'debit' nor 'credit' column detected".to_owned());
    }

    let mut rows = Vec::new();
    for (row_number, fields) in iter {
        // Skip completely empty physical lines (e.g. blank lines between records).
        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        rows.push(extract_row(&fields, &column_mapping, row_number));
    }

    ParseResult {
        delimiter,
        headers,
        column_mapping,
        warnings,
        rows,
    }
}

/// Splits CSV text into `(1-based start line number, fields)` records.
///
/// Supports RFC 4180 quoted fields (embedded delimiters, embedded newlines, `""`
/// escapes) and liberal parsing for stray `"` inside unquoted fields.
fn split_csv_records(input: &str, delimiter: char) -> Vec<(usize, Vec<String>)> {
    let mut records: Vec<(usize, Vec<String>)> = Vec::new();
    if input.is_empty() {
        return records;
    }

    let mut chars = input.chars().peekable();
    let mut line_num: usize = 1;

    while chars.peek().is_some() {
        let record_line = line_num;
        let mut fields: Vec<String> = Vec::new();

        loop {
            let mut field = String::new();
            if chars.peek() == Some(&'"') {
                // Quoted field.
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            field.push('"');
                        } else {
                            // End of quoted section; consume any trailing chars until delimiter/newline
                            // (liberal parsing).
                            while let Some(&next) = chars.peek() {
                                if next == delimiter || next == '\n' || next == '\r' {
                                    break;
                                }
                                field.push(next);
                                chars.next();
                            }
                            break;
                        }
                    } else {
                        if c == '\r' {
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            line_num += 1;
                            field.push('\n');
                        } else {
                            if c == '\n' {
                                line_num += 1;
                            }
                            field.push(c);
                        }
                    }
                }
            } else {
                // Unquoted field (liberal: quotes inside are preserved literally).
                while let Some(&c) = chars.peek() {
                    if c == delimiter || c == '\n' || c == '\r' {
                        break;
                    }
                    field.push(c);
                    chars.next();
                }
            }

            fields.push(field);

            match chars.peek().copied() {
                Some(c) if c == delimiter => {
                    chars.next();
                    // Continue parsing next field in this record (even if at EOL/EOF,
                    // a trailing delimiter denotes an empty final field).
                }
                Some('\r') => {
                    chars.next();
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    line_num += 1;
                    break;
                }
                Some('\n') => {
                    chars.next();
                    line_num += 1;
                    break;
                }
                None => break,
                _ => unreachable!(),
            }
        }

        records.push((record_line, fields));
    }

    records
}

fn find_alias(normalized_headers: &[String], aliases: &[&str]) -> Option<usize> {
    normalized_headers
        .iter()
        .position(|h| !h.is_empty() && aliases.contains(&h.as_str()))
}

fn map_columns(headers: &[String]) -> ColumnMapping {
    let normalized: Vec<String> = headers.iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    ColumnMapping {
        entry_id: find_alias(&normalized, ENTRY_ID_ALIASES),
        date: find_alias(&normalized, DATE_ALIASES),
        account: find_alias(&normalized, ACCOUNT_ALIASES),
        debit: find_alias(&normalized, DEBIT_ALIASES),
        credit: find_alias(&normalized, CREDIT_ALIASES),
        memo: find_alias(&normalized, MEMO_ALIASES),
        entry_memo: find_alias(&normalized, ENTRY_MEMO_ALIASES),
    }
}

fn cell(fields: &[String], idx: Option<usize>) -> Option<String> {
    let raw = fields.get(idx?)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn extract_row(fields: &[String], mapping: &ColumnMapping, row_number: usize) -> ParsedRow {
    ParsedRow {
        row_number,
        entry_id: cell(fields, mapping.entry_id),
        date: cell(fields, mapping.date),
        account: cell(fields, mapping.account),
        debit: cell(fields, mapping.debit),
        credit: cell(fields, mapping.credit),
        memo: cell(fields, mapping.memo),
        entry_memo: cell(fields, mapping.entry_memo),
    }
}

/// Parses a CSV amount string through [`Cents`].
///
/// Strips `$` and `,`, returns `Ok(Cents::ZERO)` for blank strings, refuses
/// more than 2 decimal places (`TooManyDecimals`), refuses non-numeric strings
/// (`NotANumber`), and refuses negative amounts (`Negative`).
pub fn parse_csv_amount(raw: &str) -> Result<Cents, CsvAmountError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Cents::ZERO);
    }

    let cleaned: String = trimmed.chars().filter(|c| *c != '$' && *c != ',').collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return Err(CsvAmountError::NotANumber);
    }

    let unsigned = cleaned.strip_prefix('-').unwrap_or(cleaned);
    if let Some((whole, frac)) = unsigned.split_once('.') {
        if whole.is_empty() || !whole.chars().all(|c| c.is_ascii_digit()) {
            return Err(CsvAmountError::NotANumber);
        }
        if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
            return Err(CsvAmountError::NotANumber);
        }
        if frac.len() > 2 {
            return Err(CsvAmountError::TooManyDecimals);
        }
    } else if !unsigned.chars().all(|c| c.is_ascii_digit()) {
        return Err(CsvAmountError::NotANumber);
    }

    let cents = cleaned.parse::<Cents>().map_err(|_| CsvAmountError::NotANumber)?;
    if cents.is_negative() {
        return Err(CsvAmountError::Negative);
    }
    Ok(cents)
}

/// Parses common CSV date formats into a [`NaiveDate`].
pub fn parse_csv_date(raw: &str) -> Option<NaiveDate> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    const FORMATS: &[&str] = &[
        "%Y-%m-%d",
        "%Y/%m/%d",
        "%m/%d/%Y",
        "%m-%d-%Y",
        "%b %d, %Y",
        "%B %d, %Y",
        "%d %b %Y",
        "%d %B %Y",
    ];
    for fmt in FORMATS {
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Some(d);
        }
    }
    None
}

/// Resolves a CSV account reference against the company's accounts: exact
/// trimmed number first, then case-insensitive exact trimmed name.
pub fn resolve_account<'a>(ref_str: &str, accounts: &'a [AccountRef]) -> Option<&'a AccountRef> {
    let trimmed = ref_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(acct) = accounts.iter().find(|a| a.number.trim() == trimmed) {
        return Some(acct);
    }
    let lowered = trimmed.to_lowercase();
    accounts.iter().find(|a| a.name.trim().to_lowercase() == lowered)
}

/// Groups parsed CSV rows into candidate entries according to `mode`.
pub fn group_rows(rows: &[ParsedRow], mode: GroupingMode) -> Vec<Vec<ParsedRow>> {
    match mode {
        GroupingMode::EntryId => group_by_entry_id(rows),
        GroupingMode::SequentialBalance => group_by_sequential_balance(rows),
        GroupingMode::PerRowPairs => rows.chunks(2).map(|c| c.to_vec()).collect(),
        GroupingMode::ByDate => group_by_date(rows),
    }
}

fn group_by_entry_id(rows: &[ParsedRow]) -> Vec<Vec<ParsedRow>> {
    let mut index_by_key: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Vec<ParsedRow>> = Vec::new();
    for row in rows {
        let Some(ref key) = row.entry_id else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        if let Some(&idx) = index_by_key.get(key.as_str()) {
            groups[idx].push(row.clone());
        } else {
            let idx = groups.len();
            index_by_key.insert(key.as_str(), idx);
            groups.push(vec![row.clone()]);
        }
    }
    groups
}

fn group_by_sequential_balance(rows: &[ParsedRow]) -> Vec<Vec<ParsedRow>> {
    let mut groups: Vec<Vec<ParsedRow>> = Vec::new();
    let mut current: Vec<ParsedRow> = Vec::new();
    let mut running_debit: i64 = 0;
    let mut running_credit: i64 = 0;

    for row in rows {
        current.push(row.clone());
        let d = row
            .debit
            .as_deref()
            .and_then(|s| parse_csv_amount(s).ok())
            .unwrap_or(Cents::ZERO);
        let c = row
            .credit
            .as_deref()
            .and_then(|s| parse_csv_amount(s).ok())
            .unwrap_or(Cents::ZERO);
        running_debit = running_debit.saturating_add(d.0);
        running_credit = running_credit.saturating_add(c.0);

        if running_debit == running_credit && running_debit > 0 {
            groups.push(std::mem::take(&mut current));
            running_debit = 0;
            running_credit = 0;
        }
    }

    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

fn group_by_date(rows: &[ParsedRow]) -> Vec<Vec<ParsedRow>> {
    let mut index_by_key: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Vec<ParsedRow>> = Vec::new();
    for row in rows {
        let key = row.date.as_deref().unwrap_or("");
        if let Some(&idx) = index_by_key.get(key) {
            groups[idx].push(row.clone());
        } else {
            let idx = groups.len();
            index_by_key.insert(key, idx);
            groups.push(vec![row.clone()]);
        }
    }
    groups
}

fn format_signed_usd_diff(diff: Cents) -> String {
    let sign = if diff.0 > 0 { "+" } else { "-" };
    let abs = diff.0.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}

fn parse_line_amount(raw: Option<&str>, label_cap: &str, errors: &mut Vec<String>) -> Cents {
    let Some(val) = raw else {
        return Cents::ZERO;
    };
    match parse_csv_amount(val) {
        Ok(c) => c,
        Err(CsvAmountError::TooManyDecimals) => {
            errors.push(format!("{label_cap} '{val}' has more than 2 decimal places"));
            Cents::ZERO
        }
        Err(CsvAmountError::NotANumber) => {
            errors.push(format!("{label_cap} '{val}' is not a valid number"));
            Cents::ZERO
        }
        Err(CsvAmountError::Negative) => {
            errors.push(format!("{label_cap} '{val}' cannot be negative"));
            Cents::ZERO
        }
    }
}

fn resolve_entry_memo(group: &[ParsedRow]) -> Option<String> {
    // First non-empty entry_memo wins.
    if let Some(m) = group.iter().filter_map(|r| r.entry_memo.as_ref()).next() {
        return Some(m.clone());
    }
    // Otherwise, if all non-empty line memos are identical, use that shared memo.
    let mut unique: Vec<&str> = Vec::new();
    for m in group.iter().filter_map(|r| r.memo.as_deref()) {
        if !unique.contains(&m) {
            unique.push(m);
            if unique.len() > 1 {
                return None;
            }
        }
    }
    unique.first().map(|s| (*s).to_owned())
}

/// Groups rows, resolves accounts, and validates every candidate entry against
/// double-entry rules, `ledger_start_date`, and `today`.
pub fn build_preview(
    rows: &[ParsedRow],
    mode: GroupingMode,
    accounts: &[AccountRef],
    ledger_start_date: Option<NaiveDate>,
    today: NaiveDate,
) -> PreviewResult {
    let grouped = group_rows(rows, mode);
    let mut entries = Vec::with_capacity(grouped.len());
    let mut total_valid = 0usize;
    let mut total_invalid = 0usize;

    for (idx, group) in grouped.iter().enumerate() {
        let entry = build_preview_entry(group, idx, accounts, ledger_start_date, today);
        if entry.valid {
            total_valid += 1;
        } else {
            total_invalid += 1;
        }
        entries.push(entry);
    }

    PreviewResult {
        grouping_mode: mode,
        entries,
        total_valid,
        total_invalid,
    }
}

fn build_preview_entry(
    group: &[ParsedRow],
    group_index: usize,
    accounts: &[AccountRef],
    ledger_start_date: Option<NaiveDate>,
    today: NaiveDate,
) -> PreviewEntry {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut lines = Vec::with_capacity(group.len());

    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    let mut overflowed = false;

    for row in group {
        let mut line_errors = Vec::new();
        let account_ref = row.account.clone().unwrap_or_default();
        let resolved = resolve_account(&account_ref, accounts);
        match resolved {
            None => line_errors.push(format!("Account '{account_ref}' not found")),
            Some(acct) if !acct.active => {
                line_errors.push(format!("Account '{account_ref}' is inactive"));
            }
            Some(_) => {}
        }

        let debit = parse_line_amount(row.debit.as_deref(), "Debit", &mut line_errors);
        let credit = parse_line_amount(row.credit.as_deref(), "Credit", &mut line_errors);

        if debit.is_positive() && credit.is_positive() {
            line_errors.push("Line cannot have both debit and credit".to_owned());
        }

        match total_debits.checked_add(debit) {
            Some(sum) => total_debits = sum,
            None => overflowed = true,
        }
        match total_credits.checked_add(credit) {
            Some(sum) => total_credits = sum,
            None => overflowed = true,
        }

        errors.extend(line_errors.iter().cloned());

        lines.push(PreviewLine {
            row_number: row.row_number,
            account_ref,
            account_id: resolved.map(|a| a.id),
            account_number: resolved.map(|a| a.number.clone()),
            account_name: resolved.map(|a| a.name.clone()),
            debit,
            credit,
            memo: row.memo.clone(),
            errors: line_errors,
        });
    }

    if overflowed {
        errors.push("Line amounts overflow supported range".to_owned());
    }

    let difference = total_debits - total_credits;
    if !overflowed && !difference.is_zero() {
        errors.push(format!("Out of balance by {}", format_signed_usd_diff(difference)));
    }

    if lines.len() < 2 {
        errors.push("Entry must have at least 2 lines".to_owned());
    } else {
        let non_zero_count = lines
            .iter()
            .filter(|l| l.debit.is_positive() || l.credit.is_positive())
            .count();
        if non_zero_count < 2 && errors.is_empty() {
            errors.push("Entry must have at least 2 non-zero lines".to_owned());
        }
    }

    let entry_date = group.first().and_then(|r| r.date.as_deref()).and_then(parse_csv_date);
    if entry_date.is_none() {
        errors.push("Invalid or missing date".to_owned());
    }

    if let (Some(date), Some(start)) = (entry_date, ledger_start_date)
        && date < start
    {
        errors.push(format!("Date {date} is before ledger start date ({start})"));
    }

    // Warnings (matching Rails CsvJournalImporter messages).
    let debit_positive = lines.iter().filter(|l| l.debit.is_positive()).count();
    let credit_positive = lines.iter().filter(|l| l.credit.is_positive()).count();
    if debit_positive > 0 && credit_positive == 0 {
        warnings.push("All amounts are debits — possible debit/credit confusion".to_owned());
    } else if credit_positive > 0 && debit_positive == 0 {
        warnings.push("All amounts are credits — possible debit/credit confusion".to_owned());
    }

    let zero_rows = lines.iter().filter(|l| l.debit.is_zero() && l.credit.is_zero()).count();
    if zero_rows > 0 {
        warnings.push(format!("{zero_rows} row(s) with zero amounts"));
    }

    if let Some(date) = entry_date {
        if let Some(one_year_ago) = today.checked_sub_days(Days::new(365))
            && date < one_year_ago
        {
            warnings.push("Date is more than 1 year in the past".to_owned());
        } else if date > today {
            warnings.push("Date is in the future".to_owned());
        }
    }

    let memo = resolve_entry_memo(group);
    let valid = errors.is_empty();

    PreviewEntry {
        group_key: group_index.to_string(),
        date: entry_date,
        memo,
        lines,
        total_debits,
        total_credits,
        difference,
        errors,
        warnings,
        valid,
    }
}

/// Reports which periods already cover the valid preview entries and which
/// calendar-month periods would be auto-created on confirm.
pub fn analyze_periods(entries: &[PreviewEntry], existing_periods: &[ExistingPeriodRef]) -> PeriodAnalysis {
    let mut seen_existing: HashSet<Uuid> = HashSet::new();
    let mut existing: Vec<ExistingPeriodInfo> = Vec::new();
    let mut to_create_map: BTreeMap<NaiveDate, NewPeriodInfo> = BTreeMap::new();

    let mut dates: Vec<NaiveDate> = entries.iter().filter(|e| e.valid).filter_map(|e| e.date).collect();
    dates.sort();
    dates.dedup();

    for date in dates {
        if let Some(period) = existing_periods
            .iter()
            .find(|p| range_contains(p.start_date, p.end_date, date))
        {
            if seen_existing.insert(period.id) {
                existing.push(ExistingPeriodInfo {
                    id: period.id,
                    name: period.name.clone(),
                    start_date: period.start_date,
                    end_date: period.end_date,
                    status: period.status,
                });
            }
        } else {
            let cal = calendar_month_for(date);
            to_create_map.entry(cal.start_date).or_insert(NewPeriodInfo {
                name: cal.name,
                start_date: cal.start_date,
                end_date: cal.end_date,
            });
        }
    }

    existing.sort_by_key(|p| (p.start_date, p.id));

    PeriodAnalysis {
        existing,
        to_create: to_create_map.into_values().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn sample_accounts() -> Vec<AccountRef> {
        vec![
            AccountRef {
                id: Uuid::now_v7(),
                number: "1000".into(),
                name: "Cash".into(),
                active: true,
            },
            AccountRef {
                id: Uuid::now_v7(),
                number: "4000".into(),
                name: "Revenue".into(),
                active: true,
            },
            AccountRef {
                id: Uuid::now_v7(),
                number: "5000".into(),
                name: "Office Supplies".into(),
                active: true,
            },
            AccountRef {
                id: Uuid::now_v7(),
                number: "9999".into(),
                name: "Archived Account".into(),
                active: false,
            },
        ]
    }

    #[test]
    fn detects_comma_and_tab_delimiters_and_strips_bom() {
        assert_eq!(
            detect_delimiter("date,account,debit,credit\n2026-01-01,1000,10,0"),
            CsvDelimiter::Comma
        );
        assert_eq!(
            detect_delimiter("\u{feff}date\taccount\tdebit\tcredit\n2026-01-01\t1000\t10\t0"),
            CsvDelimiter::Tab
        );
        assert_eq!(detect_delimiter(""), CsvDelimiter::Comma);
    }

    #[test]
    fn maps_all_column_aliases_case_insensitively() {
        let csv = "\u{feff}JE_ID,Transaction_Date,ACCT_NO,DR,CR,Line_Memo,Entry_Description\n\
                   E1,2026-01-15,1000,100.00,,Deposit,Client payment\n\
                   E1,2026-01-15,4000,,100.00,Invoice 1,Client payment\n";
        let res = parse_csv(csv);
        assert_eq!(res.delimiter, CsvDelimiter::Comma);
        assert!(res.warnings.is_empty());
        assert_eq!(res.column_mapping.entry_id, Some(0));
        assert_eq!(res.column_mapping.date, Some(1));
        assert_eq!(res.column_mapping.account, Some(2));
        assert_eq!(res.column_mapping.debit, Some(3));
        assert_eq!(res.column_mapping.credit, Some(4));
        assert_eq!(res.column_mapping.memo, Some(5));
        assert_eq!(res.column_mapping.entry_memo, Some(6));
        assert_eq!(res.default_grouping_mode(), GroupingMode::EntryId);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0].row_number, 2);
        assert_eq!(res.rows[1].row_number, 3);

        // Secondary alias set
        let tsv = "group\ttxn_date\taccount_name\tdebit_amount\tcredit_amount\tnotes\tje_memo\n\
                   G1\t2026-01-15\tCash\t50\t\tn1\tem1\n";
        let res2 = parse_csv(tsv);
        assert_eq!(res2.delimiter, CsvDelimiter::Tab);
        assert_eq!(res2.column_mapping.entry_id, Some(0));
        assert_eq!(res2.column_mapping.date, Some(1));
        assert_eq!(res2.column_mapping.account, Some(2));
        assert_eq!(res2.column_mapping.debit, Some(3));
        assert_eq!(res2.column_mapping.credit, Some(4));
        assert_eq!(res2.column_mapping.memo, Some(5));
        assert_eq!(res2.column_mapping.entry_memo, Some(6));
    }

    #[test]
    fn reports_missing_required_column_warnings() {
        let res = parse_csv("foo,bar\n1,2\n");
        assert_eq!(res.warnings.len(), 3);
        assert!(res.warnings.contains(&"Required column 'date' not detected".to_owned()));
        assert!(
            res.warnings
                .contains(&"Required column 'account' not detected".to_owned())
        );
        assert!(
            res.warnings
                .contains(&"Neither 'debit' nor 'credit' column detected".to_owned())
        );
        assert_eq!(res.default_grouping_mode(), GroupingMode::SequentialBalance);
    }

    #[test]
    fn parses_quoted_fields_escaped_quotes_and_commas_in_amounts() {
        let csv = "date,account,debit,credit,memo\r\n\
                   2026-01-15,1000,\"$1,234.56\",,\"Payment, \"\"Net 30\"\"\"\r\n\
                   2026-01-15,4000,,\"$1,234.56\",\"Payment, \"\"Net 30\"\"\"\r\n";
        let res = parse_csv(csv);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0].debit.as_deref(), Some("$1,234.56"));
        assert_eq!(res.rows[0].memo.as_deref(), Some("Payment, \"Net 30\""));
    }

    #[test]
    fn parses_amounts_through_cents_and_refuses_bad_values() {
        assert_eq!(parse_csv_amount(""), Ok(Cents::ZERO));
        assert_eq!(parse_csv_amount("   "), Ok(Cents::ZERO));
        assert_eq!(parse_csv_amount("12"), Ok(Cents(1200)));
        assert_eq!(parse_csv_amount("12.3"), Ok(Cents(1230)));
        assert_eq!(parse_csv_amount("12.34"), Ok(Cents(1234)));
        assert_eq!(parse_csv_amount("$1,234.56"), Ok(Cents(123_456)));
        assert_eq!(parse_csv_amount("0.00"), Ok(Cents::ZERO));

        assert_eq!(parse_csv_amount("12.345"), Err(CsvAmountError::TooManyDecimals));
        assert_eq!(parse_csv_amount("$1,234.5678"), Err(CsvAmountError::TooManyDecimals));
        assert_eq!(parse_csv_amount("-10.00"), Err(CsvAmountError::Negative));
        assert_eq!(parse_csv_amount("abc"), Err(CsvAmountError::NotANumber));
        assert_eq!(parse_csv_amount("12."), Err(CsvAmountError::NotANumber));
        assert_eq!(parse_csv_amount(".50"), Err(CsvAmountError::NotANumber));
        assert_eq!(parse_csv_amount("$"), Err(CsvAmountError::NotANumber));
    }

    #[test]
    fn parses_common_date_formats() {
        assert_eq!(parse_csv_date("2026-01-15"), Some(d(2026, 1, 15)));
        assert_eq!(parse_csv_date("2026/01/15"), Some(d(2026, 1, 15)));
        assert_eq!(parse_csv_date("01/15/2026"), Some(d(2026, 1, 15)));
        assert_eq!(parse_csv_date("1/5/2026"), Some(d(2026, 1, 5)));
        assert_eq!(parse_csv_date("Jan 15, 2026"), Some(d(2026, 1, 15)));
        assert_eq!(parse_csv_date("January 15, 2026"), Some(d(2026, 1, 15)));
        assert_eq!(parse_csv_date("not-a-date"), None);
        assert_eq!(parse_csv_date(""), None);
    }

    #[test]
    fn resolves_accounts_by_exact_number_then_case_insensitive_name() {
        let mut accounts = sample_accounts();
        // Add an account whose name equals another account's number to verify priority.
        let special_id = Uuid::now_v7();
        accounts.push(AccountRef {
            id: special_id,
            number: "8000".into(),
            name: "1000".into(),
            active: true,
        });

        // Number wins over name
        assert_eq!(resolve_account("1000", &accounts).unwrap().id, accounts[0].id);
        assert_eq!(resolve_account(" 1000 ", &accounts).unwrap().id, accounts[0].id);
        // Case-insensitive name
        assert_eq!(
            resolve_account("office supplies", &accounts).unwrap().id,
            accounts[2].id
        );
        assert_eq!(resolve_account("CASH", &accounts).unwrap().id, accounts[0].id);
        // Unknown
        assert!(resolve_account("unknown", &accounts).is_none());
        assert!(resolve_account("", &accounts).is_none());
    }

    #[test]
    fn grouping_modes_work_as_specified() {
        let csv_id = "entry_id,date,account,debit,credit\n\
                      B,2026-01-10,1000,100,\n\
                      A,2026-01-11,1000,50,\n\
                      B,2026-01-10,4000,,100\n\
                      A,2026-01-11,4000,,50\n";
        let parsed = parse_csv(csv_id);
        let groups = group_rows(&parsed.rows, GroupingMode::EntryId);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0].entry_id.as_deref(), Some("B"));
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1][0].entry_id.as_deref(), Some("A"));
        assert_eq!(groups[1].len(), 2);

        // Sequential balance: 3-line entry followed by 2-line entry
        let csv_seq = "date,account,debit,credit\n\
                       2026-01-10,1000,100,\n\
                       2026-01-10,5000,50,\n\
                       2026-01-10,4000,,150\n\
                       2026-01-11,1000,20,\n\
                       2026-01-11,4000,,20\n";
        let parsed_seq = parse_csv(csv_seq);
        let seq_groups = group_rows(&parsed_seq.rows, GroupingMode::SequentialBalance);
        assert_eq!(seq_groups.len(), 2);
        assert_eq!(seq_groups[0].len(), 3);
        assert_eq!(seq_groups[1].len(), 2);

        // Per-row pairs
        let pair_groups = group_rows(&parsed_seq.rows, GroupingMode::PerRowPairs);
        assert_eq!(pair_groups.len(), 3);
        assert_eq!(pair_groups[0].len(), 2);
        assert_eq!(pair_groups[1].len(), 2);
        assert_eq!(pair_groups[2].len(), 1);

        // By date
        let date_groups = group_rows(&parsed_seq.rows, GroupingMode::ByDate);
        assert_eq!(date_groups.len(), 2);
        assert_eq!(date_groups[0].len(), 3);
        assert_eq!(date_groups[1].len(), 2);
    }

    #[test]
    fn validates_entries_errors_warnings_and_entry_memo() {
        let accounts = sample_accounts();
        let today = d(2026, 6, 15);
        let start = Some(d(2026, 1, 1));

        // 1. Valid entry with shared line memo fallback
        let csv = "entry_id,date,account,debit,credit,memo\n\
                   1,2026-02-01,1000,$500.00,,Shared memo\n\
                   1,2026-02-01,revenue,,$500.00,Shared memo\n\
                   2,2025-12-15,9999,10.00,,Before start & inactive\n\
                   2,2025-12-15,missing,5.123,,Bad decimals & missing\n\
                   3,2026-07-01,1000,100.00,,Future all-debits\n\
                   3,2026-07-01,4000,0,0,Zero row\n\
                   4,2024-01-01,1000,25.00,,Old single line\n";
        let parsed = parse_csv(csv);
        let preview = build_preview(&parsed.rows, GroupingMode::EntryId, &accounts, start, today);

        assert_eq!(preview.entries.len(), 4);
        assert_eq!(preview.total_valid, 1);
        assert_eq!(preview.total_invalid, 3);

        // Entry 1: valid, shared memo
        let e0 = &preview.entries[0];
        assert!(e0.valid);
        assert_eq!(e0.memo.as_deref(), Some("Shared memo"));
        assert_eq!(e0.total_debits, Cents(50_000));
        assert_eq!(e0.total_credits, Cents(50_000));
        assert_eq!(e0.difference, Cents::ZERO);

        // Entry 2: inactive account, unknown account, >2 decimals, out of balance (+$10.00), before start date
        let e1 = &preview.entries[1];
        assert!(!e1.valid);
        assert!(e1.errors.iter().any(|m| m.contains("Account '9999' is inactive")));
        assert!(e1.errors.iter().any(|m| m.contains("Account 'missing' not found")));
        assert!(e1.errors.iter().any(|m| m.contains("has more than 2 decimal places")));
        assert!(e1.errors.iter().any(|m| m == "Out of balance by +$10.00"));
        assert!(
            e1.errors
                .iter()
                .any(|m| m == "Date 2025-12-15 is before ledger start date (2026-01-01)")
        );

        // Entry 3: all debits warning, zero row warning, future date warning
        let e2 = &preview.entries[2];
        assert!(!e2.valid);
        assert!(
            e2.warnings
                .contains(&"All amounts are debits — possible debit/credit confusion".to_owned())
        );
        assert!(e2.warnings.contains(&"1 row(s) with zero amounts".to_owned()));
        assert!(e2.warnings.contains(&"Date is in the future".to_owned()));

        // Entry 4: fewer than 2 lines, >1 year in past warning
        let e3 = &preview.entries[3];
        assert!(!e3.valid);
        assert!(e3.errors.contains(&"Entry must have at least 2 lines".to_owned()));
        assert!(e3.warnings.contains(&"Date is more than 1 year in the past".to_owned()));
    }

    #[test]
    fn validates_all_credits_negative_diff_both_sides_zero_only_and_memo_rules() {
        let accounts = sample_accounts();
        let today = d(2026, 6, 15);

        let csv = "entry_id,date,account,debit,credit,memo,entry_memo\n\
                   1,2026-02-01,1000,,25.50,L1,\n\
                   1,2026-02-01,4000,,10.00,L2,\n\
                   2,2026-02-01,1000,10.00,10.00,Both,Explicit header\n\
                   2,2026-02-01,4000,,10.00,Other,\n\
                   3,2026-02-01,1000,0,0,Z1,\n\
                   3,2026-02-01,4000,0,0,Z2,\n\
                   4,2026-02-01,1000,15.00,,Diff A,\n\
                   4,2026-02-01,4000,,15.00,Diff B,\n";
        let parsed = parse_csv(csv);
        let preview = build_preview(&parsed.rows, GroupingMode::EntryId, &accounts, None, today);

        // Entry 1: all credits warning + negative diff (-$35.50)
        let e0 = &preview.entries[0];
        assert!(!e0.valid);
        assert!(e0.errors.contains(&"Out of balance by -$35.50".to_owned()));
        assert!(
            e0.warnings
                .contains(&"All amounts are credits — possible debit/credit confusion".to_owned())
        );

        // Entry 2: line with both debit and credit + entry_memo overrides differing line memos
        let e1 = &preview.entries[1];
        assert!(!e1.valid);
        assert_eq!(e1.memo.as_deref(), Some("Explicit header"));
        assert!(e1.errors.contains(&"Line cannot have both debit and credit".to_owned()));

        // Entry 3: all zero rows -> invalid
        let e2 = &preview.entries[2];
        assert!(!e2.valid);
        assert!(
            e2.errors
                .contains(&"Entry must have at least 2 non-zero lines".to_owned())
        );
        assert!(e2.warnings.contains(&"2 row(s) with zero amounts".to_owned()));

        // Entry 4: valid, differing line memos with no entry_memo -> memo is None
        let e3 = &preview.entries[3];
        assert!(e3.valid);
        assert_eq!(e3.memo, None);
    }

    #[test]
    fn analyzes_existing_and_to_create_periods() {
        let accounts = sample_accounts();
        let csv = "entry_id,date,account,debit,credit\n\
                   1,2026-01-10,1000,100,\n\
                   1,2026-01-10,4000,,100\n\
                   2,2026-02-15,1000,200,\n\
                   2,2026-02-15,4000,,200\n\
                   3,2026-03-20,1000,300,\n\
                   3,2026-03-20,4000,,300\n";
        let parsed = parse_csv(csv);
        let preview = build_preview(&parsed.rows, GroupingMode::EntryId, &accounts, None, d(2026, 6, 1));

        let jan_id = Uuid::now_v7();
        let existing = vec![ExistingPeriodRef {
            id: jan_id,
            name: "January 2026".into(),
            start_date: d(2026, 1, 1),
            end_date: d(2026, 1, 31),
            status: PeriodStatus::Closed,
        }];

        let analysis = analyze_periods(&preview.entries, &existing);
        assert_eq!(analysis.existing.len(), 1);
        assert_eq!(analysis.existing[0].id, jan_id);
        assert_eq!(analysis.existing[0].status, PeriodStatus::Closed);
        assert_eq!(analysis.to_create.len(), 2);
        assert_eq!(analysis.to_create[0].name, "February 2026");
        assert_eq!(analysis.to_create[1].name, "March 2026");
    }

    #[test]
    fn blob_key_is_scoped_by_company_and_upload_id() {
        let company_id = Uuid::now_v7();
        let upload_a = Uuid::now_v7();
        let upload_b = Uuid::now_v7();
        let key_a = blob_key(company_id, upload_a);
        let key_b = blob_key(company_id, upload_b);
        assert_ne!(key_a, key_b);
        assert_eq!(key_a, format!("companies/{company_id}/csv_uploads/{upload_a}.csv"));
    }

    proptest! {
        #[test]
        fn sequential_balance_valid_entries_always_balance(
            amounts in prop::collection::vec(1i64..100_000_000, 1..15)
        ) {
            let accounts = sample_accounts();
            let mut csv = String::from("date,account,debit,credit\n");
            for amt in &amounts {
                let c = Cents(*amt);
                csv.push_str(&format!("2026-02-10,1000,{c},\n"));
                csv.push_str(&format!("2026-02-10,4000,,{c}\n"));
            }
            let parsed = parse_csv(&csv);
            let preview = build_preview(
                &parsed.rows,
                GroupingMode::SequentialBalance,
                &accounts,
                None,
                d(2026, 3, 1),
            );
            prop_assert_eq!(preview.entries.len(), amounts.len());
            prop_assert_eq!(preview.total_valid, amounts.len());
            prop_assert_eq!(preview.total_invalid, 0);
            for entry in &preview.entries {
                prop_assert!(entry.valid);
                prop_assert_eq!(entry.total_debits, entry.total_credits);
                prop_assert_eq!(entry.difference, Cents::ZERO);
            }
        }

        #[test]
        fn formatted_cents_round_trip_through_csv_amount(v in 0i64..1_000_000_000_000i64) {
            let formatted = format!("${}", Cents(v));
            prop_assert_eq!(parse_csv_amount(&formatted), Ok(Cents(v)));
        }
    }
}
