//! Pure bank/card CSV upload parsing, fingerprinting, duplicate classification,
//! statistics, and normalized artifact construction.
//!
//! No I/O, no clock, and no database. Fingerprints are byte-identical to the
//! Rails `Books::BankCsvImporter` so re-uploads after cutover deduplicate
//! cleanly against previously imported rows.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;

/// Maximum raw bank CSV upload size in bytes (10 MiB).
pub const MAX_FEED_CSV_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of bank CSV data rows accepted in one upload.
pub const MAX_FEED_CSV_ROWS: usize = 50_000;

/// Presigned download URL lifetime for original CSV and normalized JSON artifacts (5 minutes).
pub const DOWNLOAD_URL_TTL_SECS: u64 = 300;

/// Content-addressed blob key for the raw (BOM-stripped UTF-8) bank CSV file.
pub fn raw_blob_key(company_id: Uuid, sha256: &str) -> String {
    format!("companies/{company_id}/feed_csv_uploads/{sha256}.csv")
}

/// Content-addressed blob key for the normalized JSON artifact written on confirm.
pub fn normalized_blob_key(company_id: Uuid, normalized_sha256: &str) -> String {
    format!("companies/{company_id}/feed_csv_uploads/{normalized_sha256}.json")
}

/// Normalizes and validates a 64-character hex SHA-256 string.
pub fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Strips a leading UTF-8 BOM (`U+FEFF`), if present.
pub fn strip_bom(input: &str) -> &str {
    input.strip_prefix('\u{feff}').unwrap_or(input)
}

/// Computes a lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Column alias tables matching Rails `Books::BankCsvParser::COLUMN_ALIASES`.
pub const DATE_ALIASES: &[&str] = &[
    "date",
    "datetime",
    "posted_date",
    "transaction_date",
    "txn_date",
    "posting_date",
    "value_date",
    "run_date",
];
pub const DESCRIPTION_ALIASES: &[&str] = &[
    "description",
    "name",
    "memo",
    "note",
    "payee",
    "narrative",
    "details",
    "transaction_description",
    "reference",
    "action",
];
pub const AMOUNT_ALIASES: &[&str] = &["amount", "total", "value", "net", "amt."];
pub const DEBIT_ALIASES: &[&str] = &["debit", "debit_amount", "dr", "withdrawal", "withdrawals", "money_out"];
pub const CREDIT_ALIASES: &[&str] = &["credit", "credit_amount", "cr", "deposit", "deposits", "money_in"];
pub const BALANCE_ALIASES: &[&str] = &["balance", "running_balance", "running_bal.", "cash_balance"];
pub const TXN_ID_ALIASES: &[&str] = &[
    "id",
    "bank_txn_id",
    "reference_number",
    "fitid",
    "transaction_id",
    "ref",
    "check_number",
];
pub const COUNTERPARTY_ALIASES: &[&str] = &["to", "from", "recipient", "sender", "merchant", "vendor"];

/// Lifecycle status of a bank feed CSV upload session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedCsvUploadStatus {
    Previewed,
    Imported,
    Cancelled,
}

impl FeedCsvUploadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FeedCsvUploadStatus::Previewed => "previewed",
            FeedCsvUploadStatus::Imported => "imported",
            FeedCsvUploadStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "previewed" => FeedCsvUploadStatus::Previewed,
            "imported" => FeedCsvUploadStatus::Imported,
            "cancelled" => FeedCsvUploadStatus::Cancelled,
            _ => return None,
        })
    }
}

/// Detected column delimiter for a bank CSV export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BankCsvDelimiter {
    Comma,
    Tab,
    Pipe,
}

impl BankCsvDelimiter {
    pub fn as_char(self) -> char {
        match self {
            BankCsvDelimiter::Comma => ',',
            BankCsvDelimiter::Tab => '\t',
            BankCsvDelimiter::Pipe => '|',
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BankCsvDelimiter::Comma => ",",
            BankCsvDelimiter::Tab => "\t",
            BankCsvDelimiter::Pipe => "|",
        }
    }
}

/// Zero-based header column indices mapped to canonical bank CSV fields.
///
/// Directional `to`/`from` indices are intentionally excluded from this struct
/// so `mapped_values` and row-hash fingerprints remain byte-identical to Rails.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankColumnMapping {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub txn_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterparty: Option<usize>,
}

impl BankColumnMapping {
    /// Whether the CSV has the minimum columns required for bank import:
    /// a `date` column and either `amount` or at least one of `debit`/`credit`.
    pub fn has_required_columns(&self) -> bool {
        self.date.is_some() && (self.amount.is_some() || self.debit.is_some() || self.credit.is_some())
    }

    /// Canonical names of detected columns excluding `counterparty` (matching Rails).
    pub fn detected_columns(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.date.is_some() {
            out.push("date".to_owned());
        }
        if self.description.is_some() {
            out.push("description".to_owned());
        }
        if self.amount.is_some() {
            out.push("amount".to_owned());
        }
        if self.debit.is_some() {
            out.push("debit".to_owned());
        }
        if self.credit.is_some() {
            out.push("credit".to_owned());
        }
        if self.balance.is_some() {
            out.push("balance".to_owned());
        }
        if self.txn_id.is_some() {
            out.push("txn_id".to_owned());
        }
        out
    }

    fn iter_mapped(&self) -> impl Iterator<Item = (&'static str, usize)> {
        [
            ("date", self.date),
            ("description", self.description),
            ("amount", self.amount),
            ("debit", self.debit),
            ("credit", self.credit),
            ("balance", self.balance),
            ("txn_id", self.txn_id),
            ("counterparty", self.counterparty),
        ]
        .into_iter()
        .filter_map(|(name, idx)| idx.map(|i| (name, i)))
    }
}

/// Errors returned when a bank CSV file cannot be parsed even after progressive
/// footer trimming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BankCsvParseError {
    MalformedCsv(String),
}

impl fmt::Display for BankCsvParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BankCsvParseError::MalformedCsv(msg) => write!(f, "malformed CSV: {msg}"),
        }
    }
}

impl std::error::Error for BankCsvParseError {}

