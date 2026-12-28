//! Pure domain rules for receipt text parsing, candidate scoring, fallback
//! decisions, and extraction status calculation (issue #105).
//!
//! No I/O, no clock, no database. OCR and PDF readers only supply text;
//! all money parsing (`Cents`), date validation, field scoring, and status
//! calculation live here.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::receipt::{self, ReceiptDocumentType, ReceiptStatus, StatusInput};

/// Schema/algorithm version persisted on `receipt_documents.extraction_version`.
pub const EXTRACTION_VERSION: i32 = 3;

/// Minimum candidate score required to skip OCR / preprocessed-image fallback.
pub const OCR_CONFIDENCE_THRESHOLD: u32 = 7;

/// Minimum normalized character count of PDF text layer before falling back to OCR.
pub const PDF_MIN_TEXT_CHARS: usize = 40;

/// Maximum number of PDF pages rendered/sent for OCR fallback.
pub const PDF_MAX_OCR_PAGES: u32 = 3;

/// Maximum characters kept for an extracted merchant name (matches Rails `truncate(120)`).
pub const MAX_MERCHANT_EXTRACTED_CHARS: usize = 120;

/// Default maximum attempts for a receipt extraction background job.
pub const DEFAULT_MAX_EXTRACTION_ATTEMPTS: i32 = 3;

/// Lease duration (seconds) after which a stuck `processing` job may be reclaimed.
pub const EXTRACTION_PROCESSING_LEASE_SECS: i64 = 300;

/// Confidence bucket derived from a candidate's numeric score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceLevel {
    High,
    Medium,
    Low,
}

impl ConfidenceLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            ConfidenceLevel::High => "high",
            ConfidenceLevel::Medium => "medium",
            ConfidenceLevel::Low => "low",
        }
    }

    pub const fn for_score(score: u32) -> Self {
        if score >= 8 {
            ConfidenceLevel::High
        } else if score >= 5 {
            ConfidenceLevel::Medium
        } else {
            ConfidenceLevel::Low
        }
    }
}

/// Lifecycle status of a row in `receipt_extraction_jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionJobStatus {
    Pending,
    Processing,
    Completed,
    Skipped,
    Failed,
}

impl ExtractionJobStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExtractionJobStatus::Pending => "pending",
            ExtractionJobStatus::Processing => "processing",
            ExtractionJobStatus::Completed => "completed",
            ExtractionJobStatus::Skipped => "skipped",
            ExtractionJobStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(ExtractionJobStatus::Pending),
            "processing" => Some(ExtractionJobStatus::Processing),
            "completed" => Some(ExtractionJobStatus::Completed),
            "skipped" => Some(ExtractionJobStatus::Skipped),
            "failed" => Some(ExtractionJobStatus::Failed),
            _ => None,
        }
    }
}

/// One extracted field value with its provenance source (`"pdftotext"`,
/// `"document_ai_ocr"`, `"metadata"`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedField<T> {
    pub value: T,
    pub source: String,
}

/// Structured fields parsed for one extraction candidate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedFields {
    pub merchant_name: Option<ExtractedField<String>>,
    pub total: Option<ExtractedField<Cents>>,
    pub tax: Option<ExtractedField<Cents>>,
    pub transaction_date: Option<ExtractedField<NaiveDate>>,
    pub card_last4: Option<ExtractedField<String>>,
}

impl ExtractedFields {
    pub fn field_count(&self) -> usize {
        usize::from(self.merchant_name.is_some())
            + usize::from(self.total.is_some())
            + usize::from(self.tax.is_some())
            + usize::from(self.transaction_date.is_some())
            + usize::from(self.card_last4.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.field_count() == 0
    }

    /// Scores extracted fields per issue #105:
    /// - `total`: 4 (2 if from `metadata`)
    /// - `merchant_name`: 3 (1 if from `metadata`)
    /// - `transaction_date`: 2 (1 if from `metadata`)
    /// - `card_last4`: +1
    /// - `tax`: +1
    pub fn score(&self) -> u32 {
        let mut score = 0u32;
        if let Some(ref f) = self.total {
            score += if f.source == "metadata" { 2 } else { 4 };
        }
        if let Some(ref f) = self.merchant_name {
            score += if f.source == "metadata" { 1 } else { 3 };
        }
        if let Some(ref f) = self.transaction_date {
            score += if f.source == "metadata" { 1 } else { 2 };
        }
        if self.card_last4.is_some() {
            score += 1;
        }
        if self.tax.is_some() {
            score += 1;
        }
        score
    }

    /// Serializes the extracted fields (without `_meta`) into the JSON shape
    /// expected by `receipt_documents.extraction_result`.
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        if let Some(ref f) = self.merchant_name {
            map.insert(
                "merchant_name".into(),
                field_json(Value::String(f.value.clone()), &f.source, &f.value),
            );
        }
        if let Some(ref f) = self.total {
            map.insert(
                "total".into(),
                field_json(json!(f.value.0), &f.source, &f.value.0.to_string()),
            );
        }
        if let Some(ref f) = self.tax {
            map.insert(
                "tax".into(),
                field_json(json!(f.value.0), &f.source, &f.value.0.to_string()),
            );
        }
        if let Some(ref f) = self.transaction_date {
            let iso = f.value.format("%Y-%m-%d").to_string();
            map.insert(
                "transaction_date".into(),
                field_json(Value::String(iso.clone()), &f.source, &iso),
            );
        }
        if let Some(ref f) = self.card_last4 {
            map.insert(
                "card_last4".into(),
                field_json(Value::String(f.value.clone()), &f.source, &f.value),
            );
        }
        map
    }
}

fn field_json(value: Value, source: &str, snippet: &str) -> Value {
    json!({
        "value": value,
        "confidence": "medium",
        "source": source,
        "snippet": snippet,
    })
}

/// One extraction attempt candidate (e.g. `pdf_text`, `pdf_ocr`, `image_ocr_original`,
/// `image_ocr_preprocessed`, or `metadata`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionCandidate {
    pub attempt: String,
    pub method: String,
    pub page_count: Option<u32>,
    pub fields: ExtractedFields,
    pub score: u32,
}

