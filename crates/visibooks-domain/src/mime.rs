//! Pure RFC 5322 / RFC 2045 / RFC 2047 raw MIME email builder.
//!
//! Used by AWS SES v2 `SendEmail` (`Content.Raw.Data`) to construct
//! multipart/mixed messages with text + HTML alternatives, base64-wrapped
//! attachments (such as invoice and statement PDFs), RFC 2047 encoded headers
//! for non-ASCII subjects and display names, and SES correlation headers.
//!
//! No I/O, no clock, no randomness: boundaries are derived deterministically
//! from the message contents.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum characters per base64 line per RFC 2045 §6.8.
pub const BASE64_LINE_LEN: usize = 76;

/// Maximum characters per RFC 2047 encoded-word per RFC 2047 §2.
pub const RFC2047_MAX_WORD_LEN: usize = 75;

/// Max raw UTF-8 bytes per `=?UTF-8?B?...?=` chunk:
/// 10 (`=?UTF-8?B?`) + 60 (base64 of 45 bytes) + 2 (`?=`) = 72 <= 75.
const RFC2047_MAX_RAW_BYTES: usize = 45;

/// Reserved headers that custom correlation headers may not overwrite.
const RESERVED_HEADERS: &[&str] = &[
    "from",
    "to",
    "cc",
    "bcc",
    "reply-to",
    "subject",
    "mime-version",
    "content-type",
    "content-transfer-encoding",
    "content-disposition",
];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MimeError {
    #[error("invalid From header: {0}")]
    InvalidFrom(String),
    #[error("at least one recipient is required")]
    EmptyRecipients,
    #[error("invalid recipient address {0:?}")]
    InvalidRecipient(String),
    #[error("invalid header name {0:?}")]
    InvalidHeaderName(String),
    #[error("custom header {0:?} cannot overwrite a reserved MIME header")]
    ReservedHeader(String),
    #[error("header {name:?} contains forbidden control characters")]
    InvalidHeaderValue { name: String },
    #[error("invalid attachment {filename:?}: {reason}")]
    InvalidAttachment { filename: String, reason: String },
}

/// Binary attachment included in a [`MimeMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeAttachment {
    pub filename: String,
    pub content_type: String,
    pub content: Vec<u8>,
}

/// Pure input for [`build_raw_mime`].
///
/// Note: `Bcc` is intentionally absent here so BCC recipients can never be
/// leaked into raw MIME headers; pass BCC addresses only in the SES
/// `Destination.BccAddresses` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeMessage {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub attachments: Vec<MimeAttachment>,
}

/// Extracts the bare `addr-spec` (`local@domain`) from either a bare address
/// (`hello@example.test`) or a display-name mailbox
/// (`Acme via VisiBooks <hello@example.test>`).
pub fn extract_envelope_address(mailbox: &str) -> Result<String, MimeError> {
    let trimmed = mailbox.trim();
    if trimmed.is_empty() || contains_forbidden_header_chars(trimmed) {
        return Err(MimeError::InvalidFrom(mailbox.to_owned()));
    }
    let addr = if let Some(lt) = trimmed.rfind('<') {
        let rest = &trimmed[lt + 1..];
        let Some(gt) = rest.find('>') else {
            return Err(MimeError::InvalidFrom(mailbox.to_owned()));
        };
        if !rest[gt + 1..].trim().is_empty() {
            return Err(MimeError::InvalidFrom(mailbox.to_owned()));
        }
        rest[..gt].trim()
    } else {
        trimmed
    };
    validate_addr_spec(addr).map_err(|_| MimeError::InvalidFrom(mailbox.to_owned()))?;
    Ok(addr.to_owned())
}

