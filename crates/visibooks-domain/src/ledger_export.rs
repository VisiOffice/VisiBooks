//! Pure ledger export archive (format v2) rules, CSV escaping, RFC 4180
//! serialization/parsing, integrity verification, and manifest generation.
//!
//! No I/O, no clock, and no database. The server crate loads a company snapshot
//! inside a `REPEATABLE READ, READ ONLY` transaction, passes the snapshot and
//! live report outputs into [`build_export_files`], and packs the returned
//! files into a ZIP archive.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, NormalBalance};
use crate::general_ledger::{self, AccountGeneralLedger, PostedDetailLine};
use crate::ledger::{
    self, AccountTotals, EntryKind, EntrySource, EntryStatus, EntryType, PostedLine, Side, TrialBalance,
    TrialBalanceAccount,
};
use crate::period::PeriodStatus;

/// Export format for `ledger_export.create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    /// Verified format-v2 multi-CSV ZIP archive (default).
    #[default]
    Archive,
    /// Single deterministic UTF-8 `.beancount` text file.
    Beancount,
}

impl ExportFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExportFormat::Archive => "archive",
            ExportFormat::Beancount => "beancount",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "archive" => Some(ExportFormat::Archive),
            "beancount" => Some(ExportFormat::Beancount),
            _ => None,
        }
    }
}

/// Archive format identifier recorded in `manifest.json`.
pub const FORMAT_NAME: &str = "visibooks-ledger";

/// Archive format version (v2: unified inclusion rule keeping reversed pairs
/// on their own dates and keeping inactive accounts in the trial balance).
pub const FORMAT_VERSION: u32 = 2;

/// Maximum rows permitted per source table before refusing with `export_too_large`.
pub const MAX_ROWS_PER_TABLE: usize = 100_000;

/// Maximum expanded source bytes permitted across all source tables (64 MiB).
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum total uncompressed archive bytes permitted (64 MiB).
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Default presigned download URL lifetime in seconds (1 hour).
pub const DOWNLOAD_URL_TTL_SECS: u64 = 3600;

/// Default and maximum number of past exports returned by `ledger_export.list`.
pub const LIST_DEFAULT_LIMIT: i64 = 50;
pub const LIST_MAX_LIMIT: i64 = 200;

/// Allowlisted columns for `accounts.csv`.
pub const ACCOUNT_COLUMNS: &[&str] = &[
    "id",
    "number",
    "name",
    "account_type",
    "normal_balance",
    "active",
    "parent_id",
    "sub_type",
];

/// Allowlisted columns for `periods.csv`.
pub const PERIOD_COLUMNS: &[&str] = &["id", "name", "start_date", "end_date", "status"];

/// Allowlisted columns for `journal_entries.csv`.
pub const JOURNAL_ENTRY_COLUMNS: &[&str] = &[
    "id",
    "period_id",
    "entry_date",
    "memo",
    "status",
    "entry_type",
    "kind",
    "source",
    "posted_at",
    "reversal_of_id",
    "reversed_by_id",
    "adjusts_entry_id",
    "adjustment_reason",
];

/// Allowlisted columns for `journal_lines.csv`.
pub const JOURNAL_LINE_COLUMNS: &[&str] = &[
    "id",
    "journal_entry_id",
    "account_id",
    "position",
    "memo",
    "debit_amount_minor",
    "credit_amount_minor",
];

/// Allowlisted columns for `trial_balance.csv`.
pub const TRIAL_BALANCE_COLUMNS: &[&str] = &[
    "account_id",
    "account_number",
    "account_name",
    "account_type",
    "normal_balance",
    "active",
    "debit_total_minor",
    "credit_total_minor",
    "balance_minor",
];

/// Allowlisted columns for `general_ledger.csv`.
pub const GENERAL_LEDGER_COLUMNS: &[&str] = &[
    "account_id",
    "id",
    "journal_entry_id",
    "entry_date",
    "entry_type",
    "status",
    "memo",
    "debit_minor",
    "credit_minor",
    "running_balance_minor",
];

/// Allowlisted columns for `general_ledger_balances.csv`.
pub const GENERAL_LEDGER_BALANCES_COLUMNS: &[&str] = &["account_id", "opening_balance_minor", "closing_balance_minor"];

/// Standard exclusions documented in `manifest.json`.
pub const EXCLUSIONS: &[&str] = &[
    "drafts",
    "bills",
    "invoices",
    "payments",
    "reconciliations",
    "attachments",
    "segments",
    "cash_basis",
    "consolidation",
];

/// Complete human-readable reader contract shipped inside every v2 ZIP archive.
pub const README_V2: &str = "\
VisiBooks ledger export — format version 2

Open this ZIP with any archive tool. No VisiBooks subscription or software
is required. This financial-data copy cannot be revoked after downloading.
It is a ledger snapshot, NOT a complete business backup or restore file.