/// One parsed bank CSV data row before fingerprinting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedBankRow {
    /// 1-based row number relative to the detected header row (header = 1, first data row = 2).
    pub row_number: usize,
    pub date: Option<NaiveDate>,
    pub description: Option<String>,
    pub amount_cents: Option<Cents>,
    pub txn_id: Option<String>,
    pub balance_cents: Option<Cents>,
    /// Raw trimmed cell values keyed by canonical column name (sorted for canonical JSON hashing).
    pub mapped_values: BTreeMap<String, String>,
    pub errors: Vec<String>,
}

/// Output of [`parse_bank_csv`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankCsvParseResult {
    pub delimiter: BankCsvDelimiter,
    pub headers: Vec<String>,
    pub column_mapping: BankColumnMapping,
    pub detected_columns: Vec<String>,
    pub warnings: Vec<String>,
    pub rows: Vec<ParsedBankRow>,
}

impl BankCsvParseResult {
    pub fn has_txn_id(&self) -> bool {
        self.column_mapping.txn_id.is_some()
    }

    pub fn has_balance(&self) -> bool {
        self.column_mapping.balance.is_some()
    }
}

/// Fingerprint / deduplication classification for a preview row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupeKind {
    /// Fingerprinted using a bank-supplied transaction ID (`base|id:<txn_id>`).
    Hard,
    /// Fingerprinted using running balance (`base|bal:<balance>`) or mapped-values hash (`base|row:<hash>`).
    Soft,
    /// Exact fingerprint already exists on this feed account.
    Fingerprint,
    /// Same `(date, amount)` already exists on this feed account (different fingerprint).
    /// Treated as a warning rather than a default de-selection.
    CrossSource,
}

impl DedupeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DedupeKind::Hard => "hard",
            DedupeKind::Soft => "soft",
            DedupeKind::Fingerprint => "fingerprint",
            DedupeKind::CrossSource => "cross_source",
        }
    }
}

/// Per-row status returned by `feed_csv_upload.preview`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewRowStatus {
    New,
    Duplicate,
    /// Same date + amount already exists on the feed from another source or
    /// export. Warning only: `selected_by_default` remains `true`.
    CrossSource,
    Error,
}

impl PreviewRowStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewRowStatus::New => "new",
            PreviewRowStatus::Duplicate => "duplicate",
            PreviewRowStatus::CrossSource => "cross_source",
            PreviewRowStatus::Error => "error",
        }
    }
}

/// One row after deterministic fingerprinting (before DB duplicate checks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FingerprintedRow {
    pub row_number: usize,
    pub date: Option<NaiveDate>,
    pub description: Option<String>,
    pub amount_cents: Option<Cents>,
    pub txn_id: Option<String>,
    pub balance_cents: Option<Cents>,
    pub mapped_values: BTreeMap<String, String>,
    pub fingerprint: Option<String>,
    pub dedupe_kind: Option<DedupeKind>,
    pub errors: Vec<String>,
}

/// Output of [`fingerprint_rows`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintBatchResult {
    pub rows: Vec<FingerprintedRow>,
    pub warnings: Vec<String>,
}

/// One classified row returned by `feed_csv_upload.preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewRow {
    pub row_number: usize,
    pub date: Option<NaiveDate>,
    pub description: Option<String>,
    pub amount_cents: Option<Cents>,
    pub balance_cents: Option<Cents>,
    pub fingerprint: Option<String>,
    pub dedupe_kind: Option<DedupeKind>,
    pub status: PreviewRowStatus,
    /// Whether this row should be selected by default in an import UI.
    /// `true` for `New` and `CrossSource` (warning only); `false` for `Duplicate` and `Error`.
    pub selected_by_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub errors: Vec<String>,
}

/// Min/max date window over non-error rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateRange {
    pub min: NaiveDate,
    pub max: NaiveDate,
}

/// Aggregate preview statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewStats {
    pub date_range: Option<DateRange>,
    pub count_by_month: BTreeMap<String, usize>,
    pub opening_balance_cents: Option<Cents>,
    pub closing_balance_cents: Option<Cents>,
}

/// Output of [`classify_preview_rows`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedPreview {
    pub rows: Vec<PreviewRow>,
    pub stats: PreviewStats,
    pub new_count: usize,
    pub duplicate_count: usize,
    pub cross_source_count: usize,
    pub error_count: usize,
    pub warnings: Vec<String>,
}

/// One row stored inside the normalized JSON artifact written on confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedArtifactRow {
    pub row_number: usize,
    pub date: Option<NaiveDate>,
    pub description: Option<String>,
    pub amount_cents: Option<Cents>,
    pub fingerprint: Option<String>,
    pub mapped_values: BTreeMap<String, String>,
}

/// Canonical JSON artifact stored in blob storage when a CSV upload is confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedArtifact {
    pub rows: Vec<NormalizedArtifactRow>,
    pub column_mapping: serde_json::Value,
    pub fingerprint_tier: String,
    pub feed_account_id: Uuid,
    pub uploaded_at: String,
}

/// Parses a bank CSV/TSV/PSV string into canonical rows, column mapping,
/// detected columns, and warnings.
pub fn parse_bank_csv(raw_csv: &str) -> Result<BankCsvParseResult, BankCsvParseError> {
    let without_bom = strip_bom(raw_csv);
    let stripped = strip_preamble_and_footer(without_bom);
    let delimiter = detect_delimiter(&stripped);
    let records = try_parse(&stripped, delimiter)?;

    let mut iter = records.into_iter();
    let raw_headers: Vec<String> = match iter.next() {
        Some(fields) => fields.into_iter().map(|h| h.trim().to_owned()).collect(),
        None => Vec::new(),
    };

    let MappedColumns {
        mapping,
        counterparty_to_idx,
        counterparty_from_idx,
    } = map_columns(&raw_headers);

    let mut warnings = Vec::new();
    if mapping.date.is_none() {
        warnings.push("Required column 'date' not detected".to_owned());
    }

    let has_amount = mapping.amount.is_some();
    let has_debit_credit = mapping.debit.is_some() && mapping.credit.is_some();
    let has_debit_only = mapping.debit.is_some() && mapping.credit.is_none();
    let has_credit_only = mapping.credit.is_some() && mapping.debit.is_none();

    if !has_amount && !has_debit_credit {
        if has_debit_only {
            warnings.push("Found 'debit' column but no 'credit' column — will treat debit-only as outflows".to_owned());
        } else if has_credit_only {
            warnings.push("Found 'credit' column but no 'debit' column — will treat credit-only as inflows".to_owned());
        } else {
            warnings.push("No amount columns detected (need 'amount' or 'debit'+'credit')".to_owned());
        }
    }

    let detected_columns = mapping.detected_columns();

    let mut rows = Vec::new();
    for (idx, fields) in iter.enumerate() {
        if fields.iter().all(|v| v.trim().is_empty()) {
            continue;
        }
        rows.push(extract_row(
            &fields,
            &mapping,
            counterparty_to_idx,
            counterparty_from_idx,
            idx + 2,
        ));
    }

    Ok(BankCsvParseResult {
        delimiter,
        headers: raw_headers,
        column_mapping: mapping,
        detected_columns,
        warnings,
        rows,
    })
}

