//! Pure domain rules for receipt documents (upload, review, attach, and bill-review hand-off).
//!
//! No I/O, no clock, no database. Handles:
//! - Receipt source (`upload`, `email`), status (`received`, `extracting`,
//!   `needs_review`, `ready`, `attached`, `error`), and document type (`receipt`, `unknown`)
//! - Bill-review hand-off destination (`payvy`, SEAM(#130)) and status (`pending`, `sent`, `failed`)
//! - Exact Rails `compute_status` state machine
//! - Upload validation (PDF, PNG, JPEG, GIF, WebP; max 20 MB; magic-byte verification)
//! - Field validators (filename, merchant name, ISO currency, card last 4)
//! - Content-hash object storage keys (`companies/<company_id>/receipts/<sha256>.<ext>`)

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::account::ParseEnumError;
use crate::attachment::{
    self, AllowedContentType, DOWNLOAD_URL_TTL_SECS as ATTACHMENT_DOWNLOAD_TTL_SECS, MAX_ATTACHMENT_BASE64_LEN,
    MAX_ATTACHMENT_BYTES,
};

/// Maximum permitted receipt document size: 20 MiB (20,971,520 bytes).
pub const MAX_RECEIPT_BYTES: usize = MAX_ATTACHMENT_BYTES;

/// Maximum length of a base64-encoded payload that can decode to `<= MAX_RECEIPT_BYTES`.
pub const MAX_RECEIPT_BASE64_LEN: usize = MAX_ATTACHMENT_BASE64_LEN;

/// Default presigned download URL lifetime in seconds (1 hour).
pub const DOWNLOAD_URL_TTL_SECS: u64 = ATTACHMENT_DOWNLOAD_TTL_SECS;

/// Rolling window (in days) for receipt inbox stats.
pub const STATS_WINDOW_DAYS: i64 = 30;

/// Maximum permitted length for `extracted_merchant_name` (in characters).
pub const MAX_MERCHANT_NAME_CHARS: usize = 255;

/// How a receipt document entered VisiBooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptSource {
    #[default]
    Upload,
    Email,
}

impl ReceiptSource {
    pub const ALL: &'static [ReceiptSource] = &[ReceiptSource::Upload, ReceiptSource::Email];

    pub const fn as_str(self) -> &'static str {
        match self {
            ReceiptSource::Upload => "upload",
            ReceiptSource::Email => "email",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "upload" => Some(ReceiptSource::Upload),
            "email" => Some(ReceiptSource::Email),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`upload: 0, email: 1`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(ReceiptSource::Upload),
            1 => Some(ReceiptSource::Email),
            _ => None,
        }
    }
}

impl fmt::Display for ReceiptSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReceiptSource {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "receipt_source",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle status of a receipt document in the inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    #[default]
    Received,
    Extracting,
    NeedsReview,
    Ready,
    Attached,
    Error,
}

impl ReceiptStatus {
    pub const ALL: &'static [ReceiptStatus] = &[
        ReceiptStatus::Received,
        ReceiptStatus::Extracting,
        ReceiptStatus::NeedsReview,
        ReceiptStatus::Ready,
        ReceiptStatus::Attached,
        ReceiptStatus::Error,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ReceiptStatus::Received => "received",
            ReceiptStatus::Extracting => "extracting",
            ReceiptStatus::NeedsReview => "needs_review",
            ReceiptStatus::Ready => "ready",
            ReceiptStatus::Attached => "attached",
            ReceiptStatus::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "received" => Some(ReceiptStatus::Received),
            "extracting" => Some(ReceiptStatus::Extracting),
            "needs_review" => Some(ReceiptStatus::NeedsReview),
            "ready" => Some(ReceiptStatus::Ready),
            "attached" => Some(ReceiptStatus::Attached),
            "error" => Some(ReceiptStatus::Error),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum
    /// (`received: 0, extracting: 1, needs_review: 2, ready: 3, attached: 4, error: 5`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(ReceiptStatus::Received),
            1 => Some(ReceiptStatus::Extracting),
            2 => Some(ReceiptStatus::NeedsReview),
            3 => Some(ReceiptStatus::Ready),
            4 => Some(ReceiptStatus::Attached),
            5 => Some(ReceiptStatus::Error),
            _ => None,
        }
    }
}