UTF-8 CSV files have headers and CRLF record separators. IDs are canonical
lowercase UUIDv7 strings; amounts are base-10 integers in currency minor units
(cents), never floats. Dates are ISO 8601 (YYYY-MM-DD) and timestamps are
UTC ISO 8601 with microsecond precision (YYYY-MM-DDTHH:MM:SS.ffffffZ).
Empty unquoted cells mean null; quoted empty (\"\") means an empty string.

Spreadsheet safety and escaping:
Account numbers (accounts.csv `number` and trial_balance.csv `account_number`)
ALWAYS have ONE leading apostrophe to preserve leading zeros. Other text is
prefixed with ONE leading apostrophe only if it starts with an apostrophe ('),
tab, CR, LF, or a formula operator (= + - @), including after leading
whitespace. Ordinary labels (such as `posted`, `asset`, `debit`) remain plain.
Numbers, booleans, dates, timestamps, and UUIDs are never prefixed.
To recover original text from any text or account-number cell, remove at most
one leading apostrophe. Do not unescape before opening untrusted text in a
spreadsheet. Import account numbers as text to preserve leading zeros.

Source tables:
- accounts.csv: all accounts, including inactive ones, normal balance, parent,
  and sub_type.
- periods.csv: all accounting periods and their open/closed state.
- journal_entries.csv and journal_lines.csv: all posted AND reversed entries,
  including reversing, future-dated, opening, closing, and linked adjusting
  entries. Drafts are excluded. Foreign IDs join records within this archive.
  Parent account and reversal/adjustment IDs are nullable links.

Reports (format v2 unified inclusion rule):
Reports are ACCRUAL, unsegmented, through manifest.reports.as_of (UTC date of
snapshot.taken_at). Unlike format v1, v2 uses one consistent ledger-wide
inclusion rule across trial_balance.csv, general_ledger.csv, and
general_ledger_balances.csv:
- Include all posted AND reversed entries (status IN ('posted', 'reversed'))
  of every entry_type (standard, adjusting, closing, reversing), each counted
  on its own entry_date <= as_of. Drafts and future-dated entries are excluded.
- Same-date reversals cancel to zero; later-date void-reversals preserve
  closed-period historical balances.
- Inactive accounts with eligible activity on or before as_of are INCLUDED in
  trial_balance.csv (never dropped), with an explicit `active` column.
- Trial balance rows are ordered by (account_number, account_id).
- General ledger rows are grouped by account (in accounts.csv order) and
  ordered within each account by (entry_date, line id). Line memos fall back
  to the entry memo when the line memo is null or blank. Opening balances are
  zero because the range starts at the earliest eligible entry on or before
  as_of (or as_of when the ledger is empty). Signed balances follow each
  account's normal_balance.
- Because reversed pairs and inactive accounts are handled consistently, any
  balanced ledger produces an in-balance trial balance with difference_minor=0.
  No balancing plug is ever added.

Verification:
Both reports are independently recomputed from the exported source rows and
compared to live report calculations inside the same PostgreSQL
REPEATABLE READ, READ ONLY transaction. Any discrepancy aborts the export.
manifest.snapshot identifies that point in time; database_snapshot is
diagnostic, not a sync cursor. manifest.files lists exact uncompressed byte
counts, SHA-256 hashes, row counts, and ordered columns for every other file
in the archive. manifest.json is not self-hashed or signed.

NOT INCLUDED: drafts, segments, bills, invoices, payment objects,
reconciliations, attachments, cash-basis reports, or consolidation. Their
posted ledger effects are included. No credentials or private settings are
exported. This format is independent of the live database schema;
incompatible changes require a new format version.
";

/// Limits enforced when building an export archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportLimits {
    pub max_rows_per_table: usize,
    pub max_source_bytes: usize,
    pub max_output_bytes: usize,
}

impl Default for ExportLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl ExportLimits {
    pub const DEFAULT: Self = Self {
        max_rows_per_table: MAX_ROWS_PER_TABLE,
        max_source_bytes: MAX_SOURCE_BYTES,
        max_output_bytes: MAX_OUTPUT_BYTES,
    };
}

/// Builds the object storage key for a ledger export ZIP archive.
pub fn blob_key(company_id: Uuid, export_id: Uuid) -> String {
    format!("companies/{company_id}/ledger_exports/{export_id}.zip")
}

/// Builds the download filename for a ledger export ZIP archive.
pub fn archive_filename(company_id: Uuid, as_of: NaiveDate) -> String {
    format!("visibooks-ledger-{company_id}-{as_of}.zip")
}

/// Formats a UTC timestamp in ISO 8601 with microsecond precision
/// (`YYYY-MM-DDTHH:MM:SS.ffffffZ`).
pub fn format_iso_timestamp(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Returns `true` if a non-account-number text cell requires a leading
/// apostrophe for spreadsheet formula-injection safety or reversibility.
///
/// Triggers when `value` starts with `'`, `\t`, `\r`, `\n`, or (optionally
/// after leading Unicode whitespace) one of `=`, `+`, `-`, `@`.
pub fn needs_spreadsheet_escape(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    if matches!(first, '\'' | '\t' | '\r' | '\n') {
        return true;
    }
    let trimmed = value.trim_start_matches(char::is_whitespace);
    matches!(trimmed.chars().next(), Some('=' | '+' | '-' | '@'))
}

/// Escapes a CSV text cell according to VisiBooks ledger export rules.
///
/// When `force_prefix` is `true` (used for account numbers), a single leading
/// apostrophe is always prepended. Otherwise it is prepended only when
/// [`needs_spreadsheet_escape`] returns `true`.
///
/// Reversible for every UTF-8 string via [`unescape_csv_text`].
pub fn escape_csv_text(value: &str, force_prefix: bool) -> String {
    if force_prefix || needs_spreadsheet_escape(value) {
        let mut out = String::with_capacity(value.len() + 1);
        out.push('\'');
        out.push_str(value);
        out
    } else {
        value.to_owned()
    }
}

/// Removes at most one leading apostrophe from an exported text or
/// account-number CSV cell, recovering the original unescaped string.
pub fn unescape_csv_text(cell: &str) -> &str {
    cell.strip_prefix('\'').unwrap_or(cell)
}

/// Strongly typed CSV cell so escaping applies only to text / account numbers
/// and never to numbers, booleans, dates, timestamps, UUIDs, or enum labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsvCell {
    Null,
    Int(i64),
    Bool(bool),
    Date(NaiveDate),
    Timestamp(DateTime<Utc>),
    Uuid(Uuid),
    Label(&'static str),
    AccountNumber(String),
    Text(String),
}

impl CsvCell {
    pub fn opt_text(v: Option<String>) -> Self {
        match v {
            Some(s) => CsvCell::Text(s),
            None => CsvCell::Null,
        }
    }

    pub fn opt_uuid(v: Option<Uuid>) -> Self {
        match v {
            Some(id) => CsvCell::Uuid(id),
            None => CsvCell::Null,
        }
    }

    pub fn opt_timestamp(v: Option<DateTime<Utc>>) -> Self {
        match v {
            Some(ts) => CsvCell::Timestamp(ts),
            None => CsvCell::Null,
        }
    }

    pub fn opt_label(v: Option<&'static str>) -> Self {
        match v {
            Some(s) => CsvCell::Label(s),
            None => CsvCell::Null,
        }
    }
}

fn write_rfc4180_field(out: &mut String, field: &str) {
    if field.is_empty() {
        // Explicit quoted empty string distinguishes Some("") from Null (unquoted empty).
        out.push_str("\"\"");
        return;
    }
    let needs_quotes = field.bytes().any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'));
    if !needs_quotes {
        out.push_str(field);
        return;
    }
    out.push('"');
    for ch in field.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

/// Serializes `columns` and `rows` to a UTF-8, CRLF-terminated RFC 4180 CSV.
pub fn write_csv(columns: &[&str], rows: &[Vec<CsvCell>]) -> String {
    let mut out = String::new();
    for (i, col) in columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_rfc4180_field(&mut out, col);
    }
    out.push_str("\r\n");

    for row in rows {
        debug_assert_eq!(row.len(), columns.len(), "CSV row length must match column count");
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match cell {
                CsvCell::Null => {}
                CsvCell::Int(n) => {
                    let _ = write!(out, "{n}");
                }
                CsvCell::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                CsvCell::Date(d) => {
                    let _ = write!(out, "{d}");
                }
                CsvCell::Timestamp(ts) => {
                    out.push_str(&format_iso_timestamp(*ts));
                }
                CsvCell::Uuid(id) => {
                    let _ = write!(out, "{id}");
                }
                CsvCell::Label(s) => write_rfc4180_field(&mut out, s),
                CsvCell::AccountNumber(s) => {
                    let escaped = escape_csv_text(s, true);
                    write_rfc4180_field(&mut out, &escaped);
                }
                CsvCell::Text(s) => {
                    let escaped = escape_csv_text(s, false);
                    write_rfc4180_field(&mut out, &escaped);
                }
            }
        }
        out.push_str("\r\n");
    }

    out
}

/// Errors returned by [`parse_csv`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CsvParseError {
    #[error("CSV is empty (missing header row)")]
    Empty,
    #[error("unterminated quoted CSV field")]
    UnterminatedQuote,
    #[error("unexpected character after closing quote in CSV")]
    UnexpectedAfterQuote,
    #[error("CSV row {row} has {got} columns, expected {expected}")]
    ColumnCountMismatch { row: usize, got: usize, expected: usize },
}