/// Builds a complete RFC 5322 / RFC 2045 raw MIME message with CRLF line
/// endings.
pub fn build_raw_mime(msg: &MimeMessage) -> Result<Vec<u8>, MimeError> {
    let formatted_from = format_mailbox_header(&msg.from)?;
    if msg.to.is_empty() {
        return Err(MimeError::EmptyRecipients);
    }
    let formatted_to = format_address_list(&msg.to)?;
    let formatted_cc = if msg.cc.is_empty() {
        None
    } else {
        Some(format_address_list(&msg.cc)?)
    };
    let formatted_reply_to = match msg.reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(rt) => Some(format_mailbox_header(rt)?),
        None => None,
    };
    let formatted_subject = encode_header_text("Subject", &msg.subject)?;

    let mut validated_custom_headers = Vec::with_capacity(msg.headers.len());
    for (name, value) in &msg.headers {
        validate_header_name(name)?;
        let encoded_value = encode_header_text(name, value)?;
        validated_custom_headers.push((name.as_str(), encoded_value));
    }

    for att in &msg.attachments {
        validate_attachment(att)?;
    }

    let seed = boundary_seed(msg);
    let mixed_boundary = format!("vb_mixed_{seed}");
    let alt_boundary = format!("vb_alt_{seed}");

    let mut out = String::with_capacity(1024 + msg.text_body.len());

    // Required RFC 5322 / MIME headers
    push_header(&mut out, "From", &formatted_from);
    push_header(&mut out, "To", &formatted_to);
    if let Some(ref cc) = formatted_cc {
        push_header(&mut out, "Cc", cc);
    }
    if let Some(ref reply_to) = formatted_reply_to {
        push_header(&mut out, "Reply-To", reply_to);
    }
    push_header(&mut out, "Subject", &formatted_subject);
    push_header(&mut out, "MIME-Version", "1.0");
    for (name, value) in &validated_custom_headers {
        push_header(&mut out, name, value);
    }

    let has_attachments = !msg.attachments.is_empty();
    let has_html = msg.html_body.is_some();

    match (has_attachments, has_html) {
        (true, true) => {
            push_header(
                &mut out,
                "Content-Type",
                &format!("multipart/mixed; boundary=\"{mixed_boundary}\""),
            );
            out.push_str("\r\n");

            // Part 1: multipart/alternative (text/plain + text/html)
            out.push_str(&format!("--{mixed_boundary}\r\n"));
            push_header(
                &mut out,
                "Content-Type",
                &format!("multipart/alternative; boundary=\"{alt_boundary}\""),
            );
            out.push_str("\r\n");

            write_text_part(
                &mut out,
                &alt_boundary,
                "text/plain; charset=utf-8",
                msg.text_body.as_bytes(),
            );
            if let Some(ref html) = msg.html_body {
                write_text_part(&mut out, &alt_boundary, "text/html; charset=utf-8", html.as_bytes());
            }
            out.push_str(&format!("--{alt_boundary}--\r\n"));

            // Parts 2..N: attachments
            for att in &msg.attachments {
                write_attachment_part(&mut out, &mixed_boundary, att);
            }
            out.push_str(&format!("--{mixed_boundary}--\r\n"));
        }
        (true, false) => {
            push_header(
                &mut out,
                "Content-Type",
                &format!("multipart/mixed; boundary=\"{mixed_boundary}\""),
            );
            out.push_str("\r\n");

            write_text_part(
                &mut out,
                &mixed_boundary,
                "text/plain; charset=utf-8",
                msg.text_body.as_bytes(),
            );
            for att in &msg.attachments {
                write_attachment_part(&mut out, &mixed_boundary, att);
            }
            out.push_str(&format!("--{mixed_boundary}--\r\n"));
        }
        (false, true) => {
            push_header(
                &mut out,
                "Content-Type",
                &format!("multipart/alternative; boundary=\"{alt_boundary}\""),
            );
            out.push_str("\r\n");

            write_text_part(
                &mut out,
                &alt_boundary,
                "text/plain; charset=utf-8",
                msg.text_body.as_bytes(),
            );
            if let Some(ref html) = msg.html_body {
                write_text_part(&mut out, &alt_boundary, "text/html; charset=utf-8", html.as_bytes());
            }
            out.push_str(&format!("--{alt_boundary}--\r\n"));
        }
        (false, false) => {
            push_header(&mut out, "Content-Type", "text/plain; charset=utf-8");
            push_header(&mut out, "Content-Transfer-Encoding", "base64");
            out.push_str("\r\n");
            write_base64_wrapped(&mut out, msg.text_body.as_bytes());
        }
    }

    Ok(out.into_bytes())
}

fn push_header(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push_str(": ");
    out.push_str(value);
    out.push_str("\r\n");
}