/// Computes the base fingerprint matching Rails `BankCsvImporter#compute_base_fingerprint`:
/// `sha256("#{date}|#{amount_minor}|#{desc_norm}")`.
pub fn compute_base_fingerprint(date: NaiveDate, amount_cents: Cents, description: Option<&str>) -> String {
    let desc_norm = ruby_squish_ascii_ws(ruby_strip(description.unwrap_or(""))).to_lowercase();
    let preimage = format!("{}|{}|{}", date.format("%Y-%m-%d"), amount_cents.0, desc_norm);
    sha256_hex(preimage.as_bytes())
}

/// Computes deterministic tiered fingerprints (plus `|seq:n` for intra-batch
/// identical base fingerprints) matching Rails `Books::BankCsvImporter#preview`.
pub fn fingerprint_rows(rows: &[ParsedBankRow], has_txn_id: bool, has_balance: bool) -> FingerprintBatchResult {
    let mut warnings = Vec::new();
    let mut occurrence_counts: HashMap<String, usize> = HashMap::new();

    let base_fps: Vec<Option<String>> = rows
        .iter()
        .map(|row| {
            if !row.errors.is_empty() {
                return None;
            }
            let (Some(date), Some(amount)) = (row.date, row.amount_cents) else {
                return None;
            };
            let fp = compute_base_fingerprint(date, amount, row.description.as_deref());
            *occurrence_counts.entry(fp.clone()).or_insert(0) += 1;
            Some(fp)
        })
        .collect();

    let total_collision_rows: usize = occurrence_counts.values().copied().filter(|&c| c > 1).sum();
    if total_collision_rows > 0 {
        warnings.push(format!(
            "{total_collision_rows} rows have identical date/description/amount — imported as separate transactions"
        ));
    }

    let mut seq_counters: HashMap<String, usize> = HashMap::new();
    let mut fingerprinted = Vec::with_capacity(rows.len());

    for (row, maybe_base) in rows.iter().zip(base_fps) {
        let Some(base_fp) = maybe_base else {
            fingerprinted.push(FingerprintedRow {
                row_number: row.row_number,
                date: row.date,
                description: row.description.clone(),
                amount_cents: row.amount_cents,
                txn_id: row.txn_id.clone(),
                balance_cents: row.balance_cents,
                mapped_values: row.mapped_values.clone(),
                fingerprint: None,
                dedupe_kind: None,
                errors: row.errors.clone(),
            });
            continue;
        };

        let (tier_fp, dedupe_kind) = if has_txn_id && let Some(txn_id) = row.txn_id.as_deref().filter(|s| !s.is_empty())
        {
            (
                sha256_hex(format!("{base_fp}|id:{txn_id}").as_bytes()),
                DedupeKind::Hard,
            )
        } else if has_balance && let Some(balance) = row.balance_cents {
            (
                sha256_hex(format!("{base_fp}|bal:{}", balance.0).as_bytes()),
                DedupeKind::Soft,
            )
        } else {
            // BTreeMap serializes keys in sorted lexicographical order, matching
            // Ruby's `JSON.generate(row[:mapped_values].sort.to_h)`.
            let canonical_json = serde_json::to_string(&row.mapped_values).expect("BTreeMap<String, String> JSON");
            let row_hash = sha256_hex(canonical_json.as_bytes());
            (
                sha256_hex(format!("{base_fp}|row:{row_hash}").as_bytes()),
                DedupeKind::Soft,
            )
        };

        let final_fp = if occurrence_counts.get(&base_fp).copied().unwrap_or(0) > 1 {
            let seq = *seq_counters.entry(base_fp.clone()).or_insert(0);
            *seq_counters.get_mut(&base_fp).expect("just inserted") += 1;
            sha256_hex(format!("{tier_fp}|seq:{seq}").as_bytes())
        } else {
            tier_fp
        };

        fingerprinted.push(FingerprintedRow {
            row_number: row.row_number,
            date: row.date,
            description: row.description.clone(),
            amount_cents: row.amount_cents,
            txn_id: row.txn_id.clone(),
            balance_cents: row.balance_cents,
            mapped_values: row.mapped_values.clone(),
            fingerprint: Some(final_fp),
            dedupe_kind: Some(dedupe_kind),
            errors: row.errors.clone(),
        });
    }

    FingerprintBatchResult {
        rows: fingerprinted,
        warnings,
    }
}