/// Parsed RFC 4180 CSV: `(headers, rows)` where each cell is `None` for an
/// unquoted empty cell and `Some(s)` for a quoted or non-empty cell.
pub type ParsedCsv = (Vec<String>, Vec<Vec<Option<String>>>);

/// Parses an RFC 4180 CSV into `(headers, rows)`, distinguishing unquoted empty
/// cells (`None`) from quoted empty cells (`Some("")`).
pub fn parse_csv(input: &str) -> Result<ParsedCsv, CsvParseError> {
    if input.is_empty() {
        return Err(CsvParseError::Empty);
    }

    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut raw_rows: Vec<Vec<Option<String>>> = Vec::new();

    while pos < bytes.len() {
        let mut row: Vec<Option<String>> = Vec::new();
        loop {
            if pos < bytes.len() && bytes[pos] == b'"' {
                pos += 1;
                let mut field = String::new();
                let mut closed = false;
                while pos < bytes.len() {
                    if bytes[pos] == b'"' {
                        if pos + 1 < bytes.len() && bytes[pos + 1] == b'"' {
                            field.push('"');
                            pos += 2;
                        } else {
                            pos += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let rest = &input[pos..];
                        let ch = rest.chars().next().expect("valid UTF-8");
                        field.push(ch);
                        pos += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(CsvParseError::UnterminatedQuote);
                }
                row.push(Some(field));
                if pos < bytes.len() {
                    match bytes[pos] {
                        b',' => {
                            pos += 1;
                            continue;
                        }
                        b'\r' => {
                            pos += 1;
                            if pos < bytes.len() && bytes[pos] == b'\n' {
                                pos += 1;
                            }
                            break;
                        }
                        b'\n' => {
                            pos += 1;
                            break;
                        }
                        _ => return Err(CsvParseError::UnexpectedAfterQuote),
                    }
                } else {
                    break;
                }
            } else {
                let start = pos;
                while pos < bytes.len() && !matches!(bytes[pos], b',' | b'\r' | b'\n') {
                    pos += 1;
                }
                let slice = &input[start..pos];
                if slice.is_empty() {
                    row.push(None);
                } else {
                    row.push(Some(slice.to_owned()));
                }
                if pos < bytes.len() {
                    match bytes[pos] {
                        b',' => {
                            pos += 1;
                            continue;
                        }
                        b'\r' => {
                            pos += 1;
                            if pos < bytes.len() && bytes[pos] == b'\n' {
                                pos += 1;
                            }
                            break;
                        }
                        b'\n' => {
                            pos += 1;
                            break;
                        }
                        _ => unreachable!(),
                    }
                } else {
                    break;
                }
            }
        }
        raw_rows.push(row);
    }

    if raw_rows.is_empty() {
        return Err(CsvParseError::Empty);
    }

    let header_row = raw_rows.remove(0);
    let headers: Vec<String> = header_row.into_iter().map(|c| c.unwrap_or_default()).collect();
    let expected = headers.len();

    for (idx, row) in raw_rows.iter().enumerate() {
        if row.len() != expected {
            return Err(CsvParseError::ColumnCountMismatch {
                row: idx + 2,
                got: row.len(),
                expected,
            });
        }
    }

    Ok((headers, raw_rows))
}

// ── Snapshot & Export Domain Models ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportCompany {
    pub id: Uuid,
    pub name: String,
    pub base_currency: String,
    pub fiscal_year_start_month: i16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
    pub parent_id: Option<Uuid>,
    pub sub_type: Option<AccountSubType>,
}

impl ExportAccount {
    pub fn to_trial_balance_account(&self) -> TrialBalanceAccount {
        TrialBalanceAccount {
            id: self.id,
            number: self.number.clone(),
            name: self.name.clone(),
            account_type: self.account_type,
            normal_balance: self.normal_balance,
            active: self.active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPeriod {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportJournalEntry {
    pub id: Uuid,
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub kind: EntryKind,
    pub source: EntrySource,
    pub posted_at: Option<DateTime<Utc>>,
    pub reversal_of_id: Option<Uuid>,
    pub reversed_by_id: Option<Uuid>,
    pub adjusts_entry_id: Option<Uuid>,
    pub adjustment_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportJournalLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub position: i32,
    pub memo: Option<String>,
    pub debit_amount_minor: Cents,
    pub credit_amount_minor: Cents,
}

impl ExportJournalLine {
    pub fn from_side_amount(
        id: Uuid,
        journal_entry_id: Uuid,
        account_id: Uuid,
        position: i32,
        memo: Option<String>,
        side: Side,
        amount: Cents,
    ) -> Self {
        let (debit_amount_minor, credit_amount_minor) = match side {
            Side::Debit => (amount, Cents::ZERO),
            Side::Credit => (Cents::ZERO, amount),
        };
        Self {
            id,
            journal_entry_id,
            account_id,
            position,
            memo,
            debit_amount_minor,
            credit_amount_minor,
        }
    }

    pub fn side_and_amount(&self) -> Result<(Side, Cents), LedgerExportError> {
        if self.debit_amount_minor.is_negative() || self.credit_amount_minor.is_negative() {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} has a negative amount",
                self.id
            )));
        }
        match (
            self.debit_amount_minor.is_positive(),
            self.credit_amount_minor.is_positive(),
        ) {
            (true, false) => Ok((Side::Debit, self.debit_amount_minor)),
            (false, true) => Ok((Side::Credit, self.credit_amount_minor)),
            _ => Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} must have strictly one positive side",
                self.id
            ))),
        }
    }
}

/// Full company snapshot captured inside one `REPEATABLE READ, READ ONLY` transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSnapshot {
    pub company: ExportCompany,
    pub accounts: Vec<ExportAccount>,
    pub periods: Vec<ExportPeriod>,
    pub journal_entries: Vec<ExportJournalEntry>,
    pub journal_lines: Vec<ExportJournalLine>,
}

/// Errors produced during ledger export verification or archive construction.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerExportError {
    #[error("export exceeds limit: {0}")]
    TooLarge(String),
    #[error("export integrity verification failed: {0}")]
    IntegrityMismatch(String),
}

impl LedgerExportError {
    pub const fn code(&self) -> &'static str {
        match self {
            LedgerExportError::TooLarge(_) => "export_too_large",
            LedgerExportError::IntegrityMismatch(_) => "export_integrity_mismatch",
        }
    }
}