fn write_text_part(out: &mut String, boundary: &str, content_type: &str, bytes: &[u8]) {
    out.push_str(&format!("--{boundary}\r\n"));
    push_header(out, "Content-Type", content_type);
    push_header(out, "Content-Transfer-Encoding", "base64");
    out.push_str("\r\n");
    write_base64_wrapped(out, bytes);
}

fn write_attachment_part(out: &mut String, boundary: &str, att: &MimeAttachment) {
    let ascii_name = sanitize_ascii_filename(&att.filename);
    let non_ascii = !att.filename.is_ascii();
    let content_type_header = if non_ascii {
        let pct = rfc2231_percent_encode(&att.filename);
        format!("{}; name=\"{ascii_name}\"; name*=UTF-8''{pct}", att.content_type.trim())
    } else {
        format!("{}; name=\"{ascii_name}\"", att.content_type.trim())
    };
    let disposition_header = if non_ascii {
        let pct = rfc2231_percent_encode(&att.filename);
        format!("attachment; filename=\"{ascii_name}\"; filename*=UTF-8''{pct}")
    } else {
        format!("attachment; filename=\"{ascii_name}\"")
    };

    out.push_str(&format!("--{boundary}\r\n"));
    push_header(out, "Content-Type", &content_type_header);
    push_header(out, "Content-Disposition", &disposition_header);
    push_header(out, "Content-Transfer-Encoding", "base64");
    out.push_str("\r\n");
    write_base64_wrapped(out, &att.content);
}

/// Encodes `bytes` as standard base64 wrapped at [`BASE64_LINE_LEN`] (76)
/// characters with `\r\n` line endings per RFC 2045 §6.8.
pub fn encode_base64_wrapped(bytes: &[u8]) -> String {
    let mut out = String::new();
    write_base64_wrapped(&mut out, bytes);
    out
}

fn write_base64_wrapped(out: &mut String, bytes: &[u8]) {
    let encoded = BASE64_STANDARD.encode(bytes);
    if encoded.is_empty() {
        out.push_str("\r\n");
        return;
    }
    for chunk in encoded.as_bytes().chunks(BASE64_LINE_LEN) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is valid ASCII"));
        out.push_str("\r\n");
    }
}

/// Encodes arbitrary UTF-8 header text using RFC 2047 UTF-8 Base64
/// encoded-words (`=?UTF-8?B?...?=`) when non-ASCII characters are present,
/// splitting cleanly on UTF-8 character boundaries so every encoded-word is
/// at most 75 characters long.
pub fn encode_rfc2047_if_needed(value: &str) -> String {
    let needs_rfc2047 = !value.is_ascii()
        || value.contains("=?")
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace);
    if !needs_rfc2047 && value.len() <= 78 {
        return value.to_owned();
    }
    if !needs_rfc2047 {
        return fold_ascii_header(value);
    }
    encode_rfc2047_words(value)
}