/// Classifies fingerprinted rows against existing feed fingerprints and
/// `(posted_on, amount_cents)` cross-source pairs, and computes preview stats.
///
/// Cross-source matches are surfaced with `PreviewRowStatus::CrossSource`, a
/// human-readable `warning`, and `selected_by_default = true` (never
/// auto-deselected, fixing the Rails false-positive behavior on legitimate
/// same-day repeats).
pub fn classify_preview_rows(
    fingerprinted: &[FingerprintedRow],
    existing_fingerprints: &HashSet<String>,
    existing_date_amounts: &HashSet<(NaiveDate, Cents)>,
) -> ClassifiedPreview {
    let mut rows = Vec::with_capacity(fingerprinted.len());
    let mut new_count = 0usize;
    let mut duplicate_count = 0usize;
    let mut cross_source_count = 0usize;
    let mut error_count = 0usize;

    let mut min_date: Option<NaiveDate> = None;
    let mut max_date: Option<NaiveDate> = None;
    let mut count_by_month: BTreeMap<String, usize> = BTreeMap::new();
    let mut opening_balance_cents: Option<Cents> = None;
    let mut closing_balance_cents: Option<Cents> = None;

    for row in fingerprinted {
        if let Some(bal) = row.balance_cents {
            if opening_balance_cents.is_none() {
                opening_balance_cents = Some(bal);
            }
            closing_balance_cents = Some(bal);
        }

        let (status, dedupe_kind, selected_by_default, warning) = if row.fingerprint.is_none()
            || !row.errors.is_empty()
            || row.date.is_none()
            || row.amount_cents.is_none()
        {
            error_count += 1;
            (PreviewRowStatus::Error, None, false, None)
        } else if let Some(fp) = row.fingerprint.as_deref()
            && existing_fingerprints.contains(fp)
        {
            duplicate_count += 1;
            (PreviewRowStatus::Duplicate, Some(DedupeKind::Fingerprint), false, None)
        } else if let (Some(date), Some(amount)) = (row.date, row.amount_cents)
            && existing_date_amounts.contains(&(date, amount))
        {
            cross_source_count += 1;
            (
                PreviewRowStatus::CrossSource,
                Some(DedupeKind::CrossSource),
                true,
                Some(
                    "Another transaction with the same date and amount already exists on this feed — review before importing"
                        .to_owned(),
                ),
            )
        } else {
            new_count += 1;
            (PreviewRowStatus::New, row.dedupe_kind, true, None)
        };

        if status != PreviewRowStatus::Error
            && let Some(date) = row.date
        {
            min_date = Some(min_date.map_or(date, |m| m.min(date)));
            max_date = Some(max_date.map_or(date, |m| m.max(date)));
            let month = date.format("%Y-%m").to_string();
            *count_by_month.entry(month).or_insert(0) += 1;
        }

        rows.push(PreviewRow {
            row_number: row.row_number,
            date: row.date,
            description: row.description.clone(),
            amount_cents: row.amount_cents,
            balance_cents: row.balance_cents,
            fingerprint: row.fingerprint.clone(),
            dedupe_kind,
            status,
            selected_by_default,
            warning,
            errors: row.errors.clone(),
        });
    }

    let mut warnings = Vec::new();
    if cross_source_count > 0 {
        warnings.push(format!(
            "{cross_source_count} row(s) match an existing transaction's date and amount on this feed — review before importing"
        ));
    }

    let date_range = match (min_date, max_date) {
        (Some(min), Some(max)) => Some(DateRange { min, max }),
        _ => None,
    };

    ClassifiedPreview {
        rows,
        stats: PreviewStats {
            date_range,
            count_by_month,
            opening_balance_cents,
            closing_balance_cents,
        },
        new_count,
        duplicate_count,
        cross_source_count,
        error_count,
        warnings,
    }
}

/// Computes the confirm idempotency digest matching Rails
/// `Digest::SHA256.hexdigest(selected_indices.sort.join(","))`.
///
/// Deduplicates indices after sorting so duplicate indices in input cannot
/// double-count rows while remaining identical to Rails for unique selections.
pub fn compute_confirm_digest(selected_indices: &[usize]) -> String {
    let mut sorted: Vec<usize> = selected_indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let joined = sorted.iter().map(usize::to_string).collect::<Vec<_>>().join(",");
    sha256_hex(joined.as_bytes())
}

/// Determines the fingerprint tier label recorded in the normalized artifact
/// (`"txn_id"`, `"balance"`, or `"row_hash"`), matching Rails `determine_tier`.
pub fn determine_fingerprint_tier(selected_rows: &[&FingerprintedRow]) -> &'static str {
    if selected_rows
        .iter()
        .any(|r| r.txn_id.as_deref().is_some_and(|s| !s.is_empty()))
    {
        "txn_id"
    } else if selected_rows.iter().any(|r| r.balance_cents.is_some()) {
        "balance"
    } else {
        "row_hash"
    }
}

/// Builds the canonical normalized JSON artifact and its lowercase hex SHA-256.
pub fn build_normalized_artifact(
    selected_rows: &[&FingerprintedRow],
    column_mapping: &serde_json::Value,
    feed_account_id: Uuid,
    uploaded_at: DateTime<Utc>,
) -> (String, String) {
    let mut ordered: Vec<&FingerprintedRow> = selected_rows.to_vec();
    ordered.sort_by_key(|r| r.row_number);

    let artifact = NormalizedArtifact {
        rows: ordered
            .iter()
            .map(|r| NormalizedArtifactRow {
                row_number: r.row_number,
                date: r.date,
                description: r.description.clone(),
                amount_cents: r.amount_cents,
                fingerprint: r.fingerprint.clone(),
                mapped_values: r.mapped_values.clone(),
            })
            .collect(),
        column_mapping: column_mapping.clone(),
        fingerprint_tier: determine_fingerprint_tier(selected_rows).to_owned(),
        feed_account_id,
        uploaded_at: uploaded_at.to_rfc3339(),
    };
    let canonical_json = serde_json::to_string(&artifact).expect("NormalizedArtifact JSON");
    let sha256 = sha256_hex(canonical_json.as_bytes());
    (canonical_json, sha256)
}

// ── Internal parsing helpers ──────────────────────────────────────────────────

struct MappedColumns {
    mapping: BankColumnMapping,
    counterparty_to_idx: Option<usize>,
    counterparty_from_idx: Option<usize>,
}

fn all_aliases_set() -> HashSet<&'static str> {
    let mut set = HashSet::new();
    for group in [
        DATE_ALIASES,
        DESCRIPTION_ALIASES,
        AMOUNT_ALIASES,
        DEBIT_ALIASES,
        CREDIT_ALIASES,
        BALANCE_ALIASES,
        TXN_ID_ALIASES,
        COUNTERPARTY_ALIASES,
    ] {
        for &alias in group {
            set.insert(alias);
        }
    }
    set
}

fn strip_trailing_parens(s: &str) -> &str {
    let trimmed_end = s.trim_end();
    if let Some(before_close) = trimmed_end.strip_suffix(')')
        && let Some(open_pos) = before_close.rfind('(')
        && !before_close[open_pos + 1..].contains(')')
    {
        return before_close[..open_pos].trim_end();
    }
    s
}

fn replace_whitespace_runs_with_underscore(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push('_');
                in_ws = true;
            }
        } else {
            in_ws = false;
            out.push(ch);
        }
    }
    out
}