/// Reports recomputed strictly from the exported source rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecomputedReports {
    pub from: NaiveDate,
    pub as_of: NaiveDate,
    pub trial_balance: TrialBalance,
    pub general_ledgers: Vec<AccountGeneralLedger>,
}

/// Verifies that all exported source rows are draft-free and referentially
/// closed within the company snapshot.
pub fn verify_referential_integrity(snapshot: &ExportSnapshot) -> Result<(), LedgerExportError> {
    let account_ids: HashSet<Uuid> = snapshot.accounts.iter().map(|a| a.id).collect();
    let period_ids: HashSet<Uuid> = snapshot.periods.iter().map(|p| p.id).collect();
    let entry_ids: HashSet<Uuid> = snapshot.journal_entries.iter().map(|e| e.id).collect();

    for acct in &snapshot.accounts {
        if let Some(parent_id) = acct.parent_id
            && !account_ids.contains(&parent_id)
        {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "account {} references unknown parent account {parent_id}",
                acct.id
            )));
        }
    }

    for entry in &snapshot.journal_entries {
        if entry.status == EntryStatus::Draft {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "draft journal entry {} appeared in export snapshot",
                entry.id
            )));
        }
        if !period_ids.contains(&entry.period_id) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal entry {} references period {} outside snapshot",
                entry.id, entry.period_id
            )));
        }
        for (field, target) in [
            ("reversal_of_id", entry.reversal_of_id),
            ("reversed_by_id", entry.reversed_by_id),
            ("adjusts_entry_id", entry.adjusts_entry_id),
        ] {
            if let Some(target_id) = target
                && !entry_ids.contains(&target_id)
            {
                return Err(LedgerExportError::IntegrityMismatch(format!(
                    "journal entry {} references {field} {target_id} outside snapshot",
                    entry.id
                )));
            }
        }
    }

    for line in &snapshot.journal_lines {
        if !entry_ids.contains(&line.journal_entry_id) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} references journal entry {} outside snapshot",
                line.id, line.journal_entry_id
            )));
        }
        if !account_ids.contains(&line.account_id) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} references account {} outside snapshot",
                line.id, line.account_id
            )));
        }
        line.side_and_amount()?;
    }

    Ok(())
}

/// Computes the earliest eligible report date (`entry_date <= as_of`), or
/// `as_of` when there are no eligible entries on or before `as_of`.
pub fn earliest_eligible_date(entries: &[ExportJournalEntry], as_of: NaiveDate) -> NaiveDate {
    entries
        .iter()
        .filter(|e| e.status != EntryStatus::Draft && e.entry_date <= as_of)
        .map(|e| e.entry_date)
        .min()
        .unwrap_or(as_of)
}

/// Independently recomputes the Trial Balance and per-account General Ledgers
/// strictly from the exported source rows using the canonical domain report
/// functions ([`ledger::trial_balance`] and
/// [`general_ledger::account_general_ledger`]).
pub fn recompute_reports(snapshot: &ExportSnapshot, as_of: NaiveDate) -> Result<RecomputedReports, LedgerExportError> {
    verify_referential_integrity(snapshot)?;

    let entries_by_id: HashMap<Uuid, &ExportJournalEntry> =
        snapshot.journal_entries.iter().map(|e| (e.id, e)).collect();
    let tb_accounts: Vec<TrialBalanceAccount> = snapshot
        .accounts
        .iter()
        .map(ExportAccount::to_trial_balance_account)
        .collect();

    let from = earliest_eligible_date(&snapshot.journal_entries, as_of);

    let mut posted_lines: Vec<PostedLine> = Vec::with_capacity(snapshot.journal_lines.len());
    let mut detail_lines_by_account: HashMap<Uuid, Vec<PostedDetailLine>> = HashMap::new();

    for line in &snapshot.journal_lines {
        let entry = entries_by_id[&line.journal_entry_id];
        let (side, amount) = line.side_and_amount()?;
        posted_lines.push(PostedLine {
            account_id: line.account_id,
            side,
            amount,
            date: entry.entry_date,
            status: entry.status,
            entry_type: entry.entry_type,
        });
        if entry.entry_date <= as_of {
            detail_lines_by_account
                .entry(line.account_id)
                .or_default()
                .push(PostedDetailLine {
                    id: line.id,
                    journal_entry_id: entry.id,
                    account_id: line.account_id,
                    entry_date: entry.entry_date,
                    side,
                    amount,
                    status: entry.status,
                    entry_type: entry.entry_type,
                    line_memo: line.memo.clone(),
                    entry_memo: entry.memo.clone(),
                    entry_contact_id: None,
                    position: line.position,
                });
        }
    }

    let trial_balance = ledger::trial_balance(&posted_lines, &tb_accounts, as_of)
        .map_err(|e| LedgerExportError::IntegrityMismatch(format!("trial balance recomputation failed: {e}")))?;

    let mut general_ledgers = Vec::with_capacity(tb_accounts.len());
    for acct in &tb_accounts {
        let acct_lines = detail_lines_by_account.get(&acct.id).map(Vec::as_slice).unwrap_or(&[]);
        let zero_opening = AccountTotals {
            account_id: acct.id,
            debit: Cents::ZERO,
            credit: Cents::ZERO,
        };
        let gl = general_ledger::account_general_ledger(acct, zero_opening, acct_lines, from, as_of, false).map_err(
            |e| {
                LedgerExportError::IntegrityMismatch(format!(
                    "general ledger recomputation failed for account {}: {e}",
                    acct.id
                ))
            },
        )?;
        general_ledgers.push(gl);
    }

    Ok(RecomputedReports {
        from,
        as_of,
        trial_balance,
        general_ledgers,
    })
}

/// Verifies that the recomputed reports from exported source rows exactly match
/// the live report outputs and are internally consistent (GL closing balances
/// match TB balances, opening balances are zero).
pub fn verify_reports_match(
    recomputed: &RecomputedReports,
    live_tb: &TrialBalance,
    live_gl: &[AccountGeneralLedger],
) -> Result<(), LedgerExportError> {
    if recomputed.trial_balance != *live_tb {
        return Err(LedgerExportError::IntegrityMismatch(
            "trial balance recomputed from exported rows differs from live report.trial_balance".into(),
        ));
    }
    if recomputed.general_ledgers != live_gl {
        return Err(LedgerExportError::IntegrityMismatch(
            "general ledger recomputed from exported rows differs from live report.general_ledger".into(),
        ));
    }

    let tb_by_account: HashMap<Uuid, Cents> = recomputed
        .trial_balance
        .accounts
        .iter()
        .map(|row| (row.account_id, row.balance))
        .collect();

    for gl in &recomputed.general_ledgers {
        if !gl.opening_balance.is_zero() {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "general ledger for account {} has non-zero opening balance {}",
                gl.account.id, gl.opening_balance
            )));
        }
        let expected_closing = tb_by_account.get(&gl.account.id).copied().unwrap_or(Cents::ZERO);
        if gl.closing_balance != expected_closing {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "general ledger closing balance {} differs from trial balance {} for account {}",
                gl.closing_balance, expected_closing, gl.account.id
            )));
        }
    }

    Ok(())
}

