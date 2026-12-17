//! Pure domain rules for year-end tax documents (1099, 1098, W-2, W-9, and other).
//!
//! No I/O, no clock, no database. Handles:
//! - Tax document kinds (`other`, `form_1099`, `form_1098`, `w9`, `w2`)
//! - Allowed MIME types (PDF, CSV, JPEG, PNG) and content verification
//! - Tax year bounds (`2001..=2099`) and size limits (non-empty, max 20 MB)
//! - Company/year/SHA-256 object storage keys

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::account::ParseEnumError;
use crate::attachment::{self, AllowedContentType};

/// Maximum permitted tax document size: 20 MiB (20,971,520 bytes).
pub const MAX_TAX_DOCUMENT_BYTES: usize = 20 * 1024 * 1024;

/// Maximum length of a base64-encoded payload that can decode to `<= MAX_TAX_DOCUMENT_BYTES`.
pub const MAX_TAX_DOCUMENT_BASE64_LEN: usize = MAX_TAX_DOCUMENT_BYTES.div_ceil(3) * 4;

/// Default presigned download URL lifetime in seconds (1 hour).
pub const DOWNLOAD_URL_TTL_SECS: u64 = 3600;

/// Minimum permitted tax year (matching Rails `greater_than: 2000`).
pub const MIN_TAX_YEAR: i32 = 2001;

/// Maximum permitted tax year (matching Rails `less_than: 2100`).
pub const MAX_TAX_YEAR: i32 = 2099;

/// Maximum permitted length for `counterparty` (in characters).
pub const MAX_COUNTERPARTY_CHARS: usize = 255;

/// Maximum permitted length for `description` (in characters).
pub const MAX_DESCRIPTION_CHARS: usize = 2000;

/// Category of year-end tax document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TaxDocumentKind {
    #[default]
    #[serde(rename = "other")]
    Other,
    #[serde(rename = "form_1099")]
    Form1099,
    #[serde(rename = "form_1098")]
    Form1098,
    #[serde(rename = "w9")]
    W9,
    #[serde(rename = "w2")]
    W2,
}

impl TaxDocumentKind {
    pub const ALL: &'static [TaxDocumentKind] = &[
        TaxDocumentKind::Other,
        TaxDocumentKind::Form1099,
        TaxDocumentKind::Form1098,
        TaxDocumentKind::W9,
        TaxDocumentKind::W2,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            TaxDocumentKind::Other => "other",
            TaxDocumentKind::Form1099 => "form_1099",
            TaxDocumentKind::Form1098 => "form_1098",
            TaxDocumentKind::W9 => "w9",
            TaxDocumentKind::W2 => "w2",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "other" => Some(TaxDocumentKind::Other),
            "form_1099" => Some(TaxDocumentKind::Form1099),
            "form_1098" => Some(TaxDocumentKind::Form1098),
            "w9" => Some(TaxDocumentKind::W9),
            "w2" => Some(TaxDocumentKind::W2),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`other: 0, form_1099: 1, form_1098: 2, w9: 3, w2: 4`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(TaxDocumentKind::Other),
            1 => Some(TaxDocumentKind::Form1099),
            2 => Some(TaxDocumentKind::Form1098),
            3 => Some(TaxDocumentKind::W9),
            4 => Some(TaxDocumentKind::W2),
            _ => None,
        }
    }
}

impl fmt::Display for TaxDocumentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaxDocumentKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "tax_document_kind",
            value: s.to_owned(),
        })
    }
}

/// Content types permitted for tax documents (PDF, CSV, JPEG, PNG).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaxDocumentContentType {
    #[serde(rename = "application/pdf")]
    Pdf,
    #[serde(rename = "text/csv")]
    Csv,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/png")]
    Png,
}