fn normalize_header_token(raw: &str) -> String {
    let lowered = raw.trim().to_lowercase();
    let without_parens = strip_trailing_parens(&lowered);
    let underscored = replace_whitespace_runs_with_underscore(without_parens);
    let stripped = underscored.strip_prefix('"').unwrap_or(&underscored);
    let stripped = stripped.strip_suffix('"').unwrap_or(stripped);
    stripped.to_owned()
}

fn normalize_header_cell(raw: &str) -> String {
    let lowered = raw.to_lowercase();
    let trimmed = lowered.trim();
    let without_parens = strip_trailing_parens(trimmed);
    replace_whitespace_runs_with_underscore(without_parens)
}

fn count_unquoted_delimiters(line: &str) -> usize {
    let mut count = 0usize;
    let mut in_quotes = false;
    for ch in line.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && matches!(ch, ',' | '\t' | '|') {
            count += 1;
        }
    }
    count
}

fn strip_preamble_and_footer(csv_string: &str) -> String {
    let lines: Vec<&str> = csv_string.split_inclusive('\n').collect();
    if lines.is_empty() {
        return String::new();
    }

    let all_aliases = all_aliases_set();
    let mut first_delimited_idx: Option<usize> = None;
    let mut best_idx: Option<usize> = None;
    let mut best_score = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        let comma_count = stripped.bytes().filter(|&b| b == b',').count();
        let tab_count = stripped.bytes().filter(|&b| b == b'\t').count();
        let pipe_count = stripped.bytes().filter(|&b| b == b'|').count();
        if comma_count < 2 && tab_count < 2 && pipe_count < 2 {
            continue;
        }
        if stripped.starts_with('"') && !stripped.contains(',') {
            continue;
        }

        if first_delimited_idx.is_none() {
            first_delimited_idx = Some(idx);
        }

        let score = stripped
            .split([',', '\t', '|'])
            .map(normalize_header_token)
            .filter(|t| all_aliases.contains(t.as_str()))
            .count();

        if score > best_score {
            best_score = score;
            best_idx = Some(idx);
        }
    }

    let header_idx = if best_score > 0 { best_idx } else { first_delimited_idx };
    let Some(header_idx) = header_idx else {
        return csv_string.to_owned();
    };

    let delimiter_count = count_unquoted_delimiters(lines[header_idx]);
    let min_delimiters = (delimiter_count / 2).max(2);

    let mut last_data_idx = lines.len() - 1;
    while last_data_idx > header_idx {
        let stripped = lines[last_data_idx].trim();
        if stripped.is_empty() || count_unquoted_delimiters(stripped) < min_delimiters {
            last_data_idx -= 1;
        } else {
            break;
        }
    }

    lines[header_idx..=last_data_idx].concat()
}

fn detect_delimiter(csv_string: &str) -> BankCsvDelimiter {
    let mut comma_count = 0usize;
    let mut tab_count = 0usize;
    let mut pipe_count = 0usize;
    for line in csv_string.split_inclusive('\n').take(5) {
        for ch in line.chars() {
            match ch {
                ',' => comma_count += 1,
                '\t' => tab_count += 1,
                '|' => pipe_count += 1,
                _ => {}
            }
        }
    }
    // Tie order matches Ruby `{ "," => comma, "\t" => tab, "|" => pipe }.max_by { |_, v| v }.first`.
    if tab_count > comma_count && tab_count >= pipe_count {
        BankCsvDelimiter::Tab
    } else if pipe_count > comma_count && pipe_count > tab_count {
        BankCsvDelimiter::Pipe
    } else {
        BankCsvDelimiter::Comma
    }
}

fn try_parse(csv_string: &str, delimiter: BankCsvDelimiter) -> Result<Vec<Vec<String>>, BankCsvParseError> {
    match parse_csv_records_liberal(csv_string, delimiter.as_char()) {
        Ok(records) => Ok(records),
        Err(first_err) => {
            // Multi-line quoted fields in footers (e.g. statement disclaimers) can leave an
            // unclosed quote after trailing-line trimming. Progressively trim trailing lines
            // until parsing succeeds (up to min(lines/2, 30)), matching Rails.
            let mut lines: Vec<&str> = csv_string.split_inclusive('\n').collect();
            let max_trim = (lines.len() / 2).min(30);
            for _ in 0..max_trim {
                lines.pop();
                let trimmed = lines.concat();
                if let Ok(records) = parse_csv_records_liberal(&trimmed, delimiter.as_char()) {
                    return Ok(records);
                }
            }
            Err(first_err)
        }
    }
}

/// Liberal RFC 4180 CSV parser matching Ruby `CSV.parse(..., liberal_parsing: true)`.
///
/// Allows embedded delimiters/newlines and `""` escapes inside quoted fields,
/// tolerates stray quotes inside unquoted fields and flexible column counts per
/// row, and returns [`BankCsvParseError::MalformedCsv`] on an unclosed quoted field.
fn parse_csv_records_liberal(input: &str, delimiter: char) -> Result<Vec<Vec<String>>, BankCsvParseError> {
    let mut records: Vec<Vec<String>> = Vec::new();
    if input.is_empty() {
        return Ok(records);
    }

    let mut chars = input.chars().peekable();
    while chars.peek().is_some() {
        let mut fields: Vec<String> = Vec::new();
        loop {
            let mut field = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            field.push('"');
                        } else {
                            closed = true;
                            while let Some(&next) = chars.peek() {
                                if next == delimiter || next == '\n' || next == '\r' {
                                    break;
                                }
                                field.push(next);
                                chars.next();
                            }
                            break;
                        }
                    } else if c == '\r' {
                        if chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                        field.push('\n');
                    } else {
                        field.push(c);
                    }
                }
                if !closed {
                    return Err(BankCsvParseError::MalformedCsv("unclosed quoted field".to_owned()));
                }
            } else {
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
                }
                Some('\r') => {
                    chars.next();
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    break;
                }
                Some('\n') => {
                    chars.next();
                    break;
                }
                None => break,
                _ => unreachable!(),
            }
        }
        records.push(fields);
    }

    Ok(records)
}

fn find_alias(normalized: &[String], aliases: &[&str]) -> Option<usize> {
    normalized
        .iter()
        .position(|h| !h.is_empty() && aliases.contains(&h.as_str()))
}