/// Final receipt extraction outcome ready to persist on `receipt_documents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionOutcome {
    pub success: bool,
    pub fields: ExtractedFields,
    /// Full JSONB payload including extracted field entries and `_meta`.
    pub extraction_result: Value,
    pub method: String,
    pub extraction_version: i32,
    pub page_count: u32,
    pub duration_ms: i32,
    pub confidence_score: u32,
    pub confidence_level: ConfidenceLevel,
    pub missing_required_fields: Vec<String>,
}

/// Joins optional filename and email subject into a single metadata hint string.
pub fn build_hint_text(filename: Option<&str>, email_subject: Option<&str>) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(f) = filename.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(f);
    }
    if let Some(s) = email_subject.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(s);
    }
    parts.join(" ")
}

/// Builds a scored candidate from optional document text and metadata hint text.
pub fn build_candidate(
    text: Option<&str>,
    method: impl Into<String>,
    page_count: Option<u32>,
    hint_text: &str,
    attempt: impl Into<String>,
) -> ExtractionCandidate {
    let method = method.into();
    let attempt = attempt.into();

    let merchant_from_text = text.and_then(extract_merchant);
    let merchant_name = match merchant_from_text {
        Some(v) => Some(ExtractedField {
            value: v,
            source: method.clone(),
        }),
        None => extract_merchant(hint_text).map(|v| ExtractedField {
            value: v,
            source: "metadata".into(),
        }),
    };

    let total_from_text = text.and_then(extract_total);
    let total = match total_from_text {
        Some(v) => Some(ExtractedField {
            value: v,
            source: method.clone(),
        }),
        None => extract_total(hint_text).map(|v| ExtractedField {
            value: v,
            source: "metadata".into(),
        }),
    };

    let tax = text.and_then(extract_tax).map(|v| ExtractedField {
        value: v,
        source: method.clone(),
    });

    let date_from_text = text.and_then(extract_date);
    let transaction_date = match date_from_text {
        Some(v) => Some(ExtractedField {
            value: v,
            source: method.clone(),
        }),
        None => extract_date(hint_text).map(|v| ExtractedField {
            value: v,
            source: "metadata".into(),
        }),
    };

    let card_last4 = text.and_then(extract_card_last4).map(|v| ExtractedField {
        value: v,
        source: method.clone(),
    });

    let fields = ExtractedFields {
        merchant_name,
        total,
        tax,
        transaction_date,
        card_last4,
    };
    let score = fields.score();

    ExtractionCandidate {
        attempt,
        method,
        page_count,
        fields,
        score,
    }
}

/// Selects the highest-scoring candidate. Ties prefer more extracted fields,
/// then non-metadata methods, then the earlier attempt (matching Ruby `max_by`).
pub fn choose_candidate(candidates: &[ExtractionCandidate]) -> ExtractionCandidate {
    let mut best: Option<&ExtractionCandidate> = None;
    for candidate in candidates {
        let key = candidate_rank(candidate);
        match best {
            None => best = Some(candidate),
            Some(current) if key > candidate_rank(current) => best = Some(candidate),
            _ => {}
        }
    }
    best.cloned().unwrap_or_else(|| ExtractionCandidate {
        attempt: "metadata".into(),
        method: "metadata".into(),
        page_count: Some(1),
        fields: ExtractedFields::default(),
        score: 0,
    })
}

fn candidate_rank(c: &ExtractionCandidate) -> (u32, usize, u8) {
    (c.score, c.fields.field_count(), u8::from(c.method != "metadata"))
}

/// Finalizes all extraction attempts into the persisted [`ExtractionOutcome`],
/// recording `_meta` with every attempt.
pub fn finalize_extraction(
    candidates: &[ExtractionCandidate],
    default_page_count: Option<u32>,
    duration_ms: i32,
) -> ExtractionOutcome {
    let chosen = choose_candidate(candidates);
    let success = !chosen.fields.is_empty();
    let confidence_level = ConfidenceLevel::for_score(chosen.score);

    let mut missing = Vec::new();
    if chosen.fields.total.is_none() {
        missing.push("total".into());
    }
    if chosen.fields.merchant_name.is_none() {
        missing.push("merchant".into());
    }

    let attempts: Vec<Value> = candidates
        .iter()
        .map(|c| {
            json!({
                "attempt": c.attempt,
                "method": c.method,
                "score": c.score,
                "field_count": c.fields.field_count(),
            })
        })
        .collect();

    let method = if chosen.method.is_empty() {
        "metadata".to_owned()
    } else {
        chosen.method.clone()
    };

    let mut result_map = chosen.fields.to_json_map();
    result_map.insert(
        "_meta".into(),
        json!({
            "confidence_score": chosen.score,
            "confidence_level": confidence_level.as_str(),
            "chosen_method": method,
            "attempts": attempts,
        }),
    );

    let page_count = chosen.page_count.or(default_page_count).unwrap_or(1).max(1);

    ExtractionOutcome {
        success,
        fields: chosen.fields,
        extraction_result: Value::Object(result_map),
        method,
        extraction_version: EXTRACTION_VERSION,
        page_count,
        duration_ms: duration_ms.max(0),
        confidence_score: chosen.score,
        confidence_level,
        missing_required_fields: missing,
    }
}

/// Returns `true` when PDF text-layer extraction should fall back to OCR:
/// - normalized text is empty,
/// - shorter than 40 characters,
/// - has neither a money pattern nor a date pattern, or
/// - candidate score is below [`OCR_CONFIDENCE_THRESHOLD`] (7).
pub fn should_ocr_pdf(pdf_text: &str, text_candidate: &ExtractionCandidate) -> bool {
    let normalized = normalize_whitespace(pdf_text);
    if normalized.is_empty() {
        return true;
    }
    if normalized.chars().count() < PDF_MIN_TEXT_CHARS {
        return true;
    }
    if !has_money_pattern(&normalized) && !has_date_pattern(&normalized) {
        return true;
    }
    text_candidate.score < OCR_CONFIDENCE_THRESHOLD
}

