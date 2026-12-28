//! Pure rules for inbound email ingest webhook routing, authentication,
//! multipart/form-data parsing, envelope header whitelisting, file validation,
//! and single-decision-per-message Payvy AP routing (#100).
//!
//! No I/O, no clock, no database.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::ap_ownership::ApOwner;
use crate::attachment::{self, AllowedContentType, MAX_ATTACHMENT_BYTES, MAX_FILENAME_CHARS};
use crate::sender_resolution::normalize_sender_address;

/// HTTP header carrying the shared secret from the Cloudflare email worker.
pub const EMAIL_INGEST_SECRET_HEADER: &str = "x-visibooks-email-secret";

/// Word `.docx` MIME type accepted at email ingest (handed to `#103` renderer).
pub const DOCX_CONTENT_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// Maximum permitted uploaded attachment size at email ingest (20 MiB).
pub const MAX_EMAIL_INGEST_FILE_BYTES: usize = MAX_ATTACHMENT_BYTES;

/// Maximum Unicode scalar values preserved per whitelisted envelope header.
pub const MAX_HEADER_VALUE_CHARS: usize = 1000;

/// Maximum `forwarded_for` addresses preserved from envelope headers.
pub const MAX_FORWARDED_FOR_ITEMS: usize = 5;

/// Maximum Unicode scalar values preserved per `forwarded_for` item.
pub const MAX_FORWARDED_FOR_CHARS: usize = 200;

/// Maximum `dropped_attachments` items recorded per document.
pub const MAX_DROPPED_ATTACHMENTS: usize = 20;

/// Maximum Unicode scalar values preserved for each `dropped_attachments` string field.
pub const MAX_DROPPED_FIELD_CHARS: usize = 200;

/// Digest reply body truncation limits matching Rails `EmailIngestController`.
pub const MAX_DIGEST_TEXT_CHARS: usize = 50_000;
pub const MAX_DIGEST_HTML_CHARS: usize = 200_000;
pub const MAX_DIGEST_SUBJECT_CHARS: usize = 300;

/// Default VisiBooks sending domains ignored by step 5 when no explicit
/// `--email-ingest-own-domains` override is configured.
pub const DEFAULT_OWN_SENDING_DOMAINS: &[&str] = &["visibooks.app", "e.visibooks.app", "inbox.visibooks.app"];

/// Whitelisted envelope header keys persisted on ingested documents.
pub const ALLOWED_HEADER_KEYS: &[&str] = &[
    "message_id",
    "in_reply_to",
    "references",
    "auto_submitted",
    "forwarded_for",
    "header_from",
    "arc_authentication_results",
];

/// Compares the caller-supplied `X-VisiBooks-Email-Secret` header value against
/// the configured shared secret in constant time (comparing fixed-width SHA-256
/// digests so length differences do not leak timing).
pub fn verify_shared_secret(provided: Option<&str>, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(raw) = provided else {
        return false;
    };
    let provided_digest = Sha256::digest(raw.as_bytes());
    let expected_digest = Sha256::digest(expected);
    bool::from(provided_digest.as_slice().ct_eq(expected_digest.as_slice()))
}

/// Recognizes the token shape reserved for daily digest reply addresses
/// (`SEAM(#126)`).
///
/// Accepts `dr_<token>` or `digest_<token>` where `<token>` is at least 8
/// URL-safe characters (`[A-Za-z0-9_-]`), while explicitly rejecting settings
/// link tokens (`digest_settings_...`) and standard 48-hex company inbox tokens.
pub fn is_digest_reply_token_shape(token: &str) -> bool {
    if token.starts_with("digest_settings_") {
        return false;
    }
    let rest = if let Some(r) = token.strip_prefix("dr_") {
        r
    } else if let Some(r) = token.strip_prefix("digest_") {
        r
    } else {
        return false;
    };
    rest.len() >= 8
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Persisted routing target for an inbound email message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestRoute {
    Visibooks,
    Payvy,
}

impl IngestRoute {
    pub const fn as_str(self) -> &'static str {
        match self {
            IngestRoute::Visibooks => "visibooks",
            IngestRoute::Payvy => "payvy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "visibooks" => Some(IngestRoute::Visibooks),
            "payvy" => Some(IngestRoute::Payvy),
            _ => None,
        }
    }
}