// ── Manifest & Archive Construction ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSnapshot {
    pub taken_at: String,
    pub database_snapshot: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestReports {
    pub basis: String,
    pub from: NaiveDate,
    pub as_of: NaiveDate,
    pub inclusion_rule: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestVerification {
    pub trial_balance_matches: bool,
    pub general_ledger_matches: bool,
    pub total_debits_minor: i64,
    pub total_credits_minor: i64,
    pub difference_minor: i64,
    pub in_balance: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportManifest {
    pub format: String,
    pub version: u32,
    pub export_id: Uuid,
    pub snapshot: ManifestSnapshot,
    pub company: ExportCompany,
    pub reports: ManifestReports,
    pub exclusions: Vec<String>,
    pub verification: ManifestVerification,
    pub files: BTreeMap<String, ManifestFile>,
}

/// Row counts per CSV file stored alongside export metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRowCounts {
    pub accounts: usize,
    pub periods: usize,
    pub journal_entries: usize,
    pub journal_lines: usize,
    pub trial_balance: usize,
    pub general_ledger: usize,
    pub general_ledger_balances: usize,
}

/// Verified, serialized archive files ready to be packed into a ZIP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltExport {
    pub export_id: Uuid,
    pub filename: String,
    pub as_of: NaiveDate,
    pub manifest: ExportManifest,
    pub row_counts: ExportRowCounts,
    pub uncompressed_bytes: usize,
    /// Ordered `(archive_path, raw_utf8_bytes)` entries to write into the ZIP.
    pub files: Vec<(String, Vec<u8>)>,
}

fn check_row_limit(table: &str, count: usize, max_rows: usize) -> Result<(), LedgerExportError> {
    if count > max_rows {
        return Err(LedgerExportError::TooLarge(format!(
            "table {table} has {count} rows, exceeding the limit of {max_rows} rows per table"
        )));
    }
    Ok(())
}