fn encode_rfc2047_words(value: &str) -> String {
    let mut words = Vec::new();
    let mut chunk = String::new();
    for ch in value.chars() {
        let ch_len = ch.len_utf8();
        if !chunk.is_empty() && chunk.len() + ch_len > RFC2047_MAX_RAW_BYTES {
            let b64 = BASE64_STANDARD.encode(chunk.as_bytes());
            words.push(format!("=?UTF-8?B?{b64}?="));
            chunk.clear();
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        let b64 = BASE64_STANDARD.encode(chunk.as_bytes());
        words.push(format!("=?UTF-8?B?{b64}?="));
    }
    words.join("\r\n ")
}

fn fold_ascii_header(value: &str) -> String {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in value.split(' ') {
        if current.is_empty() {
            current.push_str(word);
        } else if current.len() + 1 + word.len() <= 76 {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines.join("\r\n ")
}

fn format_mailbox_header(raw: &str) -> Result<String, MimeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_forbidden_header_chars(trimmed) {
        return Err(MimeError::InvalidFrom(raw.to_owned()));
    }
    if let Some(lt) = trimmed.rfind('<') {
        let display = trimmed[..lt].trim();
        let rest = &trimmed[lt + 1..];
        let Some(gt) = rest.find('>') else {
            return Err(MimeError::InvalidFrom(raw.to_owned()));
        };
        if !rest[gt + 1..].trim().is_empty() {
            return Err(MimeError::InvalidFrom(raw.to_owned()));
        }
        let addr = rest[..gt].trim();
        validate_addr_spec(addr).map_err(|_| MimeError::InvalidFrom(raw.to_owned()))?;
        if display.is_empty() {
            Ok(addr.to_owned())
        } else {
            let encoded_name = format_display_name(display);
            Ok(format!("{encoded_name} <{addr}>"))
        }
    } else {
        validate_addr_spec(trimmed).map_err(|_| MimeError::InvalidFrom(raw.to_owned()))?;
        Ok(trimmed.to_owned())
    }
}

fn format_display_name(display: &str) -> String {
    let unquoted = display
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(display)
        .trim();
    if !unquoted.is_ascii() || unquoted.contains("=?") {
        return encode_rfc2047_words(unquoted);
    }
    let needs_quoting = unquoted.bytes().any(|b| {
        matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'@' | b',' | b';' | b':' | b'\\' | b'"' | b'.' | b'[' | b']'
        )
    });
    if needs_quoting {
        let escaped = unquoted.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        unquoted.to_owned()
    }
}

fn format_address_list(addrs: &[String]) -> Result<String, MimeError> {
    let mut formatted = Vec::with_capacity(addrs.len());
    for raw in addrs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || contains_forbidden_header_chars(trimmed) {
            return Err(MimeError::InvalidRecipient(raw.clone()));
        }
        let formatted_one = format_mailbox_header(trimmed).map_err(|_| MimeError::InvalidRecipient(raw.clone()))?;
        formatted.push(formatted_one);
    }
    Ok(formatted.join(",\r\n "))
}

fn encode_header_text(name: &str, value: &str) -> Result<String, MimeError> {
    if contains_forbidden_header_chars(value) {
        return Err(MimeError::InvalidHeaderValue { name: name.to_owned() });
    }
    Ok(encode_rfc2047_if_needed(value))
}

fn validate_header_name(name: &str) -> Result<(), MimeError> {
    if name.is_empty() || !name.bytes().all(|b| (33..=126).contains(&b) && b != b':') {
        return Err(MimeError::InvalidHeaderName(name.to_owned()));
    }
    let lower = name.to_ascii_lowercase();
    if RESERVED_HEADERS.contains(&lower.as_str()) {
        return Err(MimeError::ReservedHeader(name.to_owned()));
    }
    Ok(())
}

fn validate_addr_spec(addr: &str) -> Result<(), ()> {
    if addr.is_empty() || addr.len() > 254 || !addr.is_ascii() {
        return Err(());
    }
    if addr.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(());
    }
    let Some((local, domain)) = addr.split_once('@') else {
        return Err(());
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain.contains('.')
    {
        return Err(());
    }
    Ok(())
}

fn validate_attachment(att: &MimeAttachment) -> Result<(), MimeError> {
    let ct = att.content_type.trim();
    if ct.is_empty() || contains_forbidden_header_chars(ct) || !ct.contains('/') {
        return Err(MimeError::InvalidAttachment {
            filename: att.filename.clone(),
            reason: format!("invalid content type {:?}", att.content_type),
        });
    }
    if att.filename.trim().is_empty() || contains_forbidden_header_chars(&att.filename) {
        return Err(MimeError::InvalidAttachment {
            filename: att.filename.clone(),
            reason: "filename must be non-empty without control characters".into(),
        });
    }
    Ok(())
}