/// Returns `true` when preprocessed-image OCR should be attempted after
/// original-image OCR.
pub fn should_try_preprocessed_image_ocr(
    original_candidate: Option<&ExtractionCandidate>,
    preprocessing_applied: bool,
) -> bool {
    if !preprocessing_applied {
        return false;
    }
    match original_candidate {
        None => true,
        Some(c) => c.score < OCR_CONFIDENCE_THRESHOLD,
    }
}

/// Computes the number of PDF pages to OCR (1..=[`PDF_MAX_OCR_PAGES`]).
pub fn pdf_ocr_page_limit(page_count: Option<u32>) -> u32 {
    match page_count {
        Some(n) if n > 0 => n.min(PDF_MAX_OCR_PAGES),
        _ => 1,
    }
}

/// Computes the post-extraction receipt status: delegates to
/// [`receipt::compute_status`] and forces `error` when extraction failed and
/// neither total nor merchant is present (even on `unknown` documents, unless
/// already attached).
pub fn post_extraction_status(
    imported_transaction_id: Option<Uuid>,
    document_type: ReceiptDocumentType,
    extraction_success: bool,
    extracted_total_cents: Option<i64>,
    extracted_merchant_name: Option<&str>,
    extracted_transaction_date: Option<NaiveDate>,
) -> ReceiptStatus {
    let status = receipt::compute_status(StatusInput {
        imported_transaction_id,
        document_type,
        extraction_success: Some(extraction_success),
        extracted_total_cents,
        extracted_merchant_name,
        extracted_transaction_date,
    });
    if status == ReceiptStatus::Attached {
        return ReceiptStatus::Attached;
    }
    let has_merchant = extracted_merchant_name.is_some_and(|s| !s.trim().is_empty());
    if !extraction_success && extracted_total_cents.is_none() && !has_merchant {
        ReceiptStatus::Error
    } else {
        status
    }
}

/// Exponential retry backoff in seconds after a failed extraction attempt
/// (`attempt` is 1-based): 30s, 120s, 480s, capped at 3600s.
pub fn extraction_retry_backoff_seconds(attempt: i32) -> i64 {
    let exp = u32::try_from(attempt.saturating_sub(1)).unwrap_or(0).min(6);
    30i64.saturating_mul(4i64.saturating_pow(exp)).min(3_600)
}

// ── Pure field parsers ───────────────────────────────────────────────────────

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !is_word_byte(bytes[idx - 1])
}

fn is_word_boundary_after(bytes: &[u8], end: usize) -> bool {
    end >= bytes.len() || !is_word_byte(bytes[end])
}

/// Extracts the merchant name: first non-empty trimmed line longer than 2 chars
/// that is not a label (`receipt`, `invoice`, `page N`, `thank you`, `total`,
/// `amount`, `charged`, `tax`, `vat`, `gst`, `card ending`, `ending NNNN`) or a
/// bare date, truncated to [`MAX_MERCHANT_EXTRACTED_CHARS`].
pub fn extract_merchant(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| {
        !line.is_empty() && line.chars().count() > 2 && !is_excluded_merchant_label(line) && !is_bare_date_line(line)
    })?;
    Some(truncate_chars(line, MAX_MERCHANT_EXTRACTED_CHARS))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn starts_with_word_ci(line: &str, prefix: &str) -> bool {
    let lb = line.as_bytes();
    let pb = prefix.as_bytes();
    lb.len() >= pb.len() && lb[..pb.len()].eq_ignore_ascii_case(pb) && is_word_boundary_after(lb, pb.len())
}

fn is_excluded_merchant_label(line: &str) -> bool {
    const SIMPLE_LABELS: &[&str] = &[
        "receipt",
        "invoice",
        "thank you",
        "total",
        "amount",
        "charged",
        "tax",
        "vat",
        "gst",
        "card ending",
    ];
    if SIMPLE_LABELS.iter().any(|lbl| starts_with_word_ci(line, lbl)) {
        return true;
    }
    let lb = line.as_bytes();
    // `page \d+\b`
    if lb.len() >= 6 && lb[..5].eq_ignore_ascii_case(b"page ") {
        let mut i = 5;
        while i < lb.len() && lb[i].is_ascii_digit() {
            i += 1;
        }
        if i > 5 && is_word_boundary_after(lb, i) {
            return true;
        }
    }
    // `ending \d{4}\b`
    lb.len() >= 11
        && lb[..7].eq_ignore_ascii_case(b"ending ")
        && lb[7..11].iter().all(u8::is_ascii_digit)
        && is_word_boundary_after(lb, 11)
}