/// Verifies `snapshot` against `live_tb` and `live_gl`, enforces row and
/// uncompressed output size limits, serializes all 7 CSVs + `README.txt` +
/// `manifest.json`, and returns the complete archive file list.
pub fn build_export_files(
    export_id: Uuid,
    snapshot: &ExportSnapshot,
    live_tb: &TrialBalance,
    live_gl: &[AccountGeneralLedger],
    taken_at: DateTime<Utc>,
    database_snapshot: &str,
    limits: ExportLimits,
) -> Result<BuiltExport, LedgerExportError> {
    check_row_limit("accounts", snapshot.accounts.len(), limits.max_rows_per_table)?;
    check_row_limit("periods", snapshot.periods.len(), limits.max_rows_per_table)?;
    check_row_limit(
        "journal_entries",
        snapshot.journal_entries.len(),
        limits.max_rows_per_table,
    )?;
    check_row_limit("journal_lines", snapshot.journal_lines.len(), limits.max_rows_per_table)?;

    let as_of = taken_at.date_naive();
    let recomputed = recompute_reports(snapshot, as_of)?;
    verify_reports_match(&recomputed, live_tb, live_gl)?;

    let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(9);
    let mut manifest_files: BTreeMap<String, ManifestFile> = BTreeMap::new();
    let mut uncompressed_bytes: usize = 0;

    let mut push_file = |name: &str,
                         content: Vec<u8>,
                         rows: Option<usize>,
                         columns: Option<&[&str]>|
     -> Result<(), LedgerExportError> {
        uncompressed_bytes = uncompressed_bytes.saturating_add(content.len());
        if uncompressed_bytes > limits.max_output_bytes {
            return Err(LedgerExportError::TooLarge(format!(
                "uncompressed archive exceeds limit of {} bytes",
                limits.max_output_bytes
            )));
        }
        let sha256 = hex::encode(Sha256::digest(&content));
        if name != "manifest.json" {
            manifest_files.insert(
                name.to_owned(),
                ManifestFile {
                    rows,
                    columns: columns.map(|cols| cols.iter().map(|c| (*c).to_owned()).collect()),
                    bytes: content.len(),
                    sha256,
                },
            );
        }
        files.push((name.to_owned(), content));
        Ok(())
    };

    // 1. accounts.csv
    let account_rows: Vec<Vec<CsvCell>> = snapshot
        .accounts
        .iter()
        .map(|a| {
            vec![
                CsvCell::Uuid(a.id),
                CsvCell::AccountNumber(a.number.clone()),
                CsvCell::Text(a.name.clone()),
                CsvCell::Label(a.account_type.as_str()),
                CsvCell::Label(a.normal_balance.as_str()),
                CsvCell::Bool(a.active),
                CsvCell::opt_uuid(a.parent_id),
                CsvCell::opt_label(a.sub_type.map(AccountSubType::as_str)),
            ]
        })
        .collect();
    push_file(
        "accounts.csv",
        write_csv(ACCOUNT_COLUMNS, &account_rows).into_bytes(),
        Some(account_rows.len()),
        Some(ACCOUNT_COLUMNS),
    )?;

    // 2. periods.csv
    let period_rows: Vec<Vec<CsvCell>> = snapshot
        .periods
        .iter()
        .map(|p| {
            vec![
                CsvCell::Uuid(p.id),
                CsvCell::Text(p.name.clone()),
                CsvCell::Date(p.start_date),
                CsvCell::Date(p.end_date),
                CsvCell::Label(p.status.as_str()),
            ]
        })
        .collect();
    push_file(
        "periods.csv",
        write_csv(PERIOD_COLUMNS, &period_rows).into_bytes(),
        Some(period_rows.len()),
        Some(PERIOD_COLUMNS),
    )?;

    // 3. journal_entries.csv
    let entry_rows: Vec<Vec<CsvCell>> = snapshot
        .journal_entries
        .iter()
        .map(|e| {
            vec![
                CsvCell::Uuid(e.id),
                CsvCell::Uuid(e.period_id),
                CsvCell::Date(e.entry_date),
                CsvCell::opt_text(e.memo.clone()),
                CsvCell::Label(e.status.as_str()),
                CsvCell::Label(e.entry_type.as_str()),
                CsvCell::Label(e.kind.as_str()),
                CsvCell::Label(e.source.as_str()),
                CsvCell::opt_timestamp(e.posted_at),
                CsvCell::opt_uuid(e.reversal_of_id),
                CsvCell::opt_uuid(e.reversed_by_id),
                CsvCell::opt_uuid(e.adjusts_entry_id),
                CsvCell::opt_text(e.adjustment_reason.clone()),
            ]
        })
        .collect();
    push_file(
        "journal_entries.csv",
        write_csv(JOURNAL_ENTRY_COLUMNS, &entry_rows).into_bytes(),
        Some(entry_rows.len()),
        Some(JOURNAL_ENTRY_COLUMNS),
    )?;

    // 4. journal_lines.csv
    let line_rows: Vec<Vec<CsvCell>> = snapshot
        .journal_lines
        .iter()
        .map(|l| {
            vec![
                CsvCell::Uuid(l.id),
                CsvCell::Uuid(l.journal_entry_id),
                CsvCell::Uuid(l.account_id),
                CsvCell::Int(i64::from(l.position)),
                CsvCell::opt_text(l.memo.clone()),
                CsvCell::Int(l.debit_amount_minor.0),
                CsvCell::Int(l.credit_amount_minor.0),
            ]
        })
        .collect();
    push_file(
        "journal_lines.csv",
        write_csv(JOURNAL_LINE_COLUMNS, &line_rows).into_bytes(),
        Some(line_rows.len()),
        Some(JOURNAL_LINE_COLUMNS),
    )?;

    // 5. trial_balance.csv
    let tb_rows: Vec<Vec<CsvCell>> = recomputed
        .trial_balance
        .accounts
        .iter()
        .map(|r| {
            vec![
                CsvCell::Uuid(r.account_id),
                CsvCell::AccountNumber(r.account_number.clone()),
                CsvCell::Text(r.account_name.clone()),
                CsvCell::Label(r.account_type.as_str()),
                CsvCell::Label(r.normal_balance.as_str()),
                CsvCell::Bool(r.active),
                CsvCell::Int(r.debit_total.0),
                CsvCell::Int(r.credit_total.0),
                CsvCell::Int(r.balance.0),
            ]
        })
        .collect();
    push_file(
        "trial_balance.csv",
        write_csv(TRIAL_BALANCE_COLUMNS, &tb_rows).into_bytes(),
        Some(tb_rows.len()),
        Some(TRIAL_BALANCE_COLUMNS),
    )?;

    // 6. general_ledger.csv & 7. general_ledger_balances.csv
    let mut gl_rows: Vec<Vec<CsvCell>> = Vec::new();
    let mut gl_balance_rows: Vec<Vec<CsvCell>> = Vec::with_capacity(recomputed.general_ledgers.len());
    for gl in &recomputed.general_ledgers {
        for line in &gl.lines {
            gl_rows.push(vec![
                CsvCell::Uuid(gl.account.id),
                CsvCell::Uuid(line.id),
                CsvCell::Uuid(line.journal_entry_id),
                CsvCell::Date(line.entry_date),
                CsvCell::Label(line.entry_type.as_str()),
                CsvCell::Label(line.status.as_str()),
                CsvCell::opt_text(line.memo.clone()),
                CsvCell::Int(line.debit.0),
                CsvCell::Int(line.credit.0),
                CsvCell::Int(line.running_balance.0),
            ]);
        }
        gl_balance_rows.push(vec![
            CsvCell::Uuid(gl.account.id),
            CsvCell::Int(gl.opening_balance.0),
            CsvCell::Int(gl.closing_balance.0),
        ]);
    }
    push_file(
        "general_ledger.csv",
        write_csv(GENERAL_LEDGER_COLUMNS, &gl_rows).into_bytes(),
        Some(gl_rows.len()),
        Some(GENERAL_LEDGER_COLUMNS),
    )?;
    push_file(
        "general_ledger_balances.csv",
        write_csv(GENERAL_LEDGER_BALANCES_COLUMNS, &gl_balance_rows).into_bytes(),
        Some(gl_balance_rows.len()),
        Some(GENERAL_LEDGER_BALANCES_COLUMNS),
    )?;

    // 8. README.txt
    push_file("README.txt", README_V2.as_bytes().to_vec(), None, None)?;
    drop(push_file);

    let row_counts = ExportRowCounts {
        accounts: account_rows.len(),
        periods: period_rows.len(),
        journal_entries: entry_rows.len(),
        journal_lines: line_rows.len(),
        trial_balance: tb_rows.len(),
        general_ledger: gl_rows.len(),
        general_ledger_balances: gl_balance_rows.len(),
    };

    let manifest = ExportManifest {
        format: FORMAT_NAME.to_owned(),
        version: FORMAT_VERSION,
        export_id,
        snapshot: ManifestSnapshot {
            taken_at: format_iso_timestamp(taken_at),
            database_snapshot: database_snapshot.to_owned(),
        },
        company: snapshot.company.clone(),
        reports: ManifestReports {
            basis: "accrual".to_owned(),
            from: recomputed.from,
            as_of,
            inclusion_rule: "posted_and_reversed_all_types_on_entry_date".to_owned(),
        },
        exclusions: EXCLUSIONS.iter().map(|s| (*s).to_owned()).collect(),
        verification: ManifestVerification {
            trial_balance_matches: true,
            general_ledger_matches: true,
            total_debits_minor: recomputed.trial_balance.total_debits.0,
            total_credits_minor: recomputed.trial_balance.total_credits.0,
            difference_minor: recomputed.trial_balance.difference.0,
            in_balance: recomputed.trial_balance.in_balance,
        },
        files: manifest_files,
    };

    // 9. manifest.json (pretty-printed + trailing newline, not self-hashed)
    let mut manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| LedgerExportError::IntegrityMismatch(format!("failed to serialize manifest: {e}")))?;
    manifest_json.push('\n');
    let manifest_bytes = manifest_json.into_bytes();
    uncompressed_bytes = uncompressed_bytes.saturating_add(manifest_bytes.len());
    if uncompressed_bytes > limits.max_output_bytes {
        return Err(LedgerExportError::TooLarge(format!(
            "uncompressed archive exceeds limit of {} bytes",
            limits.max_output_bytes
        )));
    }
    files.push(("manifest.json".to_owned(), manifest_bytes));

    Ok(BuiltExport {
        export_id,
        filename: archive_filename(snapshot.company.id, as_of),
        as_of,
        manifest,
        row_counts,
        uncompressed_bytes,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 15, 14, 30, 0).unwrap()
    }

    fn sample_snapshot() -> ExportSnapshot {
        let cash_id = uid(10);
        let rev_id = uid(20);
        let period_id = uid(30);
        let entry_id = uid(40);
        ExportSnapshot {
            company: ExportCompany {
                id: uid(1),
                name: "Acme Test Co".into(),
                base_currency: "USD".into(),
                fiscal_year_start_month: 1,
            },
            accounts: vec![
                ExportAccount {
                    id: cash_id,
                    number: "0010".into(),
                    name: "=UNTRUSTED()".into(),
                    account_type: AccountType::Asset,
                    normal_balance: NormalBalance::Debit,
                    active: true,
                    parent_id: None,
                    sub_type: Some(AccountSubType::Cash),
                },
                ExportAccount {
                    id: rev_id,
                    number: "4000".into(),
                    name: "Sales Revenue".into(),
                    account_type: AccountType::Revenue,
                    normal_balance: NormalBalance::Credit,
                    active: true,
                    parent_id: None,
                    sub_type: Some(AccountSubType::Income),
                },
            ],
            periods: vec![ExportPeriod {
                id: period_id,
                name: "March 2026".into(),
                start_date: d(2026, 3, 1),
                end_date: d(2026, 3, 31),
                status: PeriodStatus::Open,
            }],
            journal_entries: vec![ExportJournalEntry {
                id: entry_id,
                period_id,
                entry_date: d(2026, 3, 10),
                memo: Some("Initial sale".into()),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
                kind: EntryKind::Normal,
                source: EntrySource::Manual,
                posted_at: Some(fixed_now()),
                reversal_of_id: None,
                reversed_by_id: None,
                adjusts_entry_id: None,
                adjustment_reason: None,
            }],
            journal_lines: vec![
                ExportJournalLine::from_side_amount(
                    uid(50),
                    entry_id,
                    cash_id,
                    1,
                    Some("'literal,\r\nwith Unicode £".into()),
                    Side::Debit,
                    Cents(10_000),
                ),
                ExportJournalLine::from_side_amount(uid(51), entry_id, rev_id, 2, None, Side::Credit, Cents(10_000)),
            ],
        }
    }

    #[test]
    fn escaping_handles_all_formula_control_and_account_number_cases() {
        // Account numbers are always prefixed.
        assert_eq!(escape_csv_text("0010", true), "'0010");
        assert_eq!(escape_csv_text("1000", true), "'1000");
        assert_eq!(escape_csv_text("'0010", true), "''0010");

        // Formula operators at start or after ASCII/Unicode whitespace.
        for raw in [
            "=SUM(A1)",
            "+1+1",
            "-2-2",
            "@SUM(1,2)",
            "  =CMD()",
            "   +1",
            " \t -5",
            "\u{00A0}=HYPERLINK()",
            "\u{3000}@FOO",
        ] {
            assert!(needs_spreadsheet_escape(raw), "expected escape for {raw:?}");
            let escaped = escape_csv_text(raw, false);
            assert_eq!(escaped, format!("'{raw}"));
            assert_eq!(unescape_csv_text(&escaped), raw);
        }

        // Control prefixes and literal leading apostrophe.
        for raw in ["'literal", "''double", "\tindented", "\rcr", "\nlf", "\r\ncrlf"] {
            assert!(needs_spreadsheet_escape(raw), "expected escape for {raw:?}");
            let escaped = escape_csv_text(raw, false);
            assert_eq!(escaped, format!("'{raw}"));
            assert_eq!(unescape_csv_text(&escaped), raw);
        }

        // Ordinary text, labels, leading space before normal letter, internal apostrophe, empty string.
        for plain in [
            "",
            "posted",
            "asset",
            "Cash",
            "  leading spaces then text",
            "O'Brien & Co",
            "100 + 200 = 300",
        ] {
            assert!(!needs_spreadsheet_escape(plain), "unexpected escape for {plain:?}");
            assert_eq!(escape_csv_text(plain, false), plain);
            assert_eq!(unescape_csv_text(plain), plain);
        }
    }

    #[test]
    fn csv_distinguishes_null_from_empty_string_and_uses_crlf() {
        let csv = write_csv(
            &["a", "b", "c", "d", "e"],
            &[vec![
                CsvCell::Null,
                CsvCell::Text(String::new()),
                CsvCell::Int(-500),
                CsvCell::Bool(false),
                CsvCell::Text("has, \"quotes\"\r\nand newline".into()),
            ]],
        );
        assert!(csv.ends_with("\r\n"));
        assert!(csv.starts_with("a,b,c,d,e\r\n,\"\",-500,false,\"has, \"\"quotes\"\"\r\nand newline\"\r\n"));

        let (headers, rows) = parse_csv(&csv).unwrap();
        assert_eq!(headers, vec!["a", "b", "c", "d", "e"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], None);
        assert_eq!(rows[0][1], Some(String::new()));
        assert_eq!(rows[0][2], Some("-500".into()));
        assert_eq!(rows[0][3], Some("false".into()));
        assert_eq!(rows[0][4], Some("has, \"quotes\"\r\nand newline".into()));
    }

    #[test]
    fn build_export_files_produces_verified_v2_archive_with_exact_hashes() {
        let snap = sample_snapshot();
        let recomputed = recompute_reports(&snap, fixed_now().date_naive()).unwrap();
        let built = build_export_files(
            uid(99),
            &snap,
            &recomputed.trial_balance,
            &recomputed.general_ledgers,
            fixed_now(),
            "42:42:",
            ExportLimits::DEFAULT,
        )
        .unwrap();

        assert_eq!(built.manifest.format, FORMAT_NAME);
        assert_eq!(built.manifest.version, FORMAT_VERSION);
        assert_eq!(built.files.len(), 9);
        assert_eq!(built.manifest.files.len(), 8);
        assert!(!built.manifest.files.contains_key("manifest.json"));
        assert!(built.manifest.verification.trial_balance_matches);
        assert!(built.manifest.verification.general_ledger_matches);
        assert!(built.manifest.verification.in_balance);
        assert_eq!(built.manifest.verification.total_debits_minor, 10_000);
        assert_eq!(built.manifest.verification.total_credits_minor, 10_000);
        assert_eq!(built.manifest.verification.difference_minor, 0);

        let by_name: HashMap<&str, &[u8]> = built.files.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        for (name, meta) in &built.manifest.files {
            let bytes = by_name[name.as_str()];
            assert_eq!(bytes.len(), meta.bytes);
            assert_eq!(hex::encode(Sha256::digest(bytes)), meta.sha256);
            if let Some(expected_rows) = meta.rows {
                let text = std::str::from_utf8(bytes).unwrap();
                let (headers, rows) = parse_csv(text).unwrap();
                assert_eq!(rows.len(), expected_rows);
                assert_eq!(Some(headers), meta.columns);
            }
        }

        // Check escaping in accounts.csv and journal_lines.csv.
        let (_, acct_rows) = parse_csv(std::str::from_utf8(by_name["accounts.csv"]).unwrap()).unwrap();
        assert_eq!(acct_rows[0][1].as_deref(), Some("'0010"));
        assert_eq!(acct_rows[0][2].as_deref(), Some("'=UNTRUSTED()"));
        assert_eq!(acct_rows[0][3].as_deref(), Some("asset"));

        let (_, line_rows) = parse_csv(std::str::from_utf8(by_name["journal_lines.csv"]).unwrap()).unwrap();
        assert_eq!(line_rows[0][4].as_deref(), Some("''literal,\r\nwith Unicode £"));
        assert_eq!(
            unescape_csv_text(line_rows[0][4].as_deref().unwrap()),
            "'literal,\r\nwith Unicode £"
        );
    }

    #[test]
    fn v2_keeps_inactive_accounts_and_reversed_pairs_balanced() {
        let mut snap = sample_snapshot();
        // Reverse the original entry on the same day, add a closing entry, and deactivate revenue.
        let orig_id = snap.journal_entries[0].id;
        let rev_entry_id = uid(41);
        let close_entry_id = uid(42);
        let cash_id = snap.accounts[0].id;
        let rev_id = snap.accounts[1].id;
        let period_id = snap.periods[0].id;

        snap.journal_entries[0].status = EntryStatus::Reversed;
        snap.journal_entries[0].reversed_by_id = Some(rev_entry_id);
        snap.journal_entries.push(ExportJournalEntry {
            id: rev_entry_id,
            period_id,
            entry_date: d(2026, 3, 10),
            memo: Some("Reversal".into()),
            status: EntryStatus::Posted,
            entry_type: EntryType::Reversing,
            kind: EntryKind::Normal,
            source: EntrySource::Manual,
            posted_at: Some(fixed_now()),
            reversal_of_id: Some(orig_id),
            reversed_by_id: None,
            adjusts_entry_id: None,
            adjustment_reason: None,
        });
        snap.journal_lines.push(ExportJournalLine::from_side_amount(
            uid(52),
            rev_entry_id,
            cash_id,
            1,
            None,
            Side::Credit,
            Cents(10_000),
        ));
        snap.journal_lines.push(ExportJournalLine::from_side_amount(
            uid(53),
            rev_entry_id,
            rev_id,
            2,
            None,
            Side::Debit,
            Cents(10_000),
        ));

        // Add another posted entry and deactivate revenue account.
        snap.journal_entries.push(ExportJournalEntry {
            id: close_entry_id,
            period_id,
            entry_date: d(2026, 3, 12),
            memo: Some("Closing entry".into()),
            status: EntryStatus::Posted,
            entry_type: EntryType::Closing,
            kind: EntryKind::Normal,
            source: EntrySource::Manual,
            posted_at: Some(fixed_now()),
            reversal_of_id: None,
            reversed_by_id: None,
            adjusts_entry_id: None,
            adjustment_reason: None,
        });
        snap.journal_lines.push(ExportJournalLine::from_side_amount(
            uid(54),
            close_entry_id,
            cash_id,
            1,
            None,
            Side::Debit,
            Cents(5_000),
        ));
        snap.journal_lines.push(ExportJournalLine::from_side_amount(
            uid(55),
            close_entry_id,
            rev_id,
            2,
            None,
            Side::Credit,
            Cents(5_000),
        ));
        snap.accounts[1].active = false;

        let recomputed = recompute_reports(&snap, fixed_now().date_naive()).unwrap();
        assert!(recomputed.trial_balance.in_balance);
        assert_eq!(recomputed.trial_balance.accounts.len(), 2);
        assert!(!recomputed.trial_balance.accounts[1].active);
        assert_eq!(recomputed.trial_balance.accounts[0].balance, Cents(5_000));
        assert_eq!(recomputed.trial_balance.accounts[1].balance, Cents(5_000));
        assert_eq!(recomputed.general_ledgers[0].closing_balance, Cents(5_000));
        assert_eq!(recomputed.general_ledgers[1].closing_balance, Cents(5_000));
    }

    #[test]
    fn refuses_integrity_mismatch_and_size_or_row_limits() {
        let snap = sample_snapshot();
        let recomputed = recompute_reports(&snap, fixed_now().date_naive()).unwrap();

        // Divergent live TB -> export_integrity_mismatch.
        let mut wrong_tb = recomputed.trial_balance.clone();
        wrong_tb.accounts.clear();
        let err = build_export_files(
            uid(100),
            &snap,
            &wrong_tb,
            &recomputed.general_ledgers,
            fixed_now(),
            "1:1:",
            ExportLimits::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "export_integrity_mismatch");

        // Draft leaked into snapshot -> export_integrity_mismatch.
        let mut draft_snap = snap.clone();
        draft_snap.journal_entries[0].status = EntryStatus::Draft;
        assert_eq!(
            verify_referential_integrity(&draft_snap).unwrap_err().code(),
            "export_integrity_mismatch"
        );

        // Row limit exceeded -> export_too_large.
        let err = build_export_files(
            uid(101),
            &snap,
            &recomputed.trial_balance,
            &recomputed.general_ledgers,
            fixed_now(),
            "1:1:",
            ExportLimits {
                max_rows_per_table: 1,
                ..ExportLimits::DEFAULT
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "export_too_large");

        // Output byte limit exceeded -> export_too_large.
        let err = build_export_files(
            uid(102),
            &snap,
            &recomputed.trial_balance,
            &recomputed.general_ledgers,
            fixed_now(),
            "1:1:",
            ExportLimits {
                max_output_bytes: 100,
                ..ExportLimits::DEFAULT
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "export_too_large");
    }

    proptest! {
        #[test]
        fn text_escaping_is_losslessly_reversible_for_all_utf8(
            raw in ".*",
            force_prefix in any::<bool>(),
        ) {
            let escaped = escape_csv_text(&raw, force_prefix);
            prop_assert_eq!(unescape_csv_text(&escaped), raw.as_str());
            if force_prefix {
                prop_assert!(escaped.starts_with('\''));
            }
            // No unescaped formula prefix can survive.
            if !escaped.starts_with('\'') {
                let trimmed = escaped.trim_start_matches(char::is_whitespace);
                prop_assert!(!matches!(trimmed.chars().next(), Some('=' | '+' | '-' | '@')));
                prop_assert!(!matches!(escaped.chars().next(), Some('\'' | '\t' | '\r' | '\n')));
            }
        }

        #[test]
        fn csv_write_then_parse_round_trips_arbitrary_cells(
            cells in prop::collection::vec(
                prop_oneof![
                    Just(None),
                    ".*".prop_map(Some),
                ],
                1..20
            )
        ) {
            let row: Vec<CsvCell> = cells.iter().cloned().map(CsvCell::opt_text).collect();
            let cols: Vec<String> = (0..row.len()).map(|i| format!("c{i}")).collect();
            let col_refs: Vec<&str> = cols.iter().map(String::as_str).collect();
            let csv = write_csv(&col_refs, &[row]);
            prop_assert!(csv.ends_with("\r\n"));
            let (parsed_headers, parsed_rows) = parse_csv(&csv).unwrap();
            prop_assert_eq!(parsed_headers, cols);
            prop_assert_eq!(parsed_rows.len(), 1);
            for (orig, parsed) in cells.iter().zip(parsed_rows[0].iter()) {
                match (orig, parsed) {
                    (None, None) => {}
                    (Some(o), Some(p)) => prop_assert_eq!(unescape_csv_text(p), o.as_str()),
                    _ => prop_assert!(false, "null/non-null mismatch: orig={orig:?}, parsed={parsed:?}"),
                }
            }
        }
    }
}