impl fmt::Display for ReceiptStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReceiptStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "receipt_status",
            value: s.to_owned(),
        })
    }
}

/// Classification of a receipt inbox document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptDocumentType {
    #[default]
    Receipt,
    Unknown,
}

impl ReceiptDocumentType {
    pub const ALL: &'static [ReceiptDocumentType] = &[ReceiptDocumentType::Receipt, ReceiptDocumentType::Unknown];

    pub const fn as_str(self) -> &'static str {
        match self {
            ReceiptDocumentType::Receipt => "receipt",
            ReceiptDocumentType::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "receipt" => Some(ReceiptDocumentType::Receipt),
            "unknown" => Some(ReceiptDocumentType::Unknown),
            _ => None,
        }
    }
}

impl fmt::Display for ReceiptDocumentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReceiptDocumentType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "document_type",
            value: s.to_owned(),
        })
    }
}

/// Destination for a bill-review hand-off (Payvy boundary, SEAM(#130)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffDestination {
    #[default]
    Payvy,
}

impl HandoffDestination {
    pub const fn as_str(self) -> &'static str {
        match self {
            HandoffDestination::Payvy => "payvy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "payvy" => Some(HandoffDestination::Payvy),
            _ => None,
        }
    }
}

impl fmt::Display for HandoffDestination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Delivery state of a recorded bill-review hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    #[default]
    Pending,
    Sent,
    Failed,
}

impl HandoffStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            HandoffStatus::Pending => "pending",
            HandoffStatus::Sent => "sent",
            HandoffStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(HandoffStatus::Pending),
            "sent" => Some(HandoffStatus::Sent),
            "failed" => Some(HandoffStatus::Failed),
            _ => None,
        }
    }
}