fn is_bare_date_line(line: &str) -> bool {
    let b = line.as_bytes();
    // ISO: YYYY-MM-DD
    if b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        return true;
    }
    // M/D/Y: \d{1,2}/\d{1,2}/\d{2,4}
    let parts: Vec<&str> = line.split('/').collect();
    if parts.len() == 3 {
        let (m, d, y) = (parts[0], parts[1], parts[2]);
        if (1..=2).contains(&m.len())
            && (1..=2).contains(&d.len())
            && (2..=4).contains(&y.len())
            && m.bytes().all(|c| c.is_ascii_digit())
            && d.bytes().all(|c| c.is_ascii_digit())
            && y.bytes().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn line_contains_any_word_ci(line: &str, words: &[&str]) -> bool {
    let lb = line.as_bytes();
    for word in words {
        let wb = word.as_bytes();
        if wb.is_empty() || lb.len() < wb.len() {
            continue;
        }
        for start in 0..=lb.len() - wb.len() {
            if lb[start..start + wb.len()].eq_ignore_ascii_case(wb)
                && is_word_boundary_before(lb, start)
                && is_word_boundary_after(lb, start + wb.len())
            {
                return true;
            }
        }
    }
    false
}

/// Extracts the total amount: first money amount on the first line mentioning
/// `total`, `amount`, or `charged` (whole-word, case-insensitive), else the
/// largest money amount anywhere in `text`.
pub fn extract_total(text: &str) -> Option<Cents> {
    if let Some(line) = text
        .lines()
        .find(|l| line_contains_any_word_ci(l, &["total", "amount", "charged"]))
        && let Some(amount) = first_money_in_line(line)
    {
        return Some(amount);
    }
    extract_all_money(text).into_iter().max()
}

/// Extracts the tax amount: first money amount on the first line mentioning
/// `tax`, `vat`, or `gst` (whole-word, case-insensitive).
pub fn extract_tax(text: &str) -> Option<Cents> {
    let line = text
        .lines()
        .find(|l| line_contains_any_word_ci(l, &["tax", "vat", "gst"]))?;
    first_money_in_line(line)
}

/// Returns `true` if `text` contains at least one valid money pattern.
pub fn has_money_pattern(text: &str) -> bool {
    text.lines().any(|line| first_money_in_line(line).is_some())
}

/// Extracts all exact money amounts (2 decimal digits, optional `$`/`US$`,
/// optional thousands separators, optional leading `-` or enclosing `(...)`)
/// from `text`, line by line.
pub fn extract_all_money(text: &str) -> Vec<Cents> {
    let mut out = Vec::new();
    for line in text.lines() {
        scan_money_in_line(line, &mut out);
    }
    out
}

fn first_money_in_line(line: &str) -> Option<Cents> {
    let mut found = Vec::new();
    scan_money_in_line(line, &mut found);
    found.into_iter().next()
}

fn scan_money_in_line(line: &str, out: &mut Vec<Cents>) {
    let b = line.as_bytes();
    let len = b.len();
    let mut i = 0;
    while i < len {
        if let Some((amount, next_i)) = try_parse_money_at(line, b, i) {
            out.push(amount);
            i = next_i;
        } else {
            i += 1;
        }
    }
}

/// Attempts to parse a money token starting at byte index `start` in `line`.
/// Supports:
/// - `$12.34`, `US$12.34`, `$ 1,234.56`, `12.34`
/// - negative: `-12.34`, `-$12.34`, `$-12.34`, `-US$12.34`, `US$-12.34`
/// - parenthesized negative: `($12.34)`, `(US$12.34)`, `(12.34)`, `$(12.34)`, `US$(12.34)`
///
/// Refuses tokens with more than 2 decimal digits (e.g. `12.345`) or chained
/// decimals (e.g. `1.2.34`). Always parses via `Cents::from_str` (no floats).
fn try_parse_money_at(line: &str, b: &[u8], start: usize) -> Option<(Cents, usize)> {
    let len = b.len();
    if start >= len {
        return None;
    }

    // Do not start mid-number or after a decimal point (e.g. `1.2.34`).
    if start > 0 && (b[start - 1].is_ascii_digit() || b[start - 1] == b'.' || b[start - 1] == b',') {
        return None;
    }

    let mut pos = start;
    let mut negative = false;
    let mut expect_close_paren = false;

    // Case A: opening paren before currency/number, e.g. `($12.34)` or `(12.34)`
    if b[pos] == b'(' {
        expect_close_paren = true;
        negative = true;
        pos += 1;
        pos = skip_hws(b, pos);
    }

    // Optional leading minus before currency, e.g. `-$12.34` or `-US$12.34`
    if !expect_close_paren && pos < len && b[pos] == b'-' {
        if pos > 0 && b[pos - 1].is_ascii_alphanumeric() {
            return None;
        }
        negative = true;
        pos += 1;
    }

    // Optional currency prefix: `US$` or `$`
    let has_currency = if pos + 3 <= len && b[pos..pos + 3].eq_ignore_ascii_case(b"US$") {
        if pos > 0 && b[pos - 1].is_ascii_alphanumeric() {
            return None;
        }
        pos += 3;
        true
    } else if pos < len && b[pos] == b'$' {
        pos += 1;
        true
    } else {
        false
    };

    if has_currency {
        pos = skip_hws(b, pos);
        // Handle `$(12.34)` or `US$(12.34)`
        if !negative && !expect_close_paren && pos < len && b[pos] == b'(' {
            expect_close_paren = true;
            negative = true;
            pos += 1;
            pos = skip_hws(b, pos);
        }
        // Handle `$-12.34` or `US$-12.34`
        if !negative && !expect_close_paren && pos < len && b[pos] == b'-' {
            negative = true;
            pos += 1;
        }
    }

    // Must start digits here.
    let num_start = pos;
    if num_start >= len || !b[num_start].is_ascii_digit() {
        return None;
    }
    // If no currency/paren/minus prefix, ensure we are not embedded inside an identifier like `ID12.34`.
    if !has_currency && !negative && !expect_close_paren && num_start > 0 && b[num_start - 1].is_ascii_alphabetic() {
        return None;
    }

    // Read whole-part digits and optional valid thousands commas.
    let mut prev_comma = false;
    while pos < len && (b[pos].is_ascii_digit() || b[pos] == b',') {
        if b[pos] == b',' {
            if prev_comma || pos == num_start {
                return None;
            }
            prev_comma = true;
        } else {
            prev_comma = false;
        }
        pos += 1;
    }
    if prev_comma {
        return None;
    }
    let whole_end = pos;

    // Validate comma grouping if commas are present (1..=3 digits, then `,ddd` repeats).
    let whole_str = &line[num_start..whole_end];
    if whole_str.contains(',') && !is_valid_thousands_grouped(whole_str) {
        return None;
    }

    // Must have `.dd` (exact 2 decimal digits).
    if pos + 3 > len || b[pos] != b'.' || !b[pos + 1].is_ascii_digit() || !b[pos + 2].is_ascii_digit() {
        return None;
    }
    let num_end = pos + 3;
    pos = num_end;

    // Refuse more than 2 decimal digits (e.g. `12.345`) or dotted version numbers
    // (e.g. `12.34.56`), while allowing trailing punctuation (`$45.00.`) or file
    // extensions (`$45.00.pdf`).
    if pos < len && (b[pos].is_ascii_digit() || (b[pos] == b'.' && pos + 1 < len && b[pos + 1].is_ascii_digit())) {
        return None;
    }

    if expect_close_paren {
        pos = skip_hws(b, pos);
        if pos >= len || b[pos] != b')' {
            return None;
        }
        pos += 1;
    }

    // Refuse trailing alphabetic characters immediately glued to the amount (e.g. `12.34px`) unless closed paren.
    if !expect_close_paren && pos < len && b[pos].is_ascii_alphabetic() {
        return None;
    }

    let raw_num = &line[num_start..num_end];
    let parsed = raw_num.parse::<Cents>().ok()?;
    let signed = if negative {
        Cents(parsed.0.checked_neg()?)
    } else {
        parsed
    };
    Some((signed, pos))
}

fn skip_hws(b: &[u8], mut pos: usize) -> usize {
    while pos < b.len() && (b[pos] == b' ' || b[pos] == b'\t') {
        pos += 1;
    }
    pos
}

fn is_valid_thousands_grouped(s: &str) -> bool {
    let mut parts = s.split(',');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(1..=3).contains(&first.len()) || !first.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    parts.all(|p| p.len() == 3 && p.bytes().all(|c| c.is_ascii_digit()))
}

/// Extracts the first valid date in `text`: ISO `YYYY-MM-DD` first, else US
/// `M/D/Y` (2-digit years add 2000; impossible dates are refused).
pub fn extract_date(text: &str) -> Option<NaiveDate> {
    extract_iso_date(text).or_else(|| extract_mdy_date(text))
}

/// Returns `true` if `text` contains at least one valid ISO or M/D/Y date.
pub fn has_date_pattern(text: &str) -> bool {
    extract_date(text).is_some()
}

fn extract_iso_date(text: &str) -> Option<NaiveDate> {
    let b = text.as_bytes();
    if b.len() < 10 {
        return None;
    }
    for i in 0..=b.len() - 10 {
        if !is_word_boundary_before(b, i) || !is_word_boundary_after(b, i + 10) {
            continue;
        }
        if b[i + 4] != b'-' || b[i + 7] != b'-' {
            continue;
        }
        if !b[i..i + 4].iter().all(u8::is_ascii_digit)
            || !b[i + 5..i + 7].iter().all(u8::is_ascii_digit)
            || !b[i + 8..i + 10].iter().all(u8::is_ascii_digit)
        {
            continue;
        }
        let year: i32 = text[i..i + 4].parse().ok()?;
        let month: u32 = text[i + 5..i + 7].parse().ok()?;
        let day: u32 = text[i + 8..i + 10].parse().ok()?;
        if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
            return Some(date);
        }
    }
    None
}