impl fmt::Display for IngestRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Previously persisted routing decision for `(company_id, message_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRouteDecision {
    pub route: IngestRoute,
    pub forward_to: Option<String>,
}

/// Outcome of step 4 (Payvy routing preflight + persisted decision evaluation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResolution {
    /// Persist a new decision (when `message_id` is present) and return
    /// `{ route: "payvy", forward_to }` (HTTP 200 if `route_only`, HTTP 409 otherwise).
    DecidedPayvy { forward_to: String, newly_decided: bool },
    /// Persist a new decision (when `message_id` is present) and either return
    /// HTTP 200 `{ route: "visibooks" }` (if `route_only`) or proceed with local intake.
    DecidedVisibooks { newly_decided: bool },
    /// Live vendor AP ownership changed AFTER a routing decision was already
    /// persisted for this `(company_id, message_id)`. Always returns HTTP 409
    /// with the **stored** route so an email is never split across VisiBooks
    /// and Payvy.
    OwnershipChangedConflict {
        stored_route: IngestRoute,
        stored_forward_to: Option<String>,
    },
    /// Sender resolved to a Payvy-owned vendor, but the company has no
    /// configured `payvy_inbound_address`. Returns HTTP 503 and NEVER falls
    /// back to local intake or persists a decision.
    MissingPayvyInboundAddress,
}

/// Evaluates step 4 routing deterministically from any existing stored decision
/// for `(company_id, message_id)`, the resolved vendor's live `ap_owner`, and
/// the company's configured `payvy_inbound_address`.
pub fn evaluate_route_decision(
    stored: Option<&StoredRouteDecision>,
    resolved_ap_owner: Option<ApOwner>,
    company_payvy_inbound_address: Option<&str>,
) -> RouteResolution {
    let live_route = match resolved_ap_owner {
        Some(ApOwner::Payvy) => IngestRoute::Payvy,
        Some(ApOwner::Visibooks) | None => IngestRoute::Visibooks,
    };

    if let Some(prev) = stored {
        if prev.route != live_route {
            return RouteResolution::OwnershipChangedConflict {
                stored_route: prev.route,
                stored_forward_to: prev.forward_to.clone(),
            };
        }
        return match prev.route {
            IngestRoute::Payvy => match prev.forward_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(addr) => RouteResolution::DecidedPayvy {
                    forward_to: addr.to_owned(),
                    newly_decided: false,
                },
                None => RouteResolution::MissingPayvyInboundAddress,
            },
            IngestRoute::Visibooks => RouteResolution::DecidedVisibooks { newly_decided: false },
        };
    }

    match live_route {
        IngestRoute::Payvy => match company_payvy_inbound_address.map(str::trim).filter(|s| !s.is_empty()) {
            Some(addr) => RouteResolution::DecidedPayvy {
                forward_to: addr.to_owned(),
                newly_decided: true,
            },
            None => RouteResolution::MissingPayvyInboundAddress,
        },
        IngestRoute::Visibooks => RouteResolution::DecidedVisibooks { newly_decided: true },
    }
}

/// Returns `true` if `email_from` belongs to one of VisiBooks' configured own
/// sending domains (step 5).
pub fn is_own_sending_domain(email_from: Option<&str>, own_domains: &[String]) -> bool {
    let Some(raw) = email_from else {
        return false;
    };
    let Some(addr) = normalize_sender_address(raw) else {
        return false;
    };
    let Some((_, domain)) = addr.split_once('@') else {
        return false;
    };
    own_domains
        .iter()
        .any(|d| !d.trim().is_empty() && d.trim().eq_ignore_ascii_case(domain))
}

/// Truncates a string to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Whitelists and truncates inbound email envelope headers.
///
/// Unknown keys are silently dropped. `forwarded_for` is normalized to an array
/// of at most 5 non-blank strings capped at 200 chars each; all other allowed
/// keys are converted to strings capped at 1000 chars. Blank values are omitted.
pub fn sanitize_email_headers(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for &key in ALLOWED_HEADER_KEYS {
        let Some(val) = obj.get(key) else {
            continue;
        };
        if key == "forwarded_for" {
            let mut items = Vec::new();
            collect_forwarded_for(val, &mut items);
            if !items.is_empty() {
                out.insert(
                    key.to_owned(),
                    Value::Array(items.into_iter().map(Value::String).collect()),
                );
            }
        } else if let Some(s) = value_as_non_blank_string(val) {
            out.insert(
                key.to_owned(),
                Value::String(truncate_chars(&s, MAX_HEADER_VALUE_CHARS)),
            );
        }
    }
    Value::Object(out)
}

fn value_as_non_blank_string(val: &Value) -> Option<String> {
    let s = match val {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => return None,
    };
    if s.trim().is_empty() { None } else { Some(s) }
}

fn collect_forwarded_for(val: &Value, out: &mut Vec<String>) {
    if out.len() >= MAX_FORWARDED_FOR_ITEMS {
        return;
    }
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_forwarded_for(item, out);
                if out.len() >= MAX_FORWARDED_FOR_ITEMS {
                    break;
                }
            }
        }
        other => {
            if let Some(s) = value_as_non_blank_string(other) {
                out.push(truncate_chars(&s, MAX_FORWARDED_FOR_CHARS));
            }
        }
    }
}

/// Parses an optional raw `email_headers` form parameter (JSON string) and
/// sanitizes it with [`sanitize_email_headers`]. Invalid JSON yields `{}`.
pub fn parse_email_headers_param(raw: Option<&str>) -> Value {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return json!({});
    };
    match serde_json::from_str::<Value>(text) {
        Ok(val) => sanitize_email_headers(&val),
        Err(_) => json!({}),
    }
}

/// Extracts a trimmed non-empty `message_id` from sanitized `email_headers`.
pub fn extract_message_id(headers: &Value) -> Option<String> {
    headers
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_HEADER_VALUE_CHARS))
}

/// Returns `true` if `auto_submitted` is present and not `"no"` (RFC 3834).
pub fn is_auto_submitted(headers: &Value) -> bool {
    headers
        .get("auto_submitted")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|v| !v.eq_ignore_ascii_case("no"))
}

/// Sanitizes worker-reported `dropped_attachments` into an array of at most 20
/// `{ "filename", "content_type", "size" }` objects.
pub fn sanitize_dropped_attachments(raw: &Value) -> Value {
    let Some(arr) = raw.as_array() else {
        return json!([]);
    };
    let items: Vec<Value> = arr
        .iter()
        .take(MAX_DROPPED_ATTACHMENTS)
        .filter_map(|item| {
            let obj = item.as_object()?;
            let filename = obj
                .get("filename")
                .and_then(value_as_lossy_string)
                .map(|s| truncate_chars(&s, MAX_DROPPED_FIELD_CHARS))
                .unwrap_or_default();
            let content_type = obj
                .get("content_type")
                .and_then(value_as_lossy_string)
                .map(|s| truncate_chars(&s, MAX_DROPPED_FIELD_CHARS))
                .unwrap_or_default();
            let size = obj
                .get("size")
                .and_then(|v| match v {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                })
                .unwrap_or(0)
                .max(0);
            Some(json!({
                "filename": filename,
                "content_type": content_type,
                "size": size,
            }))
        })
        .collect();
    Value::Array(items)
}

fn value_as_lossy_string(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Parses an optional raw `dropped_attachments` JSON string parameter and
/// sanitizes it with [`sanitize_dropped_attachments`]. Invalid JSON yields `[]`.
pub fn parse_dropped_attachments_param(raw: Option<&str>) -> Value {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return json!([]);
    };
    match serde_json::from_str::<Value>(text) {
        Ok(val) => sanitize_dropped_attachments(&val),
        Err(_) => json!([]),
    }
}

/// Validated file type accepted at email ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestFileType {
    Attachment(AllowedContentType),
    Docx,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IngestFileError {
    #[error("File is required")]
    EmptyFile,
    #[error("File must be under 20 MB")]
    FileTooLarge,
    #[error("File type not allowed")]
    UnsupportedFileType,
}

impl IngestFileError {
    pub const fn code(&self) -> &'static str {
        match self {
            IngestFileError::EmptyFile => "empty_file",
            IngestFileError::FileTooLarge => "file_too_large",
            IngestFileError::UnsupportedFileType => "unsupported_file_type",
        }
    }
}

/// Leading ZIP local-file-header magic bytes shared by `.docx` OOXML archives.
const ZIP_MAGIC: &[u8] = b"PK\x03\x04";
const ZIP_EMPTY_MAGIC: &[u8] = b"PK\x05\x06";
const ZIP_SPANNED_MAGIC: &[u8] = b"PK\x07\x08";

fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(ZIP_MAGIC) || bytes.starts_with(ZIP_EMPTY_MAGIC) || bytes.starts_with(ZIP_SPANNED_MAGIC)
}

/// Validates an inbound email attachment's type (attachment types + `.docx`)
/// and size (`1..=20 MB`), verifying magic bytes against any declared MIME type.
pub fn validate_ingest_file(
    declared_content_type: Option<&str>,
    bytes: &[u8],
) -> Result<IngestFileType, IngestFileError> {
    let normalized_ct = declared_content_type
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    // Check declared content type first so disallowed MIME types return
    // "File type not allowed" even for oversized or mismatched payloads.
    let declared_kind = match normalized_ct.as_deref() {
        None => None,
        Some(ct) if ct == DOCX_CONTENT_TYPE => Some(IngestFileType::Docx),
        Some(ct) => match AllowedContentType::parse(ct) {
            Some(allowed) => Some(IngestFileType::Attachment(allowed)),
            None => return Err(IngestFileError::UnsupportedFileType),
        },
    };

    if bytes.is_empty() {
        return Err(IngestFileError::EmptyFile);
    }
    if bytes.len() > MAX_EMAIL_INGEST_FILE_BYTES {
        return Err(IngestFileError::FileTooLarge);
    }

    match declared_kind {
        Some(IngestFileType::Docx) => {
            if is_zip_magic(bytes) {
                Ok(IngestFileType::Docx)
            } else {
                Err(IngestFileError::UnsupportedFileType)
            }
        }
        Some(IngestFileType::Attachment(expected)) => {
            let sniffed = attachment::sniff_content_type(bytes).ok_or(IngestFileError::UnsupportedFileType)?;
            if sniffed == expected {
                Ok(IngestFileType::Attachment(sniffed))
            } else {
                Err(IngestFileError::UnsupportedFileType)
            }
        }
        None => {
            if let Some(sniffed) = attachment::sniff_content_type(bytes) {
                Ok(IngestFileType::Attachment(sniffed))
            } else {
                Err(IngestFileError::UnsupportedFileType)
            }
        }
    }
}

/// Sanitizes an external sender-supplied attachment filename into a valid
/// 1..=255 character filename without path separators or control characters.
pub fn sanitize_email_filename(raw: Option<&str>, fallback_ext: &str) -> String {
    if let Some(name) = raw {
        // Strip any directory prefix sent by external mailers.
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        let cleaned: String = base
            .chars()
            .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
            .take(MAX_FILENAME_CHARS)
            .collect();
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() && trimmed != "." && trimmed != ".." {
            return trimmed.to_owned();
        }
    }
    format!("attachment.{fallback_ext}")
}

// ── Binary-safe RFC 7578 multipart/form-data parser ──────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartFile {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMultipart {
    pub fields: Vec<(String, String)>,
    pub file: Option<MultipartFile>,
}

impl ParsedMultipart {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MultipartError {
    #[error("missing multipart boundary")]
    MissingBoundary,
    #[error("malformed multipart body")]
    MalformedBody,
    #[error("non-UTF-8 form field {0:?}")]
    NonUtf8Field(String),
}

/// Extracts the `boundary` parameter from a `multipart/form-data; boundary=...`
/// Content-Type header.
pub fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let mut parts = content_type.split(';');
    let media = parts.next()?.trim();
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    for param in parts {
        let trimmed = param.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("boundary") {
            let raw = v.trim();
            let unquoted = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(raw);
            if !unquoted.is_empty() && unquoted.len() <= 200 {
                return Some(unquoted.to_owned());
            }
        }
    }
    None
}

/// Parses a `multipart/form-data` request body without corrupting binary file
/// payloads. Captures all text fields and the `file` part (if present).
pub fn parse_multipart_form_data(content_type: &str, body: &[u8]) -> Result<ParsedMultipart, MultipartError> {
    let boundary = extract_multipart_boundary(content_type).ok_or(MultipartError::MissingBoundary)?;
    let dash_boundary = format!("--{boundary}");
    let delim = dash_boundary.as_bytes();

    let mut pos = find_subslice(body, delim).ok_or(MultipartError::MalformedBody)?;
    let mut parsed = ParsedMultipart::default();

    loop {
        pos += delim.len();
        if body[pos..].starts_with(b"--") {
            break;
        }
        // Skip CRLF or LF after boundary.
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return Err(MultipartError::MalformedBody);
        }

        // Find end of part headers (`\r\n\r\n` or `\n\n`).
        let (header_end, body_start) = if let Some(rel) = find_subslice(&body[pos..], b"\r\n\r\n") {
            (pos + rel, pos + rel + 4)
        } else if let Some(rel) = find_subslice(&body[pos..], b"\n\n") {
            (pos + rel, pos + rel + 2)
        } else {
            return Err(MultipartError::MalformedBody);
        };

        let header_str = std::str::from_utf8(&body[pos..header_end]).map_err(|_| MultipartError::MalformedBody)?;

        // Find the next boundary delimiter (`\r\n--boundary` or `\n--boundary`).
        let crlf_delim = [b"\r\n", delim].concat();
        let lf_delim = [b"\n", delim].concat();

        let (part_end, next_boundary_pos) = match (
            find_subslice(&body[body_start..], &crlf_delim),
            find_subslice(&body[body_start..], &lf_delim),
        ) {
            (Some(a), Some(b)) if a <= b => (body_start + a, body_start + a + 2),
            (Some(_), Some(b)) => (body_start + b, body_start + b + 1),
            (Some(a), None) => (body_start + a, body_start + a + 2),
            (None, Some(b)) => (body_start + b, body_start + b + 1),
            (None, None) => return Err(MultipartError::MalformedBody),
        };

        let part_bytes = &body[body_start..part_end];
        let part_headers = parse_part_headers(header_str)?;

        if let Some(field_name) = part_headers.name {
            if field_name == "file" {
                parsed.file = Some(MultipartFile {
                    filename: part_headers.filename,
                    content_type: part_headers.content_type,
                    bytes: part_bytes.to_vec(),
                });
            } else {
                let text =
                    std::str::from_utf8(part_bytes).map_err(|_| MultipartError::NonUtf8Field(field_name.clone()))?;
                parsed.fields.push((field_name, text.to_owned()));
            }
        }

        pos = next_boundary_pos;
    }

    Ok(parsed)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct PartHeaders {
    name: Option<String>,
    filename: Option<String>,
    content_type: Option<String>,
}

fn parse_part_headers(headers: &str) -> Result<PartHeaders, MultipartError> {
    let mut name = None;
    let mut filename = None;
    let mut content_type = None;

    for line in headers.lines() {
        let line = line.trim_end_matches('\r');
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("content-disposition") {
            for param in val.split(';').skip(1) {
                let Some((pk, pv)) = param.trim().split_once('=') else {
                    continue;
                };
                let pk = pk.trim();
                let unquoted = unquote_header_param(pv.trim());
                if pk.eq_ignore_ascii_case("name") {
                    name = Some(unquoted);
                } else if pk.eq_ignore_ascii_case("filename") {
                    filename = Some(unquoted);
                }
            }
        } else if key.eq_ignore_ascii_case("content-type") && !val.is_empty() {
            content_type = Some(val.to_owned());
        }
    }

    Ok(PartHeaders {
        name,
        filename,
        content_type,
    })
}

fn unquote_header_param(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\'
                && let Some(next) = chars.next()
            {
                out.push(next);
            } else {
                out.push(c);
            }
        }
        out
    } else {
        raw.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn shared_secret_constant_time_verification() {
        assert!(verify_shared_secret(Some("secret-123"), b"secret-123"));
        assert!(!verify_shared_secret(Some("secret-124"), b"secret-123"));
        assert!(!verify_shared_secret(Some("short"), b"secret-123"));
        assert!(!verify_shared_secret(Some(""), b"secret-123"));
        assert!(!verify_shared_secret(None, b"secret-123"));
        assert!(!verify_shared_secret(Some(""), b""));
    }

    #[test]
    fn digest_reply_token_shape_distinguishes_reply_settings_and_inbox_tokens() {
        assert!(is_digest_reply_token_shape("dr_abc123456789"));
        assert!(is_digest_reply_token_shape("digest_AbC-123_xyz9"));
        // Settings-link token must never match as a reply address.
        assert!(!is_digest_reply_token_shape("digest_settings_abc123456789"));
        // Normal 48-hex company inbox tokens do not match.
        assert!(!is_digest_reply_token_shape(
            "0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        // Too short or bad characters rejected.
        assert!(!is_digest_reply_token_shape("dr_short"));
        assert!(!is_digest_reply_token_shape("dr_has spaces!!"));
    }

    #[test]
    fn route_decision_evaluator_covers_all_transitions_and_ownership_changes() {
        // Fresh Payvy vendor with address -> DecidedPayvy (newly_decided=true)
        assert_eq!(
            evaluate_route_decision(None, Some(ApOwner::Payvy), Some("northwind@in.payvy.example")),
            RouteResolution::DecidedPayvy {
                forward_to: "northwind@in.payvy.example".into(),
                newly_decided: true,
            }
        );

        // Fresh Payvy vendor without address -> MissingPayvyInboundAddress (never falls back to VisiBooks!)
        assert_eq!(
            evaluate_route_decision(None, Some(ApOwner::Payvy), None),
            RouteResolution::MissingPayvyInboundAddress
        );
        assert_eq!(
            evaluate_route_decision(None, Some(ApOwner::Payvy), Some("   ")),
            RouteResolution::MissingPayvyInboundAddress
        );

        // Fresh VisiBooks / unknown vendor -> DecidedVisibooks (newly_decided=true)
        assert_eq!(
            evaluate_route_decision(None, Some(ApOwner::Visibooks), None),
            RouteResolution::DecidedVisibooks { newly_decided: true }
        );
        assert_eq!(
            evaluate_route_decision(None, None, None),
            RouteResolution::DecidedVisibooks { newly_decided: true }
        );

        // Stored VisiBooks reused when still VisiBooks
        let stored_vb = StoredRouteDecision {
            route: IngestRoute::Visibooks,
            forward_to: None,
        };
        assert_eq!(
            evaluate_route_decision(Some(&stored_vb), Some(ApOwner::Visibooks), None),
            RouteResolution::DecidedVisibooks { newly_decided: false }
        );

        // Stored VisiBooks + ownership switched to Payvy -> 409 conflict with stored route (VisiBooks)
        assert_eq!(
            evaluate_route_decision(
                Some(&stored_vb),
                Some(ApOwner::Payvy),
                Some("northwind@in.payvy.example")
            ),
            RouteResolution::OwnershipChangedConflict {
                stored_route: IngestRoute::Visibooks,
                stored_forward_to: None,
            }
        );

        // Stored Payvy reused when still Payvy (preserves original forward_to)
        let stored_payvy = StoredRouteDecision {
            route: IngestRoute::Payvy,
            forward_to: Some("northwind@in.payvy.example".into()),
        };
        assert_eq!(
            evaluate_route_decision(Some(&stored_payvy), Some(ApOwner::Payvy), Some("new@in.payvy.example")),
            RouteResolution::DecidedPayvy {
                forward_to: "northwind@in.payvy.example".into(),
                newly_decided: false,
            }
        );

        // Stored Payvy + ownership rolled back to VisiBooks -> 409 conflict with stored Payvy route
        assert_eq!(
            evaluate_route_decision(Some(&stored_payvy), Some(ApOwner::Visibooks), None),
            RouteResolution::OwnershipChangedConflict {
                stored_route: IngestRoute::Payvy,
                stored_forward_to: Some("northwind@in.payvy.example".into()),
            }
        );
    }

    #[test]
    fn own_sending_domain_detection() {
        let domains = vec![
            "visibooks.example".to_owned(),
            "e.visibooks.example".to_owned(),
            "inbox.visibooks.example".to_owned(),
        ];
        assert!(is_own_sending_domain(
            Some("Northwind via VisiBooks <noreply@visibooks.example>"),
            &domains
        ));
        assert!(is_own_sending_domain(Some("ALERTS@E.VISIBOOKS.EXAMPLE"), &domains));
        assert!(!is_own_sending_domain(Some("vendor@northwind.example"), &domains));
        assert!(!is_own_sending_domain(Some("spoof@notvisibooks.example"), &domains));
        assert!(!is_own_sending_domain(None, &domains));
        assert!(!is_own_sending_domain(Some("noreply@visibooks.example"), &[]));
    }

    #[test]
    fn sanitizes_email_headers_whitelist_and_truncation() {
        let raw = json!({
            "message_id": "<msg-1@vendor.example>",
            "in_reply_to": "<ask-1@visibooks.example>",
            "references": "x".repeat(2000),
            "auto_submitted": "auto-replied",
            "forwarded_for": ["a@one.example", "", "   ", "b@two.example", "c".repeat(300), "d@4.example", "e@5.example", "f@6.example"],
            "header_from": "Billing <billing@vendor.example>",
            "arc_authentication_results": "i=1; dkim=pass",
            "secret": "must-be-dropped",
            "x_custom": "dropped",
        });
        let clean = sanitize_email_headers(&raw);
        let obj = clean.as_object().unwrap();
        assert_eq!(obj.len(), 7);
        assert!(!obj.contains_key("secret"));
        assert!(!obj.contains_key("x_custom"));
        assert_eq!(obj["references"].as_str().unwrap().chars().count(), 1000);
        let ff = obj["forwarded_for"].as_array().unwrap();
        assert_eq!(ff.len(), 5);
        assert_eq!(ff[0], "a@one.example");
        assert_eq!(ff[1], "b@two.example");
        assert_eq!(ff[2].as_str().unwrap().chars().count(), 200);
        assert!(is_auto_submitted(&clean));
        assert_eq!(extract_message_id(&clean).as_deref(), Some("<msg-1@vendor.example>"));

        assert!(!is_auto_submitted(&json!({ "auto_submitted": "no" })));
        assert!(!is_auto_submitted(&json!({})));
        assert_eq!(parse_email_headers_param(Some("{not valid json")), json!({}));
    }

    #[test]
    fn sanitizes_dropped_attachments() {
        let raw = Value::Array(
            (0..25)
                .map(|i| {
                    json!({
                        "filename": format!("file-{i}-{}", "a".repeat(250)),
                        "content_type": "application/zip",
                        "size": i * 100,
                        "extra": "ignored",
                    })
                })
                .collect(),
        );
        let clean = sanitize_dropped_attachments(&raw);
        let arr = clean.as_array().unwrap();
        assert_eq!(arr.len(), 20);
        assert_eq!(arr[0]["filename"].as_str().unwrap().chars().count(), 200);
        assert_eq!(arr[1]["size"], 100);
        assert!(arr[0].get("extra").is_none());
        assert_eq!(parse_dropped_attachments_param(Some("invalid")), json!([]));
    }

    #[test]
    fn validates_ingest_files_including_docx_and_rejects_disallowed_or_oversized() {
        let pdf = b"%PDF-1.4 content";
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        let docx = b"PK\x03\x04fake docx zip header";

        assert_eq!(
            validate_ingest_file(Some("application/pdf"), pdf),
            Ok(IngestFileType::Attachment(AllowedContentType::Pdf))
        );
        assert_eq!(
            validate_ingest_file(Some("application/pdf; charset=binary"), pdf),
            Ok(IngestFileType::Attachment(AllowedContentType::Pdf))
        );
        assert_eq!(
            validate_ingest_file(Some("image/png"), &png),
            Ok(IngestFileType::Attachment(AllowedContentType::Png))
        );
        assert_eq!(
            validate_ingest_file(Some(DOCX_CONTENT_TYPE), docx),
            Ok(IngestFileType::Docx)
        );
        assert_eq!(
            validate_ingest_file(Some("text/plain"), b"hello"),
            Err(IngestFileError::UnsupportedFileType)
        );
        assert_eq!(
            validate_ingest_file(Some(DOCX_CONTENT_TYPE), b"not a zip"),
            Err(IngestFileError::UnsupportedFileType)
        );
        assert_eq!(
            validate_ingest_file(Some("application/pdf"), &png),
            Err(IngestFileError::UnsupportedFileType)
        );
        assert_eq!(
            validate_ingest_file(Some("application/pdf"), b""),
            Err(IngestFileError::EmptyFile)
        );

        let mut too_big = vec![0u8; MAX_EMAIL_INGEST_FILE_BYTES + 1];
        too_big[..5].copy_from_slice(b"%PDF-");
        assert_eq!(
            validate_ingest_file(Some("application/pdf"), &too_big),
            Err(IngestFileError::FileTooLarge)
        );
    }

    #[test]
    fn parses_multipart_form_data_preserving_binary_bytes() {
        let boundary = "----VisiTestBoundary123";
        let binary_pdf: Vec<u8> = vec![
            b'%', b'P', b'D', b'F', b'-', b'1', b'.', b'4', b'\n', 0x00, 0xFF, 0xFE, b'\r', b'\n', 0x80,
        ];
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"email_from\"\r\n\r\n");
        body.extend_from_slice(b"Vendor <billing@northwind.example>\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"email_subject\"\r\n\r\n");
        body.extend_from_slice(b"Invoice #1042\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"invoice.pdf\"\r\nContent-Type: application/pdf\r\n\r\n",
        );
        body.extend_from_slice(&binary_pdf);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let ct = format!("multipart/form-data; boundary=\"{boundary}\"");
        let parsed = parse_multipart_form_data(&ct, &body).unwrap();
        assert_eq!(parsed.field("email_from"), Some("Vendor <billing@northwind.example>"));
        assert_eq!(parsed.field("email_subject"), Some("Invoice #1042"));
        let file = parsed.file.unwrap();
        assert_eq!(file.filename.as_deref(), Some("invoice.pdf"));
        assert_eq!(file.content_type.as_deref(), Some("application/pdf"));
        assert_eq!(file.bytes, binary_pdf);
    }

    proptest! {
        #[test]
        fn sanitized_headers_never_exceed_limits_or_contain_unknown_keys(
            unknown_key in "[a-z_]{1,12}",
            long_val in ".{0,1500}",
        ) {
            prop_assume!(!ALLOWED_HEADER_KEYS.contains(&unknown_key.as_str()));
            let raw = json!({
                "message_id": long_val,
                "references": long_val,
                unknown_key: "should_not_pass",
            });
            let clean = sanitize_email_headers(&raw);
            let obj = clean.as_object().unwrap();
            for (k, v) in obj {
                prop_assert!(ALLOWED_HEADER_KEYS.contains(&k.as_str()));
                if let Some(s) = v.as_str() {
                    prop_assert!(s.chars().count() <= MAX_HEADER_VALUE_CHARS);
                }
            }
        }

        #[test]
        fn sanitized_email_filename_is_always_valid(raw in prop::option::of(".*")) {
            let clean = sanitize_email_filename(raw.as_deref(), "pdf");
            prop_assert!(attachment::validate_filename(&clean).is_ok());
        }
    }
}