fn map_columns(headers: &[String]) -> MappedColumns {
    let normalized: Vec<String> = headers.iter().map(|h| normalize_header_cell(h)).collect();

    let mut mapping = BankColumnMapping {
        date: find_alias(&normalized, DATE_ALIASES),
        description: find_alias(&normalized, DESCRIPTION_ALIASES),
        amount: find_alias(&normalized, AMOUNT_ALIASES),
        debit: find_alias(&normalized, DEBIT_ALIASES),
        credit: find_alias(&normalized, CREDIT_ALIASES),
        balance: find_alias(&normalized, BALANCE_ALIASES),
        txn_id: find_alias(&normalized, TXN_ID_ALIASES),
        counterparty: find_alias(&normalized, COUNTERPARTY_ALIASES),
    };

    // Prefer "description" over "details" (Chase-style CSVs put DEBIT/CREDIT/CHECK in Details).
    if let Some(desc_pos) = mapping.description
        && normalized.get(desc_pos).map(String::as_str) == Some("details")
        && let Some(real_desc) = normalized.iter().position(|h| h == "description")
    {
        mapping.description = Some(real_desc);
    }

    // Prefer "name" over "memo" (credit card exports often put reference codes in Memo).
    if let Some(desc_pos) = mapping.description
        && normalized.get(desc_pos).map(String::as_str) == Some("memo")
        && let Some(name_pos) = normalized.iter().position(|h| h == "name")
    {
        mapping.description = Some(name_pos);
    }

    let mut counterparty_to_idx = None;
    let mut counterparty_from_idx = None;
    if mapping.counterparty.is_some() {
        let to_idx = normalized.iter().position(|h| h == "to");
        let from_idx = normalized.iter().position(|h| h == "from");
        if let (Some(t), Some(f)) = (to_idx, from_idx) {
            counterparty_to_idx = Some(t);
            counterparty_from_idx = Some(f);
        }
        if let Some(t) = to_idx
            && mapping.counterparty != Some(t)
        {
            mapping.counterparty = Some(t);
        }
    }

    MappedColumns {
        mapping,
        counterparty_to_idx,
        counterparty_from_idx,
    }
}

fn non_blank_cell(fields: &[String], idx: usize) -> Option<&str> {
    // Ruby `cell&.strip.presence`: `strip` removes only ASCII whitespace and NUL,
    // while `presence` (ActiveSupport `blank?`) treats Unicode whitespace as blank.
    let raw = ruby_strip(fields.get(idx)?);
    if raw.chars().all(char::is_whitespace) {
        None
    } else {
        Some(raw)
    }
}

/// Ruby `String#strip`: removes leading and trailing NUL, `\t`, `\n`, `\v`, `\f`,
/// `\r` and space, and nothing else. Rust's `str::trim` also removes Unicode
/// whitespace such as NBSP, which would change fingerprints relative to Rails.
pub(crate) fn ruby_strip(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\0' | '\t' | '\n' | '\x0B' | '\x0C' | '\r' | ' '))
}

/// Ruby regex `\s`: ASCII space, `\t`, `\n`, `\v`, `\f`, `\r` only.
fn is_ruby_ascii_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r')
}

/// Ruby `gsub(/\s+/, " ")`: collapses runs of ASCII whitespace (`[ \t\r\n\f\v]`)
/// into one space. Unicode whitespace such as NBSP is left as is.
fn ruby_squish_ascii_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if matches!(ch, ' ' | '\t' | '\r' | '\n' | '\x0C' | '\x0B') {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            out.push(ch);
        }
    }
    out
}

fn counterparty_for<'a>(
    fields: &'a [String],
    mapping: &BankColumnMapping,
    to_idx: Option<usize>,
    from_idx: Option<usize>,
    amount_cents: Option<Cents>,
) -> Option<&'a str> {
    if let (Some(to), Some(from), Some(amt)) = (to_idx, from_idx, amount_cents) {
        let idx = if amt.0 < 0 { to } else { from };
        if let Some(val) = non_blank_cell(fields, idx) {
            return Some(val);
        }
    }
    mapping.counterparty.and_then(|idx| non_blank_cell(fields, idx))
}

fn extract_row(
    fields: &[String],
    mapping: &BankColumnMapping,
    counterparty_to_idx: Option<usize>,
    counterparty_from_idx: Option<usize>,
    row_number: usize,
) -> ParsedBankRow {
    let mut errors = Vec::new();

    // Date
    let raw_date = mapping.date.and_then(|idx| non_blank_cell(fields, idx));
    let date = match raw_date {
        Some(raw) => match parse_bank_date(raw) {
            Some(d) => Some(d),
            None => {
                let truncated: String = raw.chars().take(30).collect();
                errors.push(format!("Invalid date: {truncated}"));
                None
            }
        },
        None => {
            errors.push("Missing date".to_owned());
            None
        }
    };

    // Amount (resolved before description so directional counterparty knows inflow vs outflow)
    let amount_cents = if let Some(idx) = mapping.amount {
        let raw = fields.get(idx).map(|s| s.trim());
        parse_amount_to_cents(raw, &mut errors, false, "amount")
    } else if mapping.debit.is_some() || mapping.credit.is_some() {
        let raw_debit = mapping.debit.and_then(|idx| fields.get(idx)).map(|s| s.trim());
        let raw_credit = mapping.credit.and_then(|idx| fields.get(idx)).map(|s| s.trim());
        let debit = parse_amount_to_cents(raw_debit, &mut errors, true, "amount").unwrap_or(Cents(0));
        let credit = parse_amount_to_cents(raw_credit, &mut errors, true, "amount").unwrap_or(Cents(0));
        match credit.0.checked_sub(debit.0) {
            Some(net) => Some(Cents(net)),
            None => {
                errors.push("Amount overflow".to_owned());
                None
            }
        }
    } else {
        errors.push("No amount data".to_owned());
        None
    };

    // Description enriched with counterparty
    let desc = mapping.description.and_then(|idx| non_blank_cell(fields, idx));
    let counterparty = counterparty_for(
        fields,
        mapping,
        counterparty_to_idx,
        counterparty_from_idx,
        amount_cents,
    );
    let raw_desc: Option<String> = match (counterparty, desc) {
        (Some(cp), Some(d)) if cp.to_lowercase() != d.to_lowercase() => Some(format!("{cp} \"{d}\"")),
        (Some(cp), _) => Some(cp.to_owned()),
        (None, Some(d)) => Some(d.to_owned()),
        (None, None) => None,
    };
    let description = raw_desc.as_deref().and_then(clean_bank_description);

    // Optional txn_id
    let txn_id = mapping
        .txn_id
        .and_then(|idx| non_blank_cell(fields, idx))
        .map(str::to_owned);

    // Optional balance
    let balance_cents = if let Some(idx) = mapping.balance {
        let raw_bal = fields.get(idx).map(|s| s.trim());
        parse_amount_to_cents(raw_bal, &mut errors, true, "balance")
    } else {
        None
    };

    // Raw mapped values for row-hash fingerprinting
    let mut mapped_values = BTreeMap::new();
    for (canonical, idx) in mapping.iter_mapped() {
        if let Some(val) = non_blank_cell(fields, idx) {
            mapped_values.insert(canonical.to_owned(), val.to_owned());
        }
    }

    ParsedBankRow {
        row_number,
        date,
        description,
        amount_cents,
        txn_id,
        balance_cents,
        mapped_values,
        errors,
    }
}

