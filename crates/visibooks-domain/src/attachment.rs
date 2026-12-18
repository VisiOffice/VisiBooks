//! Pure domain rules for attachments on ledger records.
//!
//! No I/O, no clock, no database. Handles:
//! - Supported attachable record types (`journal_entry` for now)
//! - Allowed MIME types sniffed strictly from file magic bytes (never trusted from clients)
//! - Size limits (non-empty, max 20 MB)
//! - Filename validation and `Content-Disposition` sanitization
//! - Attachment-id-keyed object storage blob keys (avoiding shared content-hash keys)

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::account::ParseEnumError;

/// Maximum permitted attachment size: 20 MiB (20,971,520 bytes).
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// Maximum length of a base64-encoded payload that can decode to `<= MAX_ATTACHMENT_BYTES`.
pub const MAX_ATTACHMENT_BASE64_LEN: usize = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;

/// Default presigned download URL lifetime in seconds (1 hour).
pub const DOWNLOAD_URL_TTL_SECS: u64 = 3600;

/// Maximum permitted filename length (in characters).
pub const MAX_FILENAME_CHARS: usize = 255;

/// Ledger record types that can carry attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordType {
    JournalEntry,
    ImportedTransaction,
}

impl RecordType {
    pub const fn as_str(self) -> &'static str {
        match self {
            RecordType::JournalEntry => "journal_entry",
            RecordType::ImportedTransaction => "imported_transaction",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "journal_entry" => Some(RecordType::JournalEntry),
            "imported_transaction" => Some(RecordType::ImportedTransaction),
            _ => None,
        }
    }
}

impl fmt::Display for RecordType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecordType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "record_type",
            value: s.to_owned(),
        })
    }
}

/// Content types permitted for attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AllowedContentType {
    #[serde(rename = "application/pdf")]
    Pdf,
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
}

impl AllowedContentType {
    pub const ALL: &'static [AllowedContentType] = &[
        AllowedContentType::Pdf,
        AllowedContentType::Png,
        AllowedContentType::Jpeg,
        AllowedContentType::Gif,
        AllowedContentType::Webp,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            AllowedContentType::Pdf => "application/pdf",
            AllowedContentType::Png => "image/png",
            AllowedContentType::Jpeg => "image/jpeg",
            AllowedContentType::Gif => "image/gif",
            AllowedContentType::Webp => "image/webp",
        }
    }

    /// Canonical file extension (without leading dot) derived from the sniffed type.
    pub const fn extension(self) -> &'static str {
        match self {
            AllowedContentType::Pdf => "pdf",
            AllowedContentType::Png => "png",
            AllowedContentType::Jpeg => "jpg",
            AllowedContentType::Gif => "gif",
            AllowedContentType::Webp => "webp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "application/pdf" => Some(AllowedContentType::Pdf),
            "image/png" => Some(AllowedContentType::Png),
            "image/jpeg" => Some(AllowedContentType::Jpeg),
            "image/gif" => Some(AllowedContentType::Gif),
            "image/webp" => Some(AllowedContentType::Webp),
            _ => None,
        }
    }
}

impl fmt::Display for AllowedContentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AllowedContentType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "content_type",
            value: s.to_owned(),
        })
    }
}

/// Errors produced by attachment validation rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttachmentError {
    #[error("attachment cannot be empty")]
    EmptyFile,
    #[error("attachment exceeds maximum size of 20 MB ({size} bytes)")]
    FileTooLarge { size: usize },
    #[error("file type is not allowed; permitted types are PDF, PNG, JPEG, GIF, and WebP")]
    UnsupportedFileType,
    #[error("filename must be 1-255 characters and cannot contain path separators or control characters")]
    InvalidFilename,
}

impl AttachmentError {
    /// Stable error code for refused rules.
    pub const fn code(&self) -> &'static str {
        match self {
            AttachmentError::EmptyFile => "empty_file",
            AttachmentError::FileTooLarge { .. } => "file_too_large",
            AttachmentError::UnsupportedFileType => "unsupported_file_type",
            AttachmentError::InvalidFilename => "invalid_filename",
        }
    }
}

const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF];
const PDF_MAGIC: &[u8] = b"%PDF-";
const GIF87A_MAGIC: &[u8] = b"GIF87a";
const GIF89A_MAGIC: &[u8] = b"GIF89a";