impl TaxDocumentContentType {
    pub const ALL: &'static [TaxDocumentContentType] = &[
        TaxDocumentContentType::Pdf,
        TaxDocumentContentType::Csv,
        TaxDocumentContentType::Jpeg,
        TaxDocumentContentType::Png,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            TaxDocumentContentType::Pdf => "application/pdf",
            TaxDocumentContentType::Csv => "text/csv",
            TaxDocumentContentType::Jpeg => "image/jpeg",
            TaxDocumentContentType::Png => "image/png",
        }
    }

    /// Canonical file extension (without leading dot) used for the blob key.
    pub const fn extension(self) -> &'static str {
        match self {
            TaxDocumentContentType::Pdf => "pdf",
            TaxDocumentContentType::Csv => "csv",
            TaxDocumentContentType::Jpeg => "jpg",
            TaxDocumentContentType::Png => "png",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "application/pdf" => Some(TaxDocumentContentType::Pdf),
            "text/csv" => Some(TaxDocumentContentType::Csv),
            "image/jpeg" => Some(TaxDocumentContentType::Jpeg),
            "image/png" => Some(TaxDocumentContentType::Png),
            _ => None,
        }
    }
}

impl fmt::Display for TaxDocumentContentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaxDocumentContentType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "tax_document_content_type",
            value: s.to_owned(),
        })
    }
}

/// Errors produced by tax document validation rules.
///
/// Upload refusal messages preserve the Rails `FileUploadable` wording
/// (`"File is required"`, `"File type not allowed"`, `"File must be under 20 MB"`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaxDocumentError {
    #[error("File is required")]
    EmptyFile,
    #[error("File must be under 20 MB")]
    FileTooLarge,
    #[error("File type not allowed")]
    UnsupportedFileType,
    #[error("year must be between 2001 and 2099")]
    InvalidYear { year: i32 },
    #[error("filename must be 1-255 characters and cannot contain path separators or control characters")]
    InvalidFilename,
    #[error("counterparty must be at most {MAX_COUNTERPARTY_CHARS} characters")]
    CounterpartyTooLong,
    #[error("description must be at most {MAX_DESCRIPTION_CHARS} characters")]
    DescriptionTooLong,
}

impl TaxDocumentError {
    /// Stable error code for refused rules.
    pub const fn code(&self) -> &'static str {
        match self {
            TaxDocumentError::EmptyFile => "empty_file",
            TaxDocumentError::FileTooLarge => "file_too_large",
            TaxDocumentError::UnsupportedFileType => "unsupported_file_type",
            TaxDocumentError::InvalidYear { .. } => "invalid_year",
            TaxDocumentError::InvalidFilename => "invalid_filename",
            TaxDocumentError::CounterpartyTooLong => "counterparty_too_long",
            TaxDocumentError::DescriptionTooLong => "description_too_long",
        }
    }
}

/// Validates that a tax year falls within `2001..=2099`.
pub fn validate_year(year: i32) -> Result<i32, TaxDocumentError> {
    if (MIN_TAX_YEAR..=MAX_TAX_YEAR).contains(&year) {
        Ok(year)
    } else {
        Err(TaxDocumentError::InvalidYear { year })
    }
}

/// Validates a user-supplied filename using the shared attachment filename rules.
pub fn validate_filename(raw: &str) -> Result<String, TaxDocumentError> {
    attachment::validate_filename(raw).map_err(|_| TaxDocumentError::InvalidFilename)
}

/// Trims an optional counterparty string, collapsing blank strings to `None`.
pub fn validate_optional_counterparty(raw: Option<&str>) -> Result<Option<String>, TaxDocumentError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.chars().count() > MAX_COUNTERPARTY_CHARS => Err(TaxDocumentError::CounterpartyTooLong),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

/// Trims an optional description string, collapsing blank strings to `None`.
pub fn validate_optional_description(raw: Option<&str>) -> Result<Option<String>, TaxDocumentError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.chars().count() > MAX_DESCRIPTION_CHARS => Err(TaxDocumentError::DescriptionTooLong),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

/// Validates declared content type, file size (`1..=20 MB`), and that the file
/// bytes match the declared type (magic bytes for PDF/JPEG/PNG; valid NUL-free
/// UTF-8 non-binary text for CSV).
pub fn validate_upload(content_type_raw: &str, bytes: &[u8]) -> Result<TaxDocumentContentType, TaxDocumentError> {
    let content_type =
        TaxDocumentContentType::parse(content_type_raw.trim()).ok_or(TaxDocumentError::UnsupportedFileType)?;

    if bytes.is_empty() {
        return Err(TaxDocumentError::EmptyFile);
    }
    if bytes.len() > MAX_TAX_DOCUMENT_BYTES {
        return Err(TaxDocumentError::FileTooLarge);
    }

    let bytes_ok = match content_type {
        TaxDocumentContentType::Pdf => attachment::sniff_content_type(bytes) == Some(AllowedContentType::Pdf),
        TaxDocumentContentType::Jpeg => attachment::sniff_content_type(bytes) == Some(AllowedContentType::Jpeg),
        TaxDocumentContentType::Png => attachment::sniff_content_type(bytes) == Some(AllowedContentType::Png),
        TaxDocumentContentType::Csv => {
            std::str::from_utf8(bytes).is_ok() && !bytes.contains(&0) && attachment::sniff_content_type(bytes).is_none()
        }
    };

    if !bytes_ok {
        return Err(TaxDocumentError::UnsupportedFileType);
    }

    Ok(content_type)
}