/// Parses a date string from a bank CSV: US `MM/DD/YYYY` (or `MM-DD-YYYY`)
/// first, then ISO dates/datetimes and common bank date formats.
pub fn parse_bank_date(raw: &str) -> Option<NaiveDate> {
    let truncated: String = raw.trim().chars().take(30).collect();
    if truncated.is_empty() {
        return None;
    }

    // US MM/DD/YYYY or MM-DD-YYYY takes strict precedence (matches Rails).
    if let Some((m, d, y)) = match_us_mdy_4digit(&truncated) {
        return NaiveDate::from_ymd_opt(y, m, d);
    }

    // ISO 8601 date: YYYY-MM-DD
    if let Ok(d) = NaiveDate::parse_from_str(&truncated, "%Y-%m-%d") {
        return Some(d);
    }

    // ISO 8601 datetime: YYYY-MM-DDTHH:MM... or YYYY-MM-DD HH:MM...
    if truncated.len() >= 16 {
        let bytes = truncated.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && matches!(bytes[10], b'T' | b't' | b' ')
            && bytes[11].is_ascii_digit()
            && bytes[12].is_ascii_digit()
            && bytes[13] == b':'
            && bytes[14].is_ascii_digit()
            && bytes[15].is_ascii_digit()
            && let Ok(d) = NaiveDate::parse_from_str(&truncated[..10], "%Y-%m-%d")
        {
            return Some(d);
        }
    }

    // YYYY/MM/DD (with optional trailing time)
    if truncated.len() >= 10 {
        let prefix = &truncated[..10];
        if (truncated.len() == 10 || truncated.as_bytes()[10] == b' ')
            && let Ok(d) = NaiveDate::parse_from_str(prefix, "%Y/%m/%d")
        {
            return Some(d);
        }
    }

    // 2-digit year US format: M/D/YY or M-D-YY
    if let Some((m, d, y2)) = match_us_mdy_2digit(&truncated) {
        let y = if y2 <= 68 { 2000 + y2 } else { 1900 + y2 };
        return NaiveDate::from_ymd_opt(y, m, d);
    }

    // Named-month formats and compact YYYYMMDD
    for fmt in [
        "%b %d, %Y",
        "%B %d, %Y",
        "%b %d %Y",
        "%B %d %Y",
        "%d %b %Y",
        "%d %B %Y",
        "%d-%b-%Y",
        "%d-%B-%Y",
        "%d-%b-%y",
        "%b-%d-%Y",
        "%Y-%b-%d",
        "%Y%m%d",
    ] {
        if let Ok(d) = NaiveDate::parse_from_str(&truncated, fmt) {
            return Some(d);
        }
    }

    None
}

fn match_us_mdy_4digit(s: &str) -> Option<(u32, u32, i32)> {
    let parts: Vec<&str> = s.split(['/', '-']).collect();
    if parts.len() != 3 {
        return None;
    }
    if !(1..=2).contains(&parts[0].len()) || !(1..=2).contains(&parts[1].len()) || parts[2].len() != 4 {
        return None;
    }
    if !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let m: u32 = parts[0].parse().ok()?;
    let d: u32 = parts[1].parse().ok()?;
    let y: i32 = parts[2].parse().ok()?;
    Some((m, d, y))
}

fn match_us_mdy_2digit(s: &str) -> Option<(u32, u32, i32)> {
    let parts: Vec<&str> = s.split(['/', '-']).collect();
    if parts.len() != 3 {
        return None;
    }
    if !(1..=2).contains(&parts[0].len()) || !(1..=2).contains(&parts[1].len()) || parts[2].len() != 2 {
        return None;
    }
    if !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let m: u32 = parts[0].parse().ok()?;
    let d: u32 = parts[1].parse().ok()?;
    let y2: i32 = parts[2].parse().ok()?;
    Some((m, d, y2))
}

fn parse_amount_to_cents(
    raw: Option<&str>,
    errors: &mut Vec<String>,
    allow_blank: bool,
    field_name: &str,
) -> Option<Cents> {
    let raw = raw.unwrap_or("");
    if raw.trim().is_empty() {
        if allow_blank {
            return None;
        }
        errors.push(format!("Missing {field_name}"));
        return None;
    }

    // Strip "$", "€", "£", commas, whitespace, then a leading "+".
    let stripped: String = raw
        .chars()
        .filter(|c| !matches!(c, '$' | '€' | '£' | ',') && !c.is_whitespace())
        .collect();
    let stripped = stripped.strip_prefix('+').unwrap_or(&stripped);

    // Handle accounting parentheses: (100.00) -> -100.00
    let cleaned: String = if stripped.starts_with('(') && stripped.ends_with(')') && stripped.len() >= 2 {
        let inner: String = stripped.chars().filter(|&c| c != '(' && c != ')').collect();
        format!("-{inner}")
    } else {
        stripped.to_owned()
    };

    let (negative, magnitude) = match cleaned.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cleaned.as_str()),
    };

    let mut parts = magnitude.split('.');
    let whole_str = parts.next().unwrap_or("");
    let frac_str = parts.next();
    let has_extra_dot = parts.next().is_some();

    if has_extra_dot
        || whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || frac_str.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        errors.push(format!("Invalid {field_name}: {raw}"));
        return None;
    }

    if let Some(frac) = frac_str
        && frac.len() > 2
    {
        let cap = capitalize_first(field_name);
        errors.push(format!("{cap} has more than 2 decimal places: {raw}"));
        return None;
    }

    let whole: i64 = match whole_str.parse() {
        Ok(v) => v,
        Err(_) => {
            errors.push(format!("Invalid {field_name}: {raw}"));
            return None;
        }
    };

    let frac: i64 = match frac_str {
        None => 0,
        Some(f) if f.len() == 1 => f.parse::<i64>().ok()? * 10,
        Some(f) => f.parse::<i64>().ok()?,
    };

    let total = match whole.checked_mul(100).and_then(|w| w.checked_add(frac)) {
        Some(v) => v,
        None => {
            errors.push(format!("Invalid {field_name}: {raw}"));
            return None;
        }
    };

    let signed = if negative {
        match total.checked_neg() {
            Some(v) => v,
            None => {
                errors.push(format!("Invalid {field_name}: {raw}"));
                return None;
            }
        }
    } else {
        total
    };

    Some(Cents(signed))
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