/// Sniffs one of the allowed attachment content types from the file's leading
/// magic bytes. Never trusts client-supplied MIME types or filename extensions.
pub fn sniff_content_type(bytes: &[u8]) -> Option<AllowedContentType> {
    if bytes.starts_with(PDF_MAGIC) {
        return Some(AllowedContentType::Pdf);
    }
    if bytes.starts_with(PNG_MAGIC) {
        return Some(AllowedContentType::Png);
    }
    if bytes.starts_with(JPEG_MAGIC) {
        return Some(AllowedContentType::Jpeg);
    }
    if bytes.starts_with(GIF87A_MAGIC) || bytes.starts_with(GIF89A_MAGIC) {
        return Some(AllowedContentType::Gif);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(AllowedContentType::Webp);
    }
    None
}

/// Validates uploaded attachment bytes (non-empty, `<= 20 MB`, allowed magic bytes)
/// and returns the sniffed [`AllowedContentType`].
pub fn validate_upload_bytes(bytes: &[u8]) -> Result<AllowedContentType, AttachmentError> {
    if bytes.is_empty() {
        return Err(AttachmentError::EmptyFile);
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(AttachmentError::FileTooLarge { size: bytes.len() });
    }
    sniff_content_type(bytes).ok_or(AttachmentError::UnsupportedFileType)
}

/// Validates and trims a user-supplied filename.
///
/// Rejects blank names, names over 255 characters, `.` / `..`, path separators
/// (`/` or `\`), and control characters (including NUL, CR, LF).
pub fn validate_filename(raw: &str) -> Result<String, AttachmentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_FILENAME_CHARS {
        return Err(AttachmentError::InvalidFilename);
    }
    if trimmed == "." || trimmed == ".." {
        return Err(AttachmentError::InvalidFilename);
    }
    if trimmed.chars().any(|c| c == '/' || c == '\\' || c.is_control()) {
        return Err(AttachmentError::InvalidFilename);
    }
    Ok(trimmed.to_owned())
}