fn extract_mdy_date(text: &str) -> Option<NaiveDate> {
    let b = text.as_bytes();
    let len = b.len();
    let mut i = 0;
    while i < len {
        if !b[i].is_ascii_digit() || !is_word_boundary_before(b, i) {
            i += 1;
            continue;
        }
        // Month: 1-2 digits
        let m_start = i;
        let mut p = i;
        while p < len && b[p].is_ascii_digit() && p - m_start < 2 {
            p += 1;
        }
        let m_end = p;
        if p >= len || b[p] != b'/' {
            i += 1;
            continue;
        }
        p += 1;
        // Day: 1-2 digits
        let d_start = p;
        while p < len && b[p].is_ascii_digit() && p - d_start < 2 {
            p += 1;
        }
        let d_end = p;
        if d_end == d_start || p >= len || b[p] != b'/' {
            i += 1;
            continue;
        }
        p += 1;
        // Year: 2 or 4 digits (read all consecutive digits to enforce exact boundary)
        let y_start = p;
        while p < len && b[p].is_ascii_digit() {
            p += 1;
        }
        let y_end = p;
        let y_len = y_end - y_start;
        if (y_len == 2 || y_len == 4) && is_word_boundary_after(b, y_end) {
            let month: u32 = text[m_start..m_end].parse().ok()?;
            let day: u32 = text[d_start..d_end].parse().ok()?;
            let mut year: i32 = text[y_start..y_end].parse().ok()?;
            if y_len == 2 {
                year += 2000;
            }
            if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
                return Some(date);
            }
        }
        i += 1;
    }
    None
}

/// Extracts card last 4 digits after `ending`, `last 4` / `last4`, or `card`
/// (case-insensitive, up to 8 non-digit characters between the keyword and 4
/// digits at a word boundary).
pub fn extract_card_last4(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let len = b.len();
    let mut i = 0;
    while i < len {
        if !is_word_boundary_before(b, i) {
            i += 1;
            continue;
        }
        let kw_end = match_card_keyword(b, i);
        if let Some(after_kw) = kw_end {
            // Up to 8 non-ASCII-digit characters (counting chars, not just bytes).
            let tail = &text[after_kw..];
            let mut non_digits = 0usize;
            for (rel_idx, ch) in tail.char_indices() {
                if ch.is_ascii_digit() {
                    let digit_start = after_kw + rel_idx;
                    if digit_start + 4 <= len
                        && b[digit_start..digit_start + 4].iter().all(u8::is_ascii_digit)
                        && is_word_boundary_after(b, digit_start + 4)
                    {
                        return Some(text[digit_start..digit_start + 4].to_owned());
                    }
                    break;
                }
                non_digits += 1;
                if non_digits > 8 {
                    break;
                }
            }
        }
        i += 1;
    }
    None
}