const CHASE_ACH_TOKENS: &[&str] = &[
    "ORIG ID",
    "DESC DATE",
    "CO ENTRY DESCR",
    "SEC",
    "TRACE#",
    "EED",
    "IND ID",
    "IND NAME",
    "TRN",
];

/// Cleans verbose bank descriptions (Chase ACH, wires, internal transfers,
/// checks) into human-readable form while preserving raw values in
/// `mapped_values`. Matches Rails `BankCsvParser#clean_bank_description`.
pub fn clean_bank_description(desc: &str) -> Option<String> {
    let s = ruby_strip(desc);
    if s.chars().all(char::is_whitespace) {
        return None;
    }

    // Chase ACH: "ORIG CO NAME:ACME CORP  ORIG ID:123 DESC DATE:..."
    if let Some(after_prefix) = s.strip_prefix("ORIG CO NAME:") {
        let cut = find_token_with_delim(after_prefix, CHASE_ACH_TOKENS, false);
        let name = match cut {
            Some(idx) => ruby_strip(&after_prefix[..idx]),
            None => ruby_strip(after_prefix),
        };
        // Ruby `name.present?`: a name of only Unicode whitespace (e.g. NBSP) is blank.
        if !name.chars().all(char::is_whitespace) {
            return Some(name.to_owned());
        }
    }

    // Chase wire: "ONLINE DOMESTIC WIRE TRANSFER VIA: ... A/C: RECIPIENT REF: ... IMAD: ..."
    let first_line = s.split('\n').next().unwrap_or(s);
    let first_line_lower = first_line.to_ascii_lowercase();
    if first_line_lower.starts_with("online") && first_line_lower.contains("wire transfer") {
        if let Some(ac_pos) = s.find("A/C:") {
            let after_ac = s[ac_pos + "A/C:".len()..].trim_start_matches(is_ruby_ascii_ws);
            let end = find_earliest_ws_marker(after_ac, &["REF:", "IMAD:"], false).unwrap_or(after_ac.len());
            let recipient = ruby_strip(&after_ac[..end]);
            if !recipient.is_empty() {
                return Some(recipient.to_owned());
            }
        }
        if let Some(cut) = find_token_with_delim(s, &["IMAD", "TRN"], true) {
            return Some(ruby_strip(&s[..cut]).to_owned());
        }
        return Some(s.to_owned());
    }

    // Chase internal transfer: "Online Transfer to CHK ...7153 transaction#: 123 01/21"
    // Byte-slice with `get` so a multi-byte character at the cut cannot panic.
    if s.get(.."Online Transfer".len())
        .is_some_and(|p| p.eq_ignore_ascii_case("Online Transfer"))
    {
        if let Some(cut) = find_token_with_delim(s, &["transaction#"], true) {
            return Some(ruby_strip(&s[..cut]).to_owned());
        }
        return Some(s.to_owned());
    }

    // Collapse runs of ASCII spaces (matches Ruby `s.squeeze(" ").strip`).
    Some(ruby_strip(&squeeze_spaces(s)).to_owned())
}

/// Finds the earliest byte index in `s` matching `\s+(<token>)[:\s]`
/// (case-insensitive when `ignore_case` is true).
fn find_token_with_delim(s: &str, tokens: &[&str], ignore_case: bool) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if is_ruby_ascii_ws(ch) {
            let ws_start = i;
            let mut j = i + ch.len_utf8();
            while j < bytes.len() {
                let next_ch = s[j..].chars().next()?;
                if is_ruby_ascii_ws(next_ch) {
                    j += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            let rest = &s[j..];
            for &tok in tokens {
                if rest.len() > tok.len() {
                    let matches = if ignore_case {
                        rest.is_char_boundary(tok.len()) && rest[..tok.len()].eq_ignore_ascii_case(tok)
                    } else {
                        rest.starts_with(tok)
                    };
                    if matches {
                        let after = rest[tok.len()..].chars().next();
                        if after.is_some_and(|c| c == ':' || is_ruby_ascii_ws(c)) {
                            return Some(ws_start);
                        }
                    }
                }
            }
            i = j;
        } else {
            i += ch.len_utf8();
        }
    }
    None
}

/// Finds the earliest byte index in `s` matching `\s+(<marker>)`.
fn find_earliest_ws_marker(s: &str, markers: &[&str], ignore_case: bool) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if is_ruby_ascii_ws(ch) {
            let ws_start = i;
            let mut j = i + ch.len_utf8();
            while j < bytes.len() {
                let next_ch = s[j..].chars().next()?;
                if is_ruby_ascii_ws(next_ch) {
                    j += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            let rest = &s[j..];
            for &marker in markers {
                let matches = if ignore_case {
                    rest.len() >= marker.len()
                        && rest.is_char_boundary(marker.len())
                        && rest[..marker.len()].eq_ignore_ascii_case(marker)
                } else {
                    rest.starts_with(marker)
                };
                if matches {
                    return Some(ws_start);
                }
            }
            i = j;
        } else {
            i += ch.len_utf8();
        }
    }
    None
}

fn squeeze_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    out
}