fn contains_forbidden_header_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn sanitize_ascii_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "attachment.bin".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn rfc2231_percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn boundary_seed(msg: &MimeMessage) -> String {
    let mut hasher = Sha256::new();
    hasher.update(msg.from.as_bytes());
    hasher.update(b"\0");
    for t in &msg.to {
        hasher.update(t.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(msg.subject.as_bytes());
    hasher.update(b"\0");
    hasher.update(msg.text_body.as_bytes());
    hasher.update(b"\0");
    if let Some(ref html) = msg.html_body {
        hasher.update(html.as_bytes());
    }
    for (k, v) in &msg.headers {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    for att in &msg.attachments {
        hasher.update(att.filename.as_bytes());
        hasher.update(b"\0");
        hasher.update(att.content_type.as_bytes());
        hasher.update(b"\0");
        hasher.update(&att.content);
    }
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // ── Lightweight test MIME parser to verify round-trip correctness ─────────

    #[derive(Debug)]
    struct ParsedEntity {
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
        parts: Vec<ParsedEntity>,
    }

    fn unfold_and_parse_headers(raw_headers: &str) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        let mut current_name: Option<String> = None;
        let mut current_val = String::new();
        for line in raw_headers.split("\r\n") {
            if line.is_empty() {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                current_val.push_str("\r\n");
                current_val.push_str(line);
            } else {
                if let Some(name) = current_name.take() {
                    map.insert(name.to_ascii_lowercase(), std::mem::take(&mut current_val));
                }
                let (name, val) = line.split_once(':').expect("header must contain ':'");
                current_name = Some(name.trim().to_owned());
                current_val = val.trim_start().to_owned();
            }
        }
        if let Some(name) = current_name {
            map.insert(name.to_ascii_lowercase(), current_val);
        }
        map
    }

    fn decode_rfc2047(raw: &str) -> String {
        // Unfold RFC 2047 linear whitespace between adjacent encoded-words.
        let mut result = String::new();
        let mut rest = raw;
        let mut prev_was_encoded = false;
        while let Some(start) = rest.find("=?UTF-8?B?") {
            let before = &rest[..start];
            let only_fws = before.chars().all(|c| c == ' ' || c == '\t' || c == '\r' || c == '\n');
            if !(prev_was_encoded && only_fws) {
                result.push_str(&before.replace("\r\n ", " "));
            }
            let after_prefix = &rest[start + "=?UTF-8?B?".len()..];
            let end = after_prefix.find("?=").expect("unterminated RFC 2047 word");
            let b64 = &after_prefix[..end];
            let decoded = BASE64_STANDARD.decode(b64).expect("valid base64 in RFC 2047");
            result.push_str(&String::from_utf8(decoded).expect("valid utf8 in RFC 2047"));
            rest = &after_prefix[end + 2..];
            prev_was_encoded = true;
        }
        result.push_str(&rest.replace("\r\n ", " "));
        result
    }

    fn extract_boundary(content_type: &str) -> Option<String> {
        let idx = content_type.find("boundary=\"")?;
        let rest = &content_type[idx + "boundary=\"".len()..];
        let end = rest.find('"')?;
        Some(rest[..end].to_owned())
    }

    fn parse_mime_entity(raw: &str) -> ParsedEntity {
        let (header_block, body_str) = raw
            .split_once("\r\n\r\n")
            .expect("MIME must have header/body separator");
        let headers = unfold_and_parse_headers(header_block);
        let ct = headers.get("content-type").cloned().unwrap_or_default();

        if ct.to_ascii_lowercase().starts_with("multipart/") {
            let boundary = extract_boundary(&ct).expect("multipart must have boundary");
            let delim = format!("--{boundary}\r\n");
            let end_delim = format!("--{boundary}--");
            let body_before_end = body_str.split(&end_delim).next().expect("closing boundary");
            let mut parts = Vec::new();
            for chunk in body_before_end.split(&delim).skip(1) {
                let trimmed = chunk.strip_suffix("\r\n").unwrap_or(chunk);
                parts.push(parse_mime_entity(trimmed));
            }
            ParsedEntity {
                headers,
                body: Vec::new(),
                parts,
            }
        } else {
            let cte = headers
                .get("content-transfer-encoding")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let decoded = if cte == "base64" {
                for line in body_str.split("\r\n") {
                    assert!(
                        line.len() <= BASE64_LINE_LEN,
                        "base64 line exceeded {BASE64_LINE_LEN} chars: len={}",
                        line.len()
                    );
                }
                let compact: String = body_str.chars().filter(|c| !c.is_whitespace()).collect();
                BASE64_STANDARD.decode(&compact).expect("valid base64 body")
            } else {
                body_str.as_bytes().to_vec()
            };
            ParsedEntity {
                headers,
                body: decoded,
                parts: Vec::new(),
            }
        }
    }

    #[test]
    fn builds_and_parses_multipart_mixed_with_alternatives_pdf_and_headers() {
        let pdf_bytes: Vec<u8> = (0..500u32).map(|i| (i % 251) as u8).collect();
        let mut headers = BTreeMap::new();
        headers.insert(
            "X-VisiBooks-Invoice-Id".into(),
            "01950000-0000-7000-8000-000000000001".into(),
        );
        headers.insert("X-SES-CONFIGURATION-SET".into(), "visibooks-invoice-tracking".into());

        let msg = MimeMessage {
            from: "Café Northwind, LLC via VisiBooks <hello@visibooks.app>".into(),
            to: vec!["billing@example.test".into(), "ap@example.test".into()],
            cc: vec!["cfo@example.test".into()],
            reply_to: Some("Support Équipe <support@example.test>".into()),
            subject: "Invoice INV-00042 from Café Northwind — résumé €1,250.00 🎉".into(),
            text_body: "Hello Café,\nYour invoice total is €1,250.00.\n".into(),
            html_body: Some("<h1>Invoice INV-00042</h1><p>Total: €1,250.00</p>".into()),
            headers,
            attachments: vec![MimeAttachment {
                filename: "INV-00042.pdf".into(),
                content_type: "application/pdf".into(),
                content: pdf_bytes.clone(),
            }],
        };

        let raw_bytes = build_raw_mime(&msg).expect("build raw MIME");
        let raw_str = String::from_utf8(raw_bytes).expect("MIME must be pure ASCII UTF-8");
        assert!(raw_str.is_ascii(), "raw MIME wire bytes must be 7-bit ASCII");

        // Every line must be <= 998 bytes (RFC 5322) and end with CRLF.
        for line in raw_str.split("\r\n") {
            assert!(!line.contains('\n') && !line.contains('\r'), "bare CR/LF found");
            assert!(line.len() <= 998, "line exceeded RFC 5322 limit: {}", line.len());
            for token in line.split_whitespace() {
                if token.starts_with("=?") && token.ends_with("?=") {
                    assert!(
                        token.len() <= RFC2047_MAX_WORD_LEN,
                        "RFC 2047 word exceeded 75 chars: {token}"
                    );
                }
            }
        }

        let parsed = parse_mime_entity(&raw_str);
        assert_eq!(parsed.headers.get("mime-version").map(String::as_str), Some("1.0"));
        assert!(!parsed.headers.contains_key("bcc"));
        assert_eq!(
            parsed.headers.get("x-visibooks-invoice-id").map(String::as_str),
            Some("01950000-0000-7000-8000-000000000001")
        );
        assert_eq!(
            parsed.headers.get("x-ses-configuration-set").map(String::as_str),
            Some("visibooks-invoice-tracking")
        );
        assert_eq!(decode_rfc2047(parsed.headers.get("subject").unwrap()), msg.subject);
        assert_eq!(
            decode_rfc2047(parsed.headers.get("from").unwrap()),
            "Café Northwind, LLC via VisiBooks <hello@visibooks.app>"
        );
        assert_eq!(
            decode_rfc2047(parsed.headers.get("reply-to").unwrap()),
            "Support Équipe <support@example.test>"
        );

        assert!(parsed.headers["content-type"].starts_with("multipart/mixed;"));
        assert_eq!(parsed.parts.len(), 2);

        // Part 0: multipart/alternative
        let alt = &parsed.parts[0];
        assert!(alt.headers["content-type"].starts_with("multipart/alternative;"));
        assert_eq!(alt.parts.len(), 2);
        assert_eq!(alt.parts[0].headers["content-type"], "text/plain; charset=utf-8");
        assert_eq!(String::from_utf8(alt.parts[0].body.clone()).unwrap(), msg.text_body);
        assert_eq!(alt.parts[1].headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(
            String::from_utf8(alt.parts[1].body.clone()).unwrap(),
            msg.html_body.unwrap()
        );

        // Part 1: PDF attachment
        let pdf_part = &parsed.parts[1];
        assert_eq!(
            pdf_part.headers["content-type"],
            "application/pdf; name=\"INV-00042.pdf\""
        );
        assert_eq!(
            pdf_part.headers["content-disposition"],
            "attachment; filename=\"INV-00042.pdf\""
        );
        assert_eq!(pdf_part.body, pdf_bytes);
    }

    #[test]
    fn rejects_header_injection_and_reserved_custom_headers() {
        let base = MimeMessage {
            from: "Acme <hello@visibooks.app>".into(),
            to: vec!["billing@example.test".into()],
            cc: Vec::new(),
            reply_to: None,
            subject: "Hello".into(),
            text_body: "Body".into(),
            html_body: None,
            headers: BTreeMap::new(),
            attachments: Vec::new(),
        };

        let mut bad_subject = base.clone();
        bad_subject.subject = "Invoice\r\nBcc: attacker@example.test".into();
        assert!(matches!(
            build_raw_mime(&bad_subject),
            Err(MimeError::InvalidHeaderValue { .. })
        ));

        let mut bad_from = base.clone();
        bad_from.from = "Acme\nBcc: attacker@example.test <hello@visibooks.app>".into();
        assert!(matches!(build_raw_mime(&bad_from), Err(MimeError::InvalidFrom(_))));

        let mut reserved = base.clone();
        reserved.headers.insert("Bcc".into(), "secret@example.test".into());
        assert!(matches!(build_raw_mime(&reserved), Err(MimeError::ReservedHeader(_))));

        let mut bad_name = base;
        bad_name.headers.insert("Bad Header".into(), "value".into());
        assert!(matches!(
            build_raw_mime(&bad_name),
            Err(MimeError::InvalidHeaderName(_))
        ));
    }

    #[test]
    fn extracts_envelope_address_from_display_and_bare_forms() {
        assert_eq!(
            extract_envelope_address("Acme via VisiBooks <hello@visibooks.app>").unwrap(),
            "hello@visibooks.app"
        );
        assert_eq!(
            extract_envelope_address("hello@visibooks.app").unwrap(),
            "hello@visibooks.app"
        );
        assert!(extract_envelope_address("not-an-email").is_err());
    }

    #[test]
    fn handles_plain_text_only_and_alternative_without_attachments() {
        let plain = MimeMessage {
            from: "hello@visibooks.app".into(),
            to: vec!["user@example.test".into()],
            cc: Vec::new(),
            reply_to: None,
            subject: "Plain text".into(),
            text_body: "Just plain text".into(),
            html_body: None,
            headers: BTreeMap::new(),
            attachments: Vec::new(),
        };
        let parsed = parse_mime_entity(&String::from_utf8(build_raw_mime(&plain).unwrap()).unwrap());
        assert_eq!(parsed.headers["content-type"], "text/plain; charset=utf-8");
        assert_eq!(String::from_utf8(parsed.body).unwrap(), "Just plain text");

        let mut alt = plain;
        alt.html_body = Some("<p>HTML</p>".into());
        let parsed_alt = parse_mime_entity(&String::from_utf8(build_raw_mime(&alt).unwrap()).unwrap());
        assert!(parsed_alt.headers["content-type"].starts_with("multipart/alternative;"));
        assert_eq!(parsed_alt.parts.len(), 2);
        assert_eq!(
            String::from_utf8(parsed_alt.parts[1].body.clone()).unwrap(),
            "<p>HTML</p>"
        );
    }

    proptest! {
        #[test]
        fn mime_round_trips_arbitrary_utf8_and_binary_attachments(
            subject in "[^\\x00-\\x1f\\x7f]{1,120}",
            text in ".{0,300}",
            html in ".{0,300}",
            pdf in proptest::collection::vec(any::<u8>(), 0..512),
        ) {
            let msg = MimeMessage {
                from: "Harbor Books via VisiBooks <hello@visibooks.app>".into(),
                to: vec!["customer@example.test".into()],
                cc: Vec::new(),
                reply_to: None,
                subject: subject.clone(),
                text_body: text.clone(),
                html_body: Some(html.clone()),
                headers: BTreeMap::new(),
                attachments: vec![MimeAttachment {
                    filename: "doc.pdf".into(),
                    content_type: "application/pdf".into(),
                    content: pdf.clone(),
                }],
            };
            let raw = build_raw_mime(&msg).unwrap();
            let raw_str = String::from_utf8(raw).unwrap();
            prop_assert!(raw_str.is_ascii());
            let parsed = parse_mime_entity(&raw_str);
            prop_assert_eq!(decode_rfc2047(parsed.headers.get("subject").unwrap()), subject);
            prop_assert_eq!(String::from_utf8(parsed.parts[0].parts[0].body.clone()).unwrap(), text);
            prop_assert_eq!(String::from_utf8(parsed.parts[0].parts[1].body.clone()).unwrap(), html);
            prop_assert_eq!(parsed.parts[1].body.clone(), pdf);
        }
    }
}