fn match_card_keyword(b: &[u8], start: usize) -> Option<usize> {
    let len = b.len();
    if start + 6 <= len && b[start..start + 6].eq_ignore_ascii_case(b"ending") {
        return Some(start + 6);
    }
    if start + 4 <= len && b[start..start + 4].eq_ignore_ascii_case(b"card") {
        return Some(start + 4);
    }
    if start + 5 <= len && b[start..start + 4].eq_ignore_ascii_case(b"last") {
        let mut p = start + 4;
        while p < len && b[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < len && b[p] == b'4' {
            return Some(p + 1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn merchant_extraction_table() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\n",
                Some("NORTHWIND SUPPLY"),
            ),
            (
                "Receipt\nInvoice #42\nPage 1\nThank you\nCASCADE HARDWARE\nTOTAL $10.00",
                Some("CASCADE HARDWARE"),
            ),
            (
                "Total $25.00\nAmount $25.00\nCharged $25.00\nTax $2.00\nVAT $1.00\nGST $0.50\nCard ending 1234\nEnding 1234\n06/26/2026\n2026-06-26\nAB\nPINES COFFEE",
                Some("PINES COFFEE"),
            ),
            ("Receipt #100\n06/26/2026\nTOTAL $12.00\n", None),
            ("  \n  XY  \n  ", None),
            ("  ABC  \nTOTAL $9.99", Some("ABC")),
            ("Receipts & Co\nTOTAL $50.00", Some("Receipts & Co")),
            ("receipt.png Northwind receipt", None),
            (
                "northwind-receipt.png Receipt from Northwind",
                Some("northwind-receipt.png Receipt from Northwind"),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                extract_merchant(input).as_deref(),
                *expected,
                "extract_merchant({input:?})"
            );
        }

        // Truncates long merchant lines to 120 chars.
        let long = "A".repeat(150);
        let truncated = extract_merchant(&long).unwrap();
        assert_eq!(truncated.chars().count(), 120);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn money_and_total_extraction_table() {
        let cases: &[(&str, Option<i64>)] = &[
            ("NORTHWIND SUPPLY\nTOTAL $364.18\n", Some(36_418)),
            ("Subtotal $100.00\nTax $8.25\nTotal US$ 1,234.56", Some(123_456)),
            ("Amount Charged: $76.40", Some(7_640)),
            ("Charged 45.00 to card", Some(4_500)),
            ("Item A $12.00\nItem B $34.50\nItem C $5.25", Some(3_450)),
            ("REFUND TOTAL -$25.00", Some(-2_500)),
            ("REFUND TOTAL $-25.00", Some(-2_500)),
            ("CREDIT TOTAL ($19.95)", Some(-1_995)),
            ("CREDIT TOTAL $(19.95)", Some(-1_995)),
            ("CREDIT TOTAL (19.95)", Some(-1_995)),
            ("TOTAL $12.345", None),
            ("Version 1.2.34 only", None),
            ("Version 12.34.56 only", None),
            ("You were charged $45.00.", Some(4_500)),
            ("No money here", None),
            // Subtotal must NOT match `total` keyword; falls through to largest amount.
            ("Subtotal $10.00\nShipping $5.00\nGrand $15.00", Some(1_500)),
            // Total line with no amount falls through to largest amount.
            ("Total Due:\n$72.40\n$10.00", Some(7_240)),
        ];
        for (input, expected) in cases {
            assert_eq!(extract_total(input).map(|c| c.0), *expected, "extract_total({input:?})");
        }
    }

    #[test]
    fn tax_extraction_table() {
        let cases: &[(&str, Option<i64>)] = &[
            ("Subtotal $100.00\nSales Tax $8.87\nTotal $108.87", Some(887)),
            ("VAT: US$12.50\nTotal: US$112.50", Some(1_250)),
            ("GST 4.20", Some(420)),
            ("Taxable items $50.00\nTotal $50.00", None),
            ("Tax included\nTotal $20.00", None),
        ];
        for (input, expected) in cases {
            assert_eq!(extract_tax(input).map(|c| c.0), *expected, "extract_tax({input:?})");
        }
    }

    #[test]
    fn date_extraction_table() {
        let cases: &[(&str, Option<&str>)] = &[
            ("Date: 2026-06-26", Some("2026-06-26")),
            ("Purchased 06/26/2026 at store", Some("2026-06-26")),
            ("Date 6/5/26", Some("2026-06-05")),
            // ISO takes precedence over M/D/Y (matching Rails DATE_PATTERNS order).
            ("01/02/2025 and 2026-06-26", Some("2026-06-26")),
            // Impossible dates are refused.
            ("Date: 2026-02-30", None),
            ("Date: 2025-02-29", None),
            ("Date: 2024-02-29", Some("2024-02-29")),
            ("Date: 13/45/2026", None),
            ("Date: 04/31/2026", None),
            ("Date: 01/02/123", None),
            // Skips bogus ISO-looking code to find valid date.
            ("Order 2026-99-99 on 06/27/2026", Some("2026-06-27")),
            ("No date here", None),
        ];
        for (input, expected) in cases {
            let got = extract_date(input).map(|d| d.format("%Y-%m-%d").to_string());
            assert_eq!(got.as_deref(), *expected, "extract_date({input:?})");
        }
    }

    #[test]
    fn card_last4_extraction_table() {
        let cases: &[(&str, Option<&str>)] = &[
            ("CARD ENDING 1234", Some("1234")),
            ("Visa ending in 4821", Some("4821")),
            ("Last 4: 9012", Some("9012")),
            ("last4 5678", Some("5678")),
            ("Card: ****3456", Some("3456")),
            ("Card number ending 7890", Some("7890")),
            ("Card ending 12345", None),
            ("Card ending 123", None),
            ("Card ............ 1234", None),
            ("Cash payment", None),
        ];
        for (input, expected) in cases {
            assert_eq!(
                extract_card_last4(input).as_deref(),
                *expected,
                "extract_card_last4({input:?})"
            );
        }
    }

    #[test]
    fn scoring_confidence_and_tie_breaking_rules() {
        // Full text candidate: total(4) + merchant(3) + date(2) + card(1) + tax(1) = 11 -> High.
        let full = build_candidate(
            Some("NORTHWIND SUPPLY\n06/26/2026\nTAX $32.10\nTOTAL $364.18\nCARD ENDING 4821\n"),
            "document_ai_ocr",
            Some(1),
            "receipt.png",
            "image_ocr_original",
        );
        assert_eq!(full.score, 11);
        assert_eq!(ConfidenceLevel::for_score(full.score), ConfidenceLevel::High);

        // Metadata-only candidate: total(2) + merchant(1) + date(1) = 4 -> Low.
        let meta = build_candidate(None, "metadata", Some(1), "Northwind-2026-06-26-$45.00.pdf", "metadata");
        assert_eq!(meta.score, 4);
        assert_eq!(ConfidenceLevel::for_score(meta.score), ConfidenceLevel::Low);
        assert_eq!(meta.fields.total.as_ref().unwrap().source, "metadata");
        assert_eq!(meta.fields.merchant_name.as_ref().unwrap().source, "metadata");
        assert_eq!(meta.fields.transaction_date.as_ref().unwrap().source, "metadata");

        // Confidence thresholds: high >= 8, medium >= 5, else low.
        assert_eq!(ConfidenceLevel::for_score(8), ConfidenceLevel::High);
        assert_eq!(ConfidenceLevel::for_score(7), ConfidenceLevel::Medium);
        assert_eq!(ConfidenceLevel::for_score(5), ConfidenceLevel::Medium);
        assert_eq!(ConfidenceLevel::for_score(4), ConfidenceLevel::Low);

        // Tie on score: prefer more fields.
        let fewer_fields = ExtractionCandidate {
            attempt: "a".into(),
            method: "pdftotext".into(),
            page_count: Some(1),
            fields: ExtractedFields {
                total: Some(ExtractedField {
                    value: Cents(1000),
                    source: "pdftotext".into(),
                }),
                ..Default::default()
            },
            score: 4,
        };
        let more_fields = ExtractionCandidate {
            attempt: "b".into(),
            method: "metadata".into(),
            page_count: Some(1),
            fields: ExtractedFields {
                total: Some(ExtractedField {
                    value: Cents(1000),
                    source: "metadata".into(),
                }),
                merchant_name: Some(ExtractedField {
                    value: "Northwind".into(),
                    source: "metadata".into(),
                }),
                transaction_date: Some(ExtractedField {
                    value: NaiveDate::from_ymd_opt(2026, 6, 26).unwrap(),
                    source: "metadata".into(),
                }),
                ..Default::default()
            },
            score: 4,
        };
        assert_eq!(
            choose_candidate(&[fewer_fields.clone(), more_fields.clone()]).attempt,
            "b"
        );

        // Tie on score AND field count: prefer non-metadata over metadata.
        let meta_one = ExtractionCandidate {
            attempt: "meta".into(),
            method: "metadata".into(),
            page_count: Some(1),
            fields: ExtractedFields {
                merchant_name: Some(ExtractedField {
                    value: "Northwind".into(),
                    source: "metadata".into(),
                }),
                ..Default::default()
            },
            score: 1,
        };
        let text_one = ExtractionCandidate {
            attempt: "text".into(),
            method: "pdftotext".into(),
            page_count: Some(1),
            fields: ExtractedFields {
                merchant_name: Some(ExtractedField {
                    value: "Northwind".into(),
                    source: "metadata".into(),
                }),
                ..Default::default()
            },
            score: 1,
        };
        assert_eq!(choose_candidate(&[meta_one, text_one]).attempt, "text");

        // Complete tie: keeps first candidate.
        let first = build_candidate(
            Some("NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\n"),
            "document_ai_ocr",
            Some(1),
            "",
            "image_ocr_original",
        );
        let second = build_candidate(
            Some("NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\n"),
            "document_ai_ocr_preprocessed",
            Some(1),
            "",
            "image_ocr_preprocessed",
        );
        assert_eq!(choose_candidate(&[first, second]).attempt, "image_ocr_original");
    }

    #[test]
    fn pdf_and_image_fallback_rules_match_spec() {
        // Empty text -> OCR.
        let empty_c = build_candidate(Some(""), "pdftotext", Some(1), "", "pdf_text");
        assert!(should_ocr_pdf("", &empty_c));

        // Short (< 40 chars) even if score >= 7 -> OCR.
        let short_text = "CASCADE CO\n06/28/2026\nTOTAL $76.40";
        assert!(normalize_whitespace(short_text).chars().count() < 40);
        let short_c = build_candidate(Some(short_text), "pdftotext", Some(1), "", "pdf_text");
        assert!(short_c.score >= OCR_CONFIDENCE_THRESHOLD);
        assert!(should_ocr_pdf(short_text, &short_c));

        // >= 40 chars but no money or date -> OCR.
        let no_pattern = "CASCADE HARDWARE GENERAL STORE RECEIPT SUMMARY THANK YOU FOR VISITING";
        let no_pattern_c = build_candidate(Some(no_pattern), "pdftotext", Some(1), "", "pdf_text");
        assert!(should_ocr_pdf(no_pattern, &no_pattern_c));

        // >= 40 chars with money, but score < 7 (e.g. only total = 4) -> OCR.
        let low_score_text = "Receipt #1001 for your recent purchase at store\nTOTAL $42.00\n";
        let low_score_c = build_candidate(Some(low_score_text), "pdftotext", Some(1), "", "pdf_text");
        assert_eq!(low_score_c.score, 4);
        assert!(should_ocr_pdf(low_score_text, &low_score_c));

        // >= 40 chars with money/date AND score >= 7 -> skip OCR.
        let good_text = "CASCADE HARDWARE SUPPLY\n06/28/2026\nSUBTOTAL $69.40\nTAX $7.00\nTOTAL $76.40\n";
        let good_c = build_candidate(Some(good_text), "pdftotext", Some(1), "", "pdf_text");
        assert!(good_c.score >= OCR_CONFIDENCE_THRESHOLD);
        assert!(!should_ocr_pdf(good_text, &good_c));

        // Image preprocessing fallback rules.
        assert!(!should_try_preprocessed_image_ocr(None, false));
        assert!(should_try_preprocessed_image_ocr(None, true));
        assert!(should_try_preprocessed_image_ocr(Some(&low_score_c), true));
        assert!(!should_try_preprocessed_image_ocr(Some(&good_c), true));

        // PDF OCR page cap is 1..=3.
        assert_eq!(pdf_ocr_page_limit(None), 1);
        assert_eq!(pdf_ocr_page_limit(Some(0)), 1);
        assert_eq!(pdf_ocr_page_limit(Some(2)), 2);
        assert_eq!(pdf_ocr_page_limit(Some(10)), 3);
    }

    #[test]
    fn finalize_records_meta_and_missing_required_fields() {
        let ocr = build_candidate(
            Some("NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\nCARD ENDING 4821\n"),
            "document_ai_ocr",
            Some(1),
            "receipt.png Northwind receipt",
            "image_ocr_original",
        );
        let meta = build_candidate(None, "metadata", Some(1), "receipt.png Northwind receipt", "metadata");
        let outcome = finalize_extraction(&[ocr, meta], Some(1), 42);
        assert!(outcome.success);
        assert_eq!(outcome.extraction_version, 3);
        assert_eq!(outcome.method, "document_ai_ocr");
        assert_eq!(outcome.confidence_score, 10);
        assert_eq!(outcome.confidence_level, ConfidenceLevel::High);
        assert!(outcome.missing_required_fields.is_empty());
        assert_eq!(outcome.extraction_result["merchant_name"]["value"], "NORTHWIND SUPPLY");
        assert_eq!(outcome.extraction_result["total"]["value"], 36_418);
        assert_eq!(outcome.extraction_result["transaction_date"]["value"], "2026-06-26");
        assert_eq!(outcome.extraction_result["card_last4"]["value"], "4821");
        assert_eq!(outcome.extraction_result["_meta"]["confidence_level"], "high");
        assert_eq!(outcome.extraction_result["_meta"]["confidence_score"], 10);
        assert_eq!(outcome.extraction_result["_meta"]["chosen_method"], "document_ai_ocr");
        assert_eq!(
            outcome.extraction_result["_meta"]["attempts"].as_array().unwrap().len(),
            2
        );

        // Empty extraction marks success = false and both total + merchant missing.
        let empty_meta = build_candidate(None, "metadata", Some(1), "receipt.png", "metadata");
        let empty_outcome = finalize_extraction(&[empty_meta], Some(1), 5);
        assert!(!empty_outcome.success);
        assert_eq!(empty_outcome.missing_required_fields, vec!["total", "merchant"]);
    }

    #[test]
    fn post_extraction_status_forces_error_when_failed_and_no_total_or_merchant() {
        // Unknown document where extraction failed and found neither total nor merchant -> forced Error.
        assert_eq!(
            post_extraction_status(None, ReceiptDocumentType::Unknown, false, None, None, None),
            ReceiptStatus::Error
        );
        // Unknown document where extraction failed but a manual merchant already exists -> stays NeedsReview.
        assert_eq!(
            post_extraction_status(None, ReceiptDocumentType::Unknown, false, None, Some("Northwind"), None),
            ReceiptStatus::NeedsReview
        );
        // Attached document is never downgraded to Error.
        assert_eq!(
            post_extraction_status(
                Some(Uuid::now_v7()),
                ReceiptDocumentType::Receipt,
                false,
                None,
                None,
                None
            ),
            ReceiptStatus::Attached
        );
        // Ready when success + total + merchant.
        assert_eq!(
            post_extraction_status(
                None,
                ReceiptDocumentType::Receipt,
                true,
                Some(36_418),
                Some("Northwind"),
                None
            ),
            ReceiptStatus::Ready
        );
    }

    #[test]
    fn retry_backoff_grows_exponentially_and_caps() {
        assert_eq!(extraction_retry_backoff_seconds(1), 30);
        assert_eq!(extraction_retry_backoff_seconds(2), 120);
        assert_eq!(extraction_retry_backoff_seconds(3), 480);
        assert_eq!(extraction_retry_backoff_seconds(10), 3_600);
    }

    proptest! {
        #[test]
        fn money_round_trips_for_positive_negative_and_parenthesized(cents in -999_999_999i64..=999_999_999i64) {
            let formatted = Cents(cents).to_string();
            let line = format!("TOTAL ${formatted}");
            prop_assert_eq!(extract_total(&line), Some(Cents(cents)));

            if cents > 0 {
                let parens = format!("TOTAL (${formatted})");
                prop_assert_eq!(extract_total(&parens), Some(Cents(-cents)));
            }
        }

        #[test]
        fn score_is_always_bounded_between_0_and_11(
            has_total in any::<bool>(),
            total_meta in any::<bool>(),
            has_merchant in any::<bool>(),
            merchant_meta in any::<bool>(),
            has_date in any::<bool>(),
            date_meta in any::<bool>(),
            has_card in any::<bool>(),
            has_tax in any::<bool>(),
        ) {
            let fields = ExtractedFields {
                total: has_total.then(|| ExtractedField {
                    value: Cents(100),
                    source: if total_meta { "metadata".into() } else { "pdftotext".into() },
                }),
                merchant_name: has_merchant.then(|| ExtractedField {
                    value: "Northwind".into(),
                    source: if merchant_meta { "metadata".into() } else { "pdftotext".into() },
                }),
                transaction_date: has_date.then(|| ExtractedField {
                    value: NaiveDate::from_ymd_opt(2026, 6, 26).unwrap(),
                    source: if date_meta { "metadata".into() } else { "pdftotext".into() },
                }),
                card_last4: has_card.then(|| ExtractedField {
                    value: "4821".into(),
                    source: "pdftotext".into(),
                }),
                tax: has_tax.then(|| ExtractedField {
                    value: Cents(10),
                    source: "pdftotext".into(),
                }),
            };
            let s = fields.score();
            prop_assert!(s <= 11);
            if fields.is_empty() {
                prop_assert_eq!(s, 0);
            } else {
                prop_assert!(s >= 1);
            }
        }
    }
}