/// Sanitizes a filename for safe inclusion inside an HTTP
/// `Content-Disposition: attachment; filename="..."` quoted parameter.
pub fn sanitize_content_disposition_filename(filename: &str) -> String {
    let cleaned: String = filename
        .chars()
        .filter(|&c| c.is_ascii() && !c.is_control() && c != '"' && c != '\\' && c != '/' && c != ';')
        .take(MAX_FILENAME_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "attachment".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds the object storage key for an attachment.
///
/// Keyed by `attachment_id` (not content hash) so attaching the same file twice
/// to a record produces independent objects and deleting one never affects the
/// other.
pub fn blob_key(
    company_id: Uuid,
    record_type: RecordType,
    record_id: Uuid,
    attachment_id: Uuid,
    content_type: AllowedContentType,
) -> String {
    format!(
        "companies/{company_id}/attachments/{}/{record_id}/{attachment_id}.{}",
        record_type.as_str(),
        content_type.extension()
    )
}

/// Validates that a hex SHA-256 digest is exactly 64 lowercase ASCII hex digits.
pub fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn sniffs_all_allowed_types() {
        assert_eq!(sniff_content_type(b"%PDF-1.7\n..."), Some(AllowedContentType::Pdf));
        assert_eq!(
            sniff_content_type(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]),
            Some(AllowedContentType::Png)
        );
        assert_eq!(
            sniff_content_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]),
            Some(AllowedContentType::Jpeg)
        );
        assert_eq!(sniff_content_type(b"GIF87a\x01\x00"), Some(AllowedContentType::Gif));
        assert_eq!(sniff_content_type(b"GIF89a\x01\x00"), Some(AllowedContentType::Gif));
        assert_eq!(
            sniff_content_type(b"RIFF\x12\x34\x56\x78WEBPVP8 "),
            Some(AllowedContentType::Webp)
        );
    }

    #[test]
    fn rejects_disallowed_or_truncated_types() {
        assert_eq!(sniff_content_type(b""), None);
        assert_eq!(sniff_content_type(b"<html><body>hi</body></html>"), None);
        assert_eq!(sniff_content_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"), None);
        assert_eq!(sniff_content_type(b"PK\x03\x04zipfile"), None);
        assert_eq!(sniff_content_type(b"%PDF"), None);
        assert_eq!(sniff_content_type(b"RIFF\x00\x00\x00\x00WAVE"), None);
        assert_eq!(sniff_content_type(b"RIFF\x00\x00\x00\x00WEB"), None);
        assert_eq!(sniff_content_type(&[0x89, b'P', b'N', b'G']), None);
        assert_eq!(sniff_content_type(&[0xFF, 0xD8]), None);
    }

    #[test]
    fn enforces_size_limits() {
        assert_eq!(validate_upload_bytes(b""), Err(AttachmentError::EmptyFile));

        let mut at_limit = vec![0u8; MAX_ATTACHMENT_BYTES];
        at_limit[..5].copy_from_slice(b"%PDF-");
        assert_eq!(validate_upload_bytes(&at_limit), Ok(AllowedContentType::Pdf));

        let mut over_limit = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
        over_limit[..5].copy_from_slice(b"%PDF-");
        assert_eq!(
            validate_upload_bytes(&over_limit),
            Err(AttachmentError::FileTooLarge {
                size: MAX_ATTACHMENT_BYTES + 1
            })
        );
    }

    #[test]
    fn validates_filenames() {
        assert_eq!(validate_filename("  receipt-2026.pdf  ").unwrap(), "receipt-2026.pdf");
        assert!(validate_filename("").is_err());
        assert!(validate_filename("   ").is_err());
        assert!(validate_filename(".").is_err());
        assert!(validate_filename("..").is_err());
        assert!(validate_filename("../secret.pdf").is_err());
        assert!(validate_filename("dir/receipt.pdf").is_err());
        assert!(validate_filename("dir\\receipt.pdf").is_err());
        assert!(validate_filename("bad\nname.pdf").is_err());
        assert!(validate_filename("bad\0name.pdf").is_err());
        assert!(validate_filename(&"a".repeat(255)).is_ok());
        assert!(validate_filename(&"a".repeat(256)).is_err());
    }

    #[test]
    fn blob_keys_are_unique_per_attachment_id() {
        let company_id = Uuid::now_v7();
        let record_id = Uuid::now_v7();
        let att_a = Uuid::now_v7();
        let att_b = Uuid::now_v7();
        let key_a = blob_key(
            company_id,
            RecordType::JournalEntry,
            record_id,
            att_a,
            AllowedContentType::Pdf,
        );
        let key_b = blob_key(
            company_id,
            RecordType::JournalEntry,
            record_id,
            att_b,
            AllowedContentType::Pdf,
        );
        assert_ne!(key_a, key_b);
        assert!(key_a.starts_with(&format!(
            "companies/{company_id}/attachments/journal_entry/{record_id}/"
        )));
        assert!(key_a.ends_with(".pdf"));
    }

    #[test]
    fn content_disposition_sanitization_strips_unsafe_chars() {
        assert_eq!(sanitize_content_disposition_filename("receipt.pdf"), "receipt.pdf");
        assert_eq!(sanitize_content_disposition_filename("a\"b;c\\d\r\ne.pdf"), "abcde.pdf");
        assert_eq!(sanitize_content_disposition_filename("..."), "...");
        assert_eq!(sanitize_content_disposition_filename(".."), "attachment");
        assert_eq!(sanitize_content_disposition_filename("ééé"), "attachment");
    }

    proptest! {
        #[test]
        fn distinct_attachment_ids_always_yield_distinct_blob_keys(
            a_hi in any::<u64>(),
            a_lo in any::<u64>(),
            b_hi in any::<u64>(),
            b_lo in any::<u64>(),
            company_bits in any::<u128>(),
            record_bits in any::<u128>(),
        ) {
            let att_a = Uuid::from_u64_pair(a_hi, a_lo);
            let att_b = Uuid::from_u64_pair(b_hi, b_lo);
            prop_assume!(att_a != att_b);
            let company_id = Uuid::from_u128(company_bits);
            let record_id = Uuid::from_u128(record_bits);
            let ka = blob_key(company_id, RecordType::JournalEntry, record_id, att_a, AllowedContentType::Png);
            let kb = blob_key(company_id, RecordType::JournalEntry, record_id, att_b, AllowedContentType::Png);
            prop_assert_ne!(ka, kb);
        }

        #[test]
        fn content_disposition_never_contains_header_injection_chars(raw in ".*") {
            let safe = sanitize_content_disposition_filename(&raw);
            prop_assert!(!safe.is_empty());
            prop_assert!(!safe.contains('"'));
            prop_assert!(!safe.contains('\\'));
            prop_assert!(!safe.contains('\r'));
            prop_assert!(!safe.contains('\n'));
            prop_assert!(!safe.contains(';'));
            prop_assert!(safe.is_ascii());
        }
    }
}