/// Builds the object storage key for a tax document under `company/year/sha256.ext`.
pub fn blob_key(company_id: Uuid, year: i32, sha256: &str, content_type: TaxDocumentContentType) -> String {
    format!(
        "companies/{company_id}/tax_documents/{year}/{sha256}.{}",
        content_type.extension()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn kind_round_trips_serde_and_rails_enum() {
        let cases = [
            (0, "other", TaxDocumentKind::Other),
            (1, "form_1099", TaxDocumentKind::Form1099),
            (2, "form_1098", TaxDocumentKind::Form1098),
            (3, "w9", TaxDocumentKind::W9),
            (4, "w2", TaxDocumentKind::W2),
        ];
        for (rails_num, wire, kind) in cases {
            assert_eq!(TaxDocumentKind::from_rails_enum(rails_num), Some(kind));
            assert_eq!(kind.as_str(), wire);
            assert_eq!(TaxDocumentKind::parse(wire), Some(kind));
            assert_eq!(wire.parse::<TaxDocumentKind>().unwrap(), kind);
            let serialized = serde_json::to_string(&kind).unwrap();
            assert_eq!(serialized, format!("\"{wire}\""));
            let deserialized: TaxDocumentKind = serde_json::from_str(&serialized).unwrap();
            assert_eq!(deserialized, kind);
        }
        assert_eq!(TaxDocumentKind::default(), TaxDocumentKind::Other);
        assert_eq!(TaxDocumentKind::from_rails_enum(-1), None);
        assert_eq!(TaxDocumentKind::from_rails_enum(5), None);
        assert_eq!(TaxDocumentKind::parse("form1099"), None);
    }

    #[test]
    fn content_type_extensions_and_parsing() {
        let cases = [
            ("application/pdf", "pdf", TaxDocumentContentType::Pdf),
            ("text/csv", "csv", TaxDocumentContentType::Csv),
            ("image/jpeg", "jpg", TaxDocumentContentType::Jpeg),
            ("image/png", "png", TaxDocumentContentType::Png),
        ];
        for (mime, ext, ct) in cases {
            assert_eq!(TaxDocumentContentType::parse(mime), Some(ct));
            assert_eq!(ct.as_str(), mime);
            assert_eq!(ct.extension(), ext);
            let json = serde_json::to_string(&ct).unwrap();
            assert_eq!(json, format!("\"{mime}\""));
            assert_eq!(serde_json::from_str::<TaxDocumentContentType>(&json).unwrap(), ct);
        }
        assert_eq!(TaxDocumentContentType::parse("text/plain"), None);
        assert_eq!(TaxDocumentContentType::parse("image/gif"), None);
        assert_eq!(TaxDocumentContentType::parse("image/webp"), None);
    }

    #[test]
    fn validates_year_bounds() {
        assert_eq!(validate_year(2000), Err(TaxDocumentError::InvalidYear { year: 2000 }));
        assert_eq!(validate_year(2001), Ok(2001));
        assert_eq!(validate_year(2025), Ok(2025));
        assert_eq!(validate_year(2099), Ok(2099));
        assert_eq!(validate_year(2100), Err(TaxDocumentError::InvalidYear { year: 2100 }));
    }

    #[test]
    fn validates_uploads_with_rails_messages() {
        assert_eq!(
            validate_upload("application/pdf", b"%PDF-1.7\nbody"),
            Ok(TaxDocumentContentType::Pdf)
        );
        assert_eq!(
            validate_upload("text/csv", b"payer,amount\nAcme,100.00\n"),
            Ok(TaxDocumentContentType::Csv)
        );
        assert_eq!(
            validate_upload("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0, 0x00]),
            Ok(TaxDocumentContentType::Jpeg)
        );
        assert_eq!(
            validate_upload("image/png", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Ok(TaxDocumentContentType::Png)
        );

        let unsupported = validate_upload("text/plain", b"notes").unwrap_err();
        assert_eq!(unsupported, TaxDocumentError::UnsupportedFileType);
        assert_eq!(unsupported.code(), "unsupported_file_type");
        assert_eq!(unsupported.to_string(), "File type not allowed");

        let spoofed_pdf = validate_upload("application/pdf", b"<html>nope</html>").unwrap_err();
        assert_eq!(spoofed_pdf, TaxDocumentError::UnsupportedFileType);
        assert_eq!(spoofed_pdf.to_string(), "File type not allowed");

        let binary_csv = validate_upload("text/csv", b"\x89PNG\r\n\x1a\n").unwrap_err();
        assert_eq!(binary_csv, TaxDocumentError::UnsupportedFileType);

        let nul_csv = validate_upload("text/csv", b"a,b\x00c").unwrap_err();
        assert_eq!(nul_csv, TaxDocumentError::UnsupportedFileType);

        let empty = validate_upload("application/pdf", b"").unwrap_err();
        assert_eq!(empty, TaxDocumentError::EmptyFile);
        assert_eq!(empty.code(), "empty_file");
        assert_eq!(empty.to_string(), "File is required");

        let mut at_limit = vec![b'a'; MAX_TAX_DOCUMENT_BYTES];
        at_limit[..5].copy_from_slice(b"%PDF-");
        assert_eq!(
            validate_upload("application/pdf", &at_limit),
            Ok(TaxDocumentContentType::Pdf)
        );

        let mut over_limit = vec![b'a'; MAX_TAX_DOCUMENT_BYTES + 1];
        over_limit[..5].copy_from_slice(b"%PDF-");
        let too_large = validate_upload("application/pdf", &over_limit).unwrap_err();
        assert_eq!(too_large, TaxDocumentError::FileTooLarge);
        assert_eq!(too_large.code(), "file_too_large");
        assert_eq!(too_large.to_string(), "File must be under 20 MB");
    }

    #[test]
    fn blob_key_follows_company_year_sha256_layout() {
        let company_id = Uuid::nil();
        let sha = "a".repeat(64);
        assert_eq!(
            blob_key(company_id, 2025, &sha, TaxDocumentContentType::Pdf),
            format!("companies/{company_id}/tax_documents/2025/{sha}.pdf")
        );
        assert_eq!(
            blob_key(company_id, 2025, &sha, TaxDocumentContentType::Csv),
            format!("companies/{company_id}/tax_documents/2025/{sha}.csv")
        );
        assert_eq!(
            blob_key(company_id, 2025, &sha, TaxDocumentContentType::Jpeg),
            format!("companies/{company_id}/tax_documents/2025/{sha}.jpg")
        );
        assert_eq!(
            blob_key(company_id, 2025, &sha, TaxDocumentContentType::Png),
            format!("companies/{company_id}/tax_documents/2025/{sha}.png")
        );
    }

    proptest! {
        #[test]
        fn year_validation_matches_inclusive_bounds(year in any::<i32>()) {
            let expected = (MIN_TAX_YEAR..=MAX_TAX_YEAR).contains(&year);
            prop_assert_eq!(validate_year(year).is_ok(), expected);
        }

        #[test]
        fn blob_keys_never_contain_traversal_or_empty_segments(
            company_bits in any::<u128>(),
            year in MIN_TAX_YEAR..=MAX_TAX_YEAR,
            ct_idx in 0usize..4,
        ) {
            let company_id = Uuid::from_u128(company_bits);
            let ct = TaxDocumentContentType::ALL[ct_idx];
            let sha = "0123456789abcdef".repeat(4);
            let key = blob_key(company_id, year, &sha, ct);
            prop_assert!(!key.starts_with('/'));
            prop_assert!(!key.ends_with('/'));
            prop_assert!(!key.contains(".."));
            prop_assert!(key.split('/').all(|seg| !seg.is_empty()));
            let expected_suffix = format!(".{}", ct.extension());
            prop_assert!(key.ends_with(&expected_suffix));
        }
    }
}