impl fmt::Display for HandoffStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Inputs to the receipt status rule [`compute_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusInput<'a> {
    pub imported_transaction_id: Option<Uuid>,
    pub document_type: ReceiptDocumentType,
    pub extraction_success: Option<bool>,
    pub extracted_total_cents: Option<i64>,
    pub extracted_merchant_name: Option<&'a str>,
    pub extracted_transaction_date: Option<NaiveDate>,
}

/// Computes a receipt document's status using the exact Rails precedence rule:
///
/// 1. `attached` if linked to an imported transaction;
/// 2. `needs_review` if `document_type == unknown`;
/// 3. `error` if `extraction_success == Some(false)`;
/// 4. `ready` if `extracted_total_cents` is present AND (`extracted_merchant_name`
///    is non-blank OR `extracted_transaction_date` is present);
/// 5. otherwise `needs_review`.
pub fn compute_status(input: StatusInput<'_>) -> ReceiptStatus {
    if input.imported_transaction_id.is_some() {
        return ReceiptStatus::Attached;
    }

    if input.document_type == ReceiptDocumentType::Unknown {
        return ReceiptStatus::NeedsReview;
    }

    if input.extraction_success == Some(false) {
        return ReceiptStatus::Error;
    }

    let has_merchant = input.extracted_merchant_name.is_some_and(|s| !s.trim().is_empty());
    if input.extracted_total_cents.is_some() && (has_merchant || input.extracted_transaction_date.is_some()) {
        ReceiptStatus::Ready
    } else {
        ReceiptStatus::NeedsReview
    }
}

/// Errors produced by receipt document validation rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReceiptError {
    #[error("File is required")]
    EmptyFile,
    #[error("File must be under 20 MB")]
    FileTooLarge,
    #[error("File type not allowed")]
    UnsupportedFileType,
    #[error("filename must be 1-255 characters and cannot contain path separators or control characters")]
    InvalidFilename,
    #[error("extracted_merchant_name must be at most {MAX_MERCHANT_NAME_CHARS} characters")]
    MerchantNameTooLong,
    #[error("extracted_currency must be a 3-letter ISO currency code (e.g. USD)")]
    InvalidCurrency,
    #[error("extracted_card_last4 must be exactly 4 digits")]
    InvalidCardLast4,
    #[error("Attached receipts cannot be moved into bill review")]
    AlreadyAttached,
    #[error("Only PDF documents can be routed to bill review right now")]
    PdfRequiredForBillReview,
}

impl ReceiptError {
    /// Stable error code for refused rules.
    pub const fn code(&self) -> &'static str {
        match self {
            ReceiptError::EmptyFile => "empty_file",
            ReceiptError::FileTooLarge => "file_too_large",
            ReceiptError::UnsupportedFileType => "unsupported_file_type",
            ReceiptError::InvalidFilename => "invalid_filename",
            ReceiptError::MerchantNameTooLong => "merchant_name_too_long",
            ReceiptError::InvalidCurrency => "invalid_currency",
            ReceiptError::InvalidCardLast4 => "invalid_card_last4",
            ReceiptError::AlreadyAttached => "already_attached",
            ReceiptError::PdfRequiredForBillReview => "pdf_required",
        }
    }
}

/// Validates uploaded receipt bytes (non-empty, `<= 20 MB`, magic-byte sniffed
/// to one of PDF, PNG, JPEG, GIF, or WebP). When `declared_content_type` is
/// supplied, it must be an allowed MIME type and match the sniffed bytes.
pub fn validate_upload(declared_content_type: Option<&str>, bytes: &[u8]) -> Result<AllowedContentType, ReceiptError> {
    let declared = match declared_content_type {
        Some(raw) => {
            let parsed = AllowedContentType::parse(raw.trim()).ok_or(ReceiptError::UnsupportedFileType)?;
            Some(parsed)
        }
        None => None,
    };

    if bytes.is_empty() {
        return Err(ReceiptError::EmptyFile);
    }
    if bytes.len() > MAX_RECEIPT_BYTES {
        return Err(ReceiptError::FileTooLarge);
    }

    let sniffed = attachment::sniff_content_type(bytes).ok_or(ReceiptError::UnsupportedFileType)?;
    if let Some(expected) = declared
        && expected != sniffed
    {
        return Err(ReceiptError::UnsupportedFileType);
    }
    Ok(sniffed)
}

/// Validates a user-supplied filename using the shared attachment rules.
pub fn validate_filename(raw: &str) -> Result<String, ReceiptError> {
    attachment::validate_filename(raw).map_err(|_| ReceiptError::InvalidFilename)
}

/// Trims an optional merchant name, collapsing blank strings to `None`.
pub fn validate_merchant_name(raw: Option<&str>) -> Result<Option<String>, ReceiptError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.chars().count() > MAX_MERCHANT_NAME_CHARS => Err(ReceiptError::MerchantNameTooLong),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

/// Validates and uppercases a 3-letter ASCII ISO currency code.
pub fn validate_currency(raw: &str) -> Result<String, ReceiptError> {
    let normalized = raw.trim().to_ascii_uppercase();
    if normalized.len() == 3 && normalized.bytes().all(|b| b.is_ascii_uppercase()) {
        Ok(normalized)
    } else {
        Err(ReceiptError::InvalidCurrency)
    }
}

/// Validates an optional 4-digit card last-4 string, collapsing blank strings to `None`.
pub fn validate_card_last4(raw: Option<&str>) -> Result<Option<String>, ReceiptError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) => Ok(Some(s.to_owned())),
        Some(_) => Err(ReceiptError::InvalidCardLast4),
    }
}

/// Checks whether a receipt may be routed to bill review (Payvy hand-off).
pub fn check_can_route_to_bill_review(
    imported_transaction_id: Option<Uuid>,
    status: ReceiptStatus,
    content_type: AllowedContentType,
) -> Result<(), ReceiptError> {
    if imported_transaction_id.is_some() || status == ReceiptStatus::Attached {
        return Err(ReceiptError::AlreadyAttached);
    }
    if content_type != AllowedContentType::Pdf {
        return Err(ReceiptError::PdfRequiredForBillReview);
    }
    Ok(())
}

/// Builds the content-hash object storage key for a receipt document under
/// `companies/<company_id>/receipts/<sha256>.<ext>`.
pub fn blob_key(company_id: Uuid, sha256: &str, content_type: AllowedContentType) -> String {
    format!("companies/{company_id}/receipts/{sha256}.{}", content_type.extension())
}

/// Extracts possible-duplicate summary fields (`receipt_document_id`, `message`)
/// from the `extraction_result` JSONB payload when present (populated by #106 or
/// imported from Rails).
pub fn possible_duplicate_summary(extraction_result: &Value) -> (Option<Value>, Option<String>) {
    let Some(dup) = extraction_result.get("possible_duplicate").and_then(Value::as_object) else {
        return (None, None);
    };
    let doc_id = dup.get("receipt_document_id").filter(|v| !v.is_null()).cloned();
    let reason = dup.get("message").and_then(Value::as_str).map(ToOwned::to_owned);
    (doc_id, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn enums_round_trip_serde_and_rails_values() {
        for (rails_num, wire, src) in [(0, "upload", ReceiptSource::Upload), (1, "email", ReceiptSource::Email)] {
            assert_eq!(ReceiptSource::from_rails_enum(rails_num), Some(src));
            assert_eq!(src.as_str(), wire);
            assert_eq!(ReceiptSource::parse(wire), Some(src));
            assert_eq!(wire.parse::<ReceiptSource>().unwrap(), src);
            let encoded = serde_json::to_string(&src).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<ReceiptSource>(&encoded).unwrap(), src);
        }
        assert_eq!(ReceiptSource::from_rails_enum(2), None);

        for (rails_num, wire, st) in [
            (0, "received", ReceiptStatus::Received),
            (1, "extracting", ReceiptStatus::Extracting),
            (2, "needs_review", ReceiptStatus::NeedsReview),
            (3, "ready", ReceiptStatus::Ready),
            (4, "attached", ReceiptStatus::Attached),
            (5, "error", ReceiptStatus::Error),
        ] {
            assert_eq!(ReceiptStatus::from_rails_enum(rails_num), Some(st));
            assert_eq!(st.as_str(), wire);
            assert_eq!(ReceiptStatus::parse(wire), Some(st));
            assert_eq!(wire.parse::<ReceiptStatus>().unwrap(), st);
            let encoded = serde_json::to_string(&st).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<ReceiptStatus>(&encoded).unwrap(), st);
        }
        assert_eq!(ReceiptStatus::from_rails_enum(-1), None);
        assert_eq!(ReceiptStatus::from_rails_enum(6), None);

        for (wire, dt) in [
            ("receipt", ReceiptDocumentType::Receipt),
            ("unknown", ReceiptDocumentType::Unknown),
        ] {
            assert_eq!(dt.as_str(), wire);
            assert_eq!(ReceiptDocumentType::parse(wire), Some(dt));
            assert_eq!(wire.parse::<ReceiptDocumentType>().unwrap(), dt);
            let encoded = serde_json::to_string(&dt).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<ReceiptDocumentType>(&encoded).unwrap(), dt);
        }
        assert_eq!(ReceiptDocumentType::parse("bill"), None);
    }

    #[test]
    fn compute_status_matches_rails_precedence() {
        let txn_id = Uuid::now_v7();
        let date = NaiveDate::from_ymd_opt(2026, 3, 13).unwrap();

        // 1. Linked to imported transaction -> attached (beats unknown and extraction error).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: Some(txn_id),
                document_type: ReceiptDocumentType::Unknown,
                extraction_success: Some(false),
                extracted_total_cents: None,
                extracted_merchant_name: None,
                extracted_transaction_date: None,
            }),
            ReceiptStatus::Attached
        );

        // 2. Unknown document type -> needs_review (beats extraction error and complete fields).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Unknown,
                extraction_success: Some(false),
                extracted_total_cents: Some(1875),
                extracted_merchant_name: Some("Blue Bottle"),
                extracted_transaction_date: Some(date),
            }),
            ReceiptStatus::NeedsReview
        );

        // 3. Extraction failed -> error (even if fields exist).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Receipt,
                extraction_success: Some(false),
                extracted_total_cents: Some(1875),
                extracted_merchant_name: Some("Blue Bottle"),
                extracted_transaction_date: Some(date),
            }),
            ReceiptStatus::Error
        );

        // 4a. Ready when total + merchant (even without date, and extraction_success is None or Some(true)).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Receipt,
                extraction_success: None,
                extracted_total_cents: Some(1875),
                extracted_merchant_name: Some("Blue Bottle"),
                extracted_transaction_date: None,
            }),
            ReceiptStatus::Ready
        );

        // 4b. Ready when total + date (even without merchant).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Receipt,
                extraction_success: Some(true),
                extracted_total_cents: Some(1875),
                extracted_merchant_name: None,
                extracted_transaction_date: Some(date),
            }),
            ReceiptStatus::Ready
        );

        // 5a. Needs review when total is missing (even with merchant + date).
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Receipt,
                extraction_success: Some(true),
                extracted_total_cents: None,
                extracted_merchant_name: Some("Blue Bottle"),
                extracted_transaction_date: Some(date),
            }),
            ReceiptStatus::NeedsReview
        );

        // 5b. Needs review when total is present but merchant is whitespace-only and date is absent.
        assert_eq!(
            compute_status(StatusInput {
                imported_transaction_id: None,
                document_type: ReceiptDocumentType::Receipt,
                extraction_success: Some(true),
                extracted_total_cents: Some(1875),
                extracted_merchant_name: Some("   "),
                extracted_transaction_date: None,
            }),
            ReceiptStatus::NeedsReview
        );
    }

    #[test]
    fn validates_uploads_and_rejects_spoofing_and_oversized() {
        let pdf = b"%PDF-1.7\nreceipt";
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00];
        let gif = b"GIF89a\x01\x00";
        let webp = b"RIFF\x12\x34\x56\x78WEBPVP8 ";

        assert_eq!(validate_upload(None, pdf), Ok(AllowedContentType::Pdf));
        assert_eq!(
            validate_upload(Some("application/pdf"), pdf),
            Ok(AllowedContentType::Pdf)
        );
        assert_eq!(validate_upload(None, &png), Ok(AllowedContentType::Png));
        assert_eq!(validate_upload(Some("image/png"), &png), Ok(AllowedContentType::Png));
        assert_eq!(validate_upload(None, &jpeg), Ok(AllowedContentType::Jpeg));
        assert_eq!(validate_upload(None, gif), Ok(AllowedContentType::Gif));
        assert_eq!(validate_upload(None, webp), Ok(AllowedContentType::Webp));

        // Disallowed declared type.
        let err = validate_upload(Some("text/plain"), b"hello").unwrap_err();
        assert_eq!(err, ReceiptError::UnsupportedFileType);
        assert_eq!(err.code(), "unsupported_file_type");
        assert_eq!(err.to_string(), "File type not allowed");

        // Spoofed declared type vs actual bytes.
        assert_eq!(
            validate_upload(Some("application/pdf"), &png),
            Err(ReceiptError::UnsupportedFileType)
        );
        assert_eq!(
            validate_upload(Some("image/png"), b"<html>not png</html>"),
            Err(ReceiptError::UnsupportedFileType)
        );

        // Empty file.
        let empty = validate_upload(None, b"").unwrap_err();
        assert_eq!(empty, ReceiptError::EmptyFile);
        assert_eq!(empty.to_string(), "File is required");

        // Exactly 20 MB passes; 20 MB + 1 fails.
        let mut at_limit = vec![0u8; MAX_RECEIPT_BYTES];
        at_limit[..5].copy_from_slice(b"%PDF-");
        assert_eq!(validate_upload(None, &at_limit), Ok(AllowedContentType::Pdf));

        let mut over_limit = vec![0u8; MAX_RECEIPT_BYTES + 1];
        over_limit[..5].copy_from_slice(b"%PDF-");
        let too_large = validate_upload(None, &over_limit).unwrap_err();
        assert_eq!(too_large, ReceiptError::FileTooLarge);
        assert_eq!(too_large.to_string(), "File must be under 20 MB");
    }

    #[test]
    fn validates_extracted_fields_and_route_rules() {
        assert_eq!(validate_merchant_name(None), Ok(None));
        assert_eq!(validate_merchant_name(Some("   ")), Ok(None));
        assert_eq!(
            validate_merchant_name(Some("  Home Depot  ")),
            Ok(Some("Home Depot".into()))
        );
        assert_eq!(
            validate_merchant_name(Some(&"a".repeat(256))),
            Err(ReceiptError::MerchantNameTooLong)
        );

        assert_eq!(validate_currency("usd"), Ok("USD".into()));
        assert_eq!(validate_currency(" cad "), Ok("CAD".into()));
        assert_eq!(validate_currency("US"), Err(ReceiptError::InvalidCurrency));
        assert_eq!(validate_currency("US1"), Err(ReceiptError::InvalidCurrency));

        assert_eq!(validate_card_last4(None), Ok(None));
        assert_eq!(validate_card_last4(Some("  ")), Ok(None));
        assert_eq!(validate_card_last4(Some(" 4242 ")), Ok(Some("4242".into())));
        assert_eq!(validate_card_last4(Some("424")), Err(ReceiptError::InvalidCardLast4));
        assert_eq!(validate_card_last4(Some("42ab")), Err(ReceiptError::InvalidCardLast4));

        assert_eq!(
            check_can_route_to_bill_review(None, ReceiptStatus::NeedsReview, AllowedContentType::Pdf),
            Ok(())
        );
        assert_eq!(
            check_can_route_to_bill_review(Some(Uuid::now_v7()), ReceiptStatus::Attached, AllowedContentType::Pdf),
            Err(ReceiptError::AlreadyAttached)
        );
        assert_eq!(
            check_can_route_to_bill_review(None, ReceiptStatus::NeedsReview, AllowedContentType::Png),
            Err(ReceiptError::PdfRequiredForBillReview)
        );
    }

    #[test]
    fn extracts_possible_duplicate_summary_from_extraction_result() {
        let id = Uuid::now_v7().to_string();
        let payload = json!({
            "possible_duplicate": {
                "receipt_document_id": id,
                "confidence": 0.9,
                "reasons": ["exact amount", "same date", "merchant match"],
                "message": "Possible duplicate of receipt"
            }
        });
        let (dup_id, reason) = possible_duplicate_summary(&payload);
        assert_eq!(dup_id, Some(json!(id)));
        assert_eq!(reason.as_deref(), Some("Possible duplicate of receipt"));

        assert_eq!(possible_duplicate_summary(&json!({})), (None, None));
    }

    proptest! {
        #[test]
        fn compute_status_never_returns_received_or_extracting(
            has_txn in any::<bool>(),
            is_unknown in any::<bool>(),
            extraction_success in prop::option::of(any::<bool>()),
            total in prop::option::of(any::<i64>()),
            merchant in prop::option::of("[a-zA-Z0-9 ]{0,20}"),
            has_date in any::<bool>(),
        ) {
            let status = compute_status(StatusInput {
                imported_transaction_id: has_txn.then(Uuid::now_v7),
                document_type: if is_unknown {
                    ReceiptDocumentType::Unknown
                } else {
                    ReceiptDocumentType::Receipt
                },
                extraction_success,
                extracted_total_cents: total,
                extracted_merchant_name: merchant.as_deref(),
                extracted_transaction_date: has_date.then(|| NaiveDate::from_ymd_opt(2026, 3, 13).unwrap()),
            });
            prop_assert!(!matches!(status, ReceiptStatus::Received | ReceiptStatus::Extracting));
            if has_txn {
                prop_assert_eq!(status, ReceiptStatus::Attached);
            } else if is_unknown {
                prop_assert_eq!(status, ReceiptStatus::NeedsReview);
            } else if extraction_success == Some(false) {
                prop_assert_eq!(status, ReceiptStatus::Error);
            } else if total.is_some() && (merchant.as_deref().is_some_and(|m| !m.trim().is_empty()) || has_date) {
                prop_assert_eq!(status, ReceiptStatus::Ready);
            } else {
                prop_assert_eq!(status, ReceiptStatus::NeedsReview);
            }
        }

        #[test]
        fn blob_keys_are_well_formed_content_hash_paths(
            company_bits in any::<u128>(),
            ct_idx in 0usize..5,
        ) {
            let company_id = Uuid::from_u128(company_bits);
            let ct = AllowedContentType::ALL[ct_idx];
            let sha = "0123456789abcdef".repeat(4);
            let key = blob_key(company_id, &sha, ct);
            prop_assert!(!key.starts_with('/'));
            prop_assert!(!key.ends_with('/'));
            prop_assert!(!key.contains(".."));
            let expected_prefix = format!("companies/{company_id}/receipts/{sha}.");
            let expected_suffix = format!(".{}", ct.extension());
            prop_assert!(key.starts_with(&expected_prefix));
            prop_assert!(key.ends_with(&expected_suffix));
        }
    }
}
